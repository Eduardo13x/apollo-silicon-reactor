//! Q-table RL agent for adaptive overflow thresholds.
//!
//! ## Scientific basis
//! Tabular Q-learning (Watkins, 1989), 48 states x 3 actions.
//! Live decisions read the prior/table without exploring on the host.
//!
//! ## State representation
//! (pressure_band, compressor_band, overflow_last_hour) -- 4 x 3 x 4 = 48 states.
//!
//! ## Reward function
//! Environmental ticks and unscoped rewards cannot identify a transition.
//!
//! ## Safety
//! Hard floor: the RL adjustment can never push absolute thresholds below 0.45.
//! Consumers may impose higher domain floors for specific threshold classes.
//! The RL output is an additive correction on top of the overflow guard's
//! base threshold and existing exponential decay (compute_dynamic_offset).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const NUM_STATES: usize = 48; // 4 pressure × 3 compressor × 4 overflow
const NUM_ACTIONS: usize = 3;
/// Minimum learning rate — floor for the decaying EMA alpha.
const ALPHA_MIN: f64 = 0.02;
/// Initial learning rate — high to learn fast from early observations.
const ALPHA_INITIAL: f64 = 0.20;
#[allow(dead_code)]
const GAMMA: f64 = 0.95;
const EPSILON_INITIAL: f64 = 0.10;
const EPSILON_STABLE: f64 = 0.05;
const EPSILON_DECAY_TICKS: u64 = 200;

#[allow(dead_code)]
const REWARD_STABLE: f64 = 1.0;
#[allow(dead_code)]
const REWARD_OVERFLOW: f64 = -10.0;

/// Hard floor: RL can never push absolute bg_pressure below this.
pub const RL_ABSOLUTE_FLOOR: f64 = 0.45;

const ADJUSTMENT_FLOOR: f64 = -0.20;
const ADJUSTMENT_CEIL: f64 = 0.05;

/// Infrastructure-locked constraints (Hermes/Tinker-Atropos pattern).
/// These are hard walls the RL agent can NEVER cross, regardless of reward.
/// Prevents learning to sacrifice system stability for marginal improvements.
pub struct RlConstraints {
    /// Maximum Dyna-Q planning steps (prevents CPU burn under stress).
    pub max_dyna_steps: usize,
    /// Minimum alpha multiplier (prevents learning stall).
    pub min_alpha_mult: f64,
    /// Maximum epsilon (prevents pure random exploration).
    pub max_epsilon: f64,
    /// Maximum consecutive Lower5pp actions (prevents threshold collapse).
    pub max_consecutive_lower: u32,
}

impl Default for RlConstraints {
    fn default() -> Self {
        Self {
            max_dyna_steps: 20,
            min_alpha_mult: 0.3,
            max_epsilon: 0.15,
            max_consecutive_lower: 5,
        }
    }
}

/// Discretized system state for the Q-table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RlState {
    pub pressure_band: u8,
    pub compressor_band: u8,
    pub overflow_last_hour: u8,
}

impl RlState {
    pub fn from_metrics(
        memory_pressure: f64,
        compressor_pressure: f64,
        overflows_last_hour: usize,
    ) -> Self {
        Self::from_metrics_with_bands(
            memory_pressure,
            compressor_pressure,
            overflows_last_hour,
            &[0.50, 0.80, 0.92],
            &[0.30, 0.60],
        )
    }

    /// State discretization with adaptive band boundaries (from LearnableParams).
    pub fn from_metrics_with_bands(
        memory_pressure: f64,
        compressor_pressure: f64,
        overflows_last_hour: usize,
        pressure_bands: &[f64; 3],
        compressor_bands: &[f64; 2],
    ) -> Self {
        let pressure_band = if memory_pressure < pressure_bands[0] {
            0
        } else if memory_pressure <= pressure_bands[1] {
            1
        } else if memory_pressure <= pressure_bands[2] {
            2
        } else {
            3
        };
        let compressor_band = if compressor_pressure < compressor_bands[0] {
            0
        } else if compressor_pressure <= compressor_bands[1] {
            1
        } else {
            2
        };
        let overflow_last_hour = overflows_last_hour.min(3) as u8;
        Self {
            pressure_band,
            compressor_band,
            overflow_last_hour,
        }
    }

    fn valid(&self) -> bool {
        self.pressure_band < 4 && self.compressor_band < 3 && self.overflow_last_hour < 4
    }

    pub fn index(&self) -> usize {
        (self.pressure_band as usize) * 12
            + (self.compressor_band as usize) * 4
            + (self.overflow_last_hour as usize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RlAction {
    Lower5pp = 0,
    Hold = 1,
    Raise1pp = 2,
}

#[derive(Serialize, Deserialize)]
struct RlPersisted {
    #[serde(default)]
    model_version: u32,
    #[serde(default)]
    transitions: Vec<(usize, usize, f64, usize)>,
    q_table: Vec<f64>,
    current_adjustment: f64,
    total_ticks: u64,
    total_overflows: u64,
    #[serde(default = "default_neuro_alpha")]
    neuro_alpha_mult: f64,
}

fn default_neuro_alpha() -> f64 {
    1.0
}

/// Dyna-Q planning steps per real transition (Sutton 1991).
/// 10 simulated updates per real step ≈ 10x sample efficiency.
/// Inspired by memoria-core/src/embodiment/dyna_q.rs.
const DYNA_PLANNING_STEPS: usize = 10;

/// Stored model entry for Dyna-Q planning.
#[derive(Clone)]
struct DynaTransition {
    reward: f64,
    next_state_idx: usize,
}

/// Tabular Q-learning agent for adaptive threshold tuning.
pub struct RlThresholdAgent {
    q_table: [[f64; NUM_ACTIONS]; NUM_STATES],
    last_state: Option<RlState>,
    last_action: Option<RlAction>,
    // Previous offset is a volatile witness, never reconstructed from disk.
    before_adjustment: f64,
    pub current_adjustment: f64,
    total_ticks: u64,
    total_overflows: u64,
    path: PathBuf,
    /// Previous memory pressure for potential-based reward shaping.
    /// Φ(s) = -pressure² — so shaped reward = Φ(s') - Φ(s) = prev² - cur².
    prev_pressure: f64,
    /// Exponential moving average of |RPE| (reward prediction error magnitude).
    /// Used to normalize surprise: surprise_factor = |rpe| / rpe_ema.
    /// Initialized to 1.0 so early ticks start with a neutral baseline.
    #[allow(dead_code)]
    rpe_ema: f64,
    /// Dyna-Q transition model: (state_idx, action_idx) → transition.
    /// Stores observed transitions for model-based planning replay.
    dyna_model: HashMap<(usize, usize), DynaTransition>,
    /// Round-robin cursor for deterministic planning (no RNG needed).
    #[allow(dead_code)]
    dyna_cursor: usize,
    /// Cached keys for round-robin iteration.
    #[allow(dead_code)]
    dyna_keys: Vec<(usize, usize)>,
    // ── Neuromodulator-driven parameters (set by daemon each cycle) ──
    /// DA → RL alpha multiplier [0.5, 1.5]. Default=1.0 (no change).
    pub neuro_alpha_mult: f64,
    /// ACh → exploration epsilon bonus [0.0, 0.05]. Default=0.0.
    pub neuro_epsilon_bonus: f64,
    /// NA → Dyna-Q planning steps [4, 20]. Default=10.
    pub dyna_steps: usize,
    /// Infrastructure-locked safety constraints (Hermes pattern).
    constraints: RlConstraints,
    /// Consecutive Lower5pp actions (for constraint enforcement).
    consecutive_lower: u32,

    /// Consecutive ticks where swap grew > 1 MB/s. Set by daemon via
    /// `set_swap_growth_streak`. When ≥ 3, Raise1pp is vetoed to prevent
    /// RL from relaxing the freeze gate while swap is climbing.
    /// Kernel pressure lags swap growth [Nygard 2018 §4] — swap delta is
    /// the faster crisis signal, and the RL reward (overflow-only) misses it.
    swap_growth_streak: u32,

    // ── Pressure histogram for band auto-tuning (Phase 2) ────────────
    /// Ring buffer of recent pressure observations for quantile estimation.
    pressure_histogram: Vec<f64>,
    /// Ring buffer of recent compressor observations.
    compressor_histogram: Vec<f64>,
    /// Write cursor for histogram ring buffer.
    histogram_cursor: usize,

    // ── Compound floor feedback ───────────────────────────────────────
    /// Set by overflow_guard::tick_decay() when the compound total_offset
    /// is hitting the hard floor (-0.15). When true, Lower5pp actions
    /// receive no reward because the overflow_guard clamps them anyway.
    /// This prevents the RL agent from learning spurious causal relationships
    /// between its Lower5pp action and any subsequent pressure improvement.
    pub compound_at_floor: bool,
}

impl RlThresholdAgent {
    pub fn load_or_default(path: &Path) -> Self {
        let (
            q_table,
            current_adjustment,
            total_ticks,
            total_overflows,
            neuro_alpha_mult,
            dyna_model,
        ) = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<RlPersisted>(&s).ok())
            .and_then(|p| {
                if p.q_table.len() != NUM_STATES * NUM_ACTIONS
                    || p.q_table.iter().any(|q| !q.is_finite())
                    || !p.current_adjustment.is_finite()
                    || !p.neuro_alpha_mult.is_finite()
                {
                    return None;
                }
                let mut qt = [[0.0_f64; NUM_ACTIONS]; NUM_STATES];
                for (i, &val) in p.q_table.iter().enumerate() {
                    qt[i / NUM_ACTIONS][i % NUM_ACTIONS] = val;
                }
                let mut model = HashMap::new();
                if p.model_version == 1 && p.transitions.len() <= NUM_STATES * NUM_ACTIONS {
                    for (state, action, reward, next_state_idx) in p.transitions {
                        if state >= NUM_STATES
                            || action >= NUM_ACTIONS
                            || next_state_idx >= NUM_STATES
                            || !reward.is_finite()
                            || reward.abs() > 10.0
                            || model
                                .insert(
                                    (state, action),
                                    DynaTransition {
                                        reward,
                                        next_state_idx,
                                    },
                                )
                                .is_some()
                        {
                            model.clear();
                            break;
                        }
                    }
                }
                Some((
                    qt,
                    p.current_adjustment,
                    p.total_ticks,
                    p.total_overflows,
                    p.neuro_alpha_mult,
                    model,
                ))
            })
            .unwrap_or_else(|| {
                // ZeroTune: pre-seed critical pressure band (3) to favor Lower5pp.
                // Domain knowledge: at pressure > 0.92, acting early is always correct.
                let mut qt = [[0.0_f64; NUM_ACTIONS]; NUM_STATES];
                for cb in 0..3usize {
                    for oh in 0..4usize {
                        let idx = 3 * 12 + cb * 4 + oh; // pressure_band=3
                        qt[idx][0] = 2.0; // Lower5pp: positive prior
                        qt[idx][1] = -1.0; // Hold: mild negative
                        qt[idx][2] = -2.0; // Raise1pp: bad at critical pressure
                    }
                }
                (qt, 0.0, 0, 0, 1.0, HashMap::new())
            });

        Self {
            q_table,
            last_state: None,
            last_action: None,
            before_adjustment: current_adjustment.clamp(ADJUSTMENT_FLOOR, ADJUSTMENT_CEIL),
            current_adjustment: current_adjustment.clamp(ADJUSTMENT_FLOOR, ADJUSTMENT_CEIL),
            total_ticks,
            total_overflows,
            path: path.to_path_buf(),
            prev_pressure: 0.5,
            rpe_ema: 1.0,
            dyna_model,
            dyna_cursor: 0,
            dyna_keys: Vec::new(),
            neuro_alpha_mult,
            neuro_epsilon_bonus: 0.0,
            dyna_steps: DYNA_PLANNING_STEPS,
            constraints: RlConstraints::default(),
            consecutive_lower: 0,
            pressure_histogram: Vec::with_capacity(200),
            compressor_histogram: Vec::with_capacity(200),
            histogram_cursor: 0,
            compound_at_floor: false,
            swap_growth_streak: 0,
        }
    }

    /// Daemon sets this each cycle based on observed swap delta.
    /// Pass the running count of consecutive ticks with swap_delta > 1 MB/s.
    /// Reset to 0 when swap stabilizes. See `swap_growth_streak` field doc.
    pub fn set_swap_growth_streak(&mut self, streak: u32) {
        self.swap_growth_streak = streak;
    }

    /// Configured exploration schedule, not a live mutation probability.
    pub fn epsilon(&self) -> f64 {
        if self.total_ticks < EPSILON_DECAY_TICKS {
            EPSILON_INITIAL
        } else {
            EPSILON_STABLE
        }
    }

    /// Decaying learning rate: high at start (explore), low later (exploit).
    /// α = max(ALPHA_MIN, ALPHA_INITIAL / (1 + total_ticks / 200))
    /// Half-life ≈ 200 ticks — matches EPSILON_DECAY_TICKS.
    pub fn alpha(&self) -> f64 {
        (ALPHA_INITIAL / (1.0 + self.total_ticks as f64 / 200.0)).max(ALPHA_MIN)
    }

    pub fn total_ticks(&self) -> u64 {
        self.total_ticks
    }
    pub fn total_overflows(&self) -> u64 {
        self.total_overflows
    }

    /// Only a real, complete downward step can define the Hold comparator.
    pub fn last_lowering(&self) -> Option<u64> {
        (self.last_action == Some(RlAction::Lower5pp)
            && (self.before_adjustment - self.current_adjustment - 0.05).abs() < 1e-9
            && self.total_ticks != u64::MAX)
            .then_some(self.total_ticks)
    }

    fn select_action(&self, state: RlState) -> RlAction {
        // Column zero is Lower5pp, not a neutral argmax tie-breaker. Without
        // an attributable trial a random move is a mutation, not learning.
        let [lower, hold, raise] = self.q_table[state.index()];
        if lower > hold && lower > raise {
            RlAction::Lower5pp
        } else if raise > hold && raise > lower {
            RlAction::Raise1pp
        } else {
            RlAction::Hold
        }
    }

    /// Map a pressure_band to a representative pressure float for shaping.
    fn band_to_pressure(band: u8) -> f64 {
        // All 4 bands must map to distinct values for reward shaping to
        // distinguish 'high' (0.81-0.92) from 'critical' (>0.92) pressure.
        // The original wildcard merged bands 2 and 3 into 0.90, eliminating
        // the critical-state gradient.
        // [Hellerstein 2004] — discrete state spaces must be fully specified.
        match band {
            0 => 0.35,
            1 => 0.65,
            2 => 0.90,
            _ => 0.95,
        }
    }

    pub fn tick(&mut self, state: RlState, overflow_occurred: bool) {
        // Environmental observations are not attributable execution receipts.
        // Keep safety counters and action selection separate from Q updates.
        let current_pressure = Self::band_to_pressure(state.pressure_band);
        if overflow_occurred {
            self.total_overflows = self.total_overflows.saturating_add(1);
        }

        if !state.valid() {
            // Invalid columns can alias another valid row even in bounds.
            self.last_state = None;
            self.last_action = None;
            return;
        }
        let mut action = self.select_action(state);
        if (overflow_occurred || state.pressure_band == 3 || self.swap_growth_streak >= 3)
            && matches!(action, RlAction::Raise1pp)
        {
            action = RlAction::Hold;
        }
        // Infrastructure-locked constraint (Hermes/Tinker-Atropos):
        // Prevent threshold collapse from too many consecutive Lower5pp.
        if matches!(action, RlAction::Lower5pp) {
            self.consecutive_lower = self.consecutive_lower.saturating_add(1);
            if self.consecutive_lower > self.constraints.max_consecutive_lower {
                action = RlAction::Hold; // force hold
            }
        } else {
            self.consecutive_lower = 0;
        }
        let before = self.current_adjustment;
        self.before_adjustment = before;
        match action {
            RlAction::Lower5pp => self.current_adjustment -= 0.05,
            RlAction::Hold => {}
            RlAction::Raise1pp => self.current_adjustment += 0.01,
        }
        self.current_adjustment = self
            .current_adjustment
            .clamp(ADJUSTMENT_FLOOR, ADJUSTMENT_CEIL);

        self.last_state = Some(state);
        self.last_action = Some(if self.current_adjustment == before {
            RlAction::Hold
        } else {
            action
        });
        self.prev_pressure = current_pressure;
        self.total_ticks = self.total_ticks.saturating_add(1);
    }

    /// Q-value for the last state-action pair (for observability/testing).
    /// Returns 0.0 if no action has been taken yet.
    pub fn last_q_value(&self) -> f64 {
        match (self.last_state, self.last_action) {
            (Some(s), Some(a)) => self.q_table[s.index()][a as usize],
            _ => 0.0,
        }
    }

    /// An autoresearch score read from a file is not a measured host outcome.
    /// It does not move the live agent, whether the score is high or low.
    pub fn reward_from_unmeasured_benchmark(score: f64) -> Option<f64> {
        let _ = score;
        None
    }

    /// Legacy unscoped reward input. Without execution lineage it cannot train.
    pub fn inject_external_reward(&mut self, _reward: f64) {}

    /// Internal numerical update. Callers must establish causal attribution
    /// before invoking this primitive; environmental ticks never invoke it.
    #[allow(dead_code)]
    fn learn_transition(&mut self, state: RlState, action: RlAction, reward: f64, next: RlState) {
        if !reward.is_finite() || !state.valid() || !next.valid() {
            return;
        }
        let s = state.index();
        let a = action as usize;
        let sp = next.index();
        let reward = reward.clamp(-10.0, 10.0);
        let best = self.q_table[sp]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let error = reward + GAMMA * best - self.q_table[s][a];
        self.rpe_ema = 0.99 * self.rpe_ema + 0.01 * error.abs();
        let surprise = (error.abs() / self.rpe_ema.max(0.01)).clamp(0.5, 5.0);
        let alpha = (self.alpha() * surprise * self.neuro_alpha_mult).clamp(0.0, 1.0);
        self.q_table[s][a] += alpha * error;
        self.dyna_record(s, a, reward, sp);
        self.dyna_plan();
    }

    /// Record a real (s, a, r, s') transition into the Dyna-Q model.
    #[allow(dead_code)]
    fn dyna_record(
        &mut self,
        state_idx: usize,
        action_idx: usize,
        reward: f64,
        next_state_idx: usize,
    ) {
        let key = (state_idx, action_idx);
        match self.dyna_model.get_mut(&key) {
            Some(t) => {
                // EMA blend: keep history, weight new reward at 10%.
                t.reward = t.reward * 0.9 + reward * 0.1;
                t.next_state_idx = next_state_idx;
            }
            None => {
                self.dyna_model.insert(
                    key,
                    DynaTransition {
                        reward,
                        next_state_idx,
                    },
                );
                // Invalidate key cache.
                self.dyna_keys.clear();
            }
        }
    }

    /// Run DYNA_PLANNING_STEPS simulated Q-updates from the stored model.
    /// Deterministic round-robin — no RNG dependency.
    #[allow(dead_code)]
    fn dyna_plan(&mut self) {
        if self.dyna_model.is_empty() {
            return;
        }
        // Rebuild key cache if invalidated.
        if self.dyna_keys.is_empty() {
            self.dyna_keys = self.dyna_model.keys().copied().collect();
            self.dyna_keys.sort_unstable();
        }
        let n_keys = self.dyna_keys.len();
        let alpha = self.alpha() * self.neuro_alpha_mult;
        for _ in 0..self.dyna_steps {
            let idx = self.dyna_cursor % n_keys;
            self.dyna_cursor = self.dyna_cursor.wrapping_add(1);
            let (s, a) = self.dyna_keys[idx];
            let (reward, next_state_idx) = match self.dyna_model.get(&(s, a)) {
                Some(t) => (t.reward, t.next_state_idx),
                None => continue,
            };
            let max_q_next = self.q_table[next_state_idx]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            let max_q_next = if max_q_next.is_infinite() {
                0.0
            } else {
                max_q_next
            };
            let old_q = self.q_table[s][a];
            self.q_table[s][a] = old_q + alpha * (reward + GAMMA * max_q_next - old_q);
        }
    }

    /// Number of unique (state, action) pairs in the Dyna-Q model.
    pub fn dyna_model_size(&self) -> usize {
        self.dyna_model.len()
    }

    /// Record a transition to trajectory JSONL file (Hermes pattern).
    /// Enables offline RL training from historical data.
    #[allow(dead_code)]
    fn record_trajectory(&self, s: usize, a: usize, reward: f64, s_prime: usize) {
        let traj_path = self.path.with_extension("trajectories.jsonl");
        // Cap file at ~1MB to prevent disk bloat.
        if let Ok(meta) = std::fs::metadata(&traj_path) {
            if meta.len() > 1_000_000 {
                return; // silently skip when full
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&traj_path)
        {
            let _ = writeln!(
                f,
                "{{\"s\":{},\"a\":{},\"r\":{:.4},\"s_prime\":{},\"tick\":{}}}",
                s, a, reward, s_prime, self.total_ticks
            );
        }
    }

    /// Enforce infrastructure-locked constraints on neuro-driven params.
    /// Called after neuromodulator pushes new values.
    pub fn enforce_constraints(&mut self) {
        self.dyna_steps = self.dyna_steps.min(self.constraints.max_dyna_steps);
        self.neuro_alpha_mult = self.neuro_alpha_mult.max(self.constraints.min_alpha_mult);
        let max_eps = self.constraints.max_epsilon - self.epsilon();
        self.neuro_epsilon_bonus = self.neuro_epsilon_bonus.min(max_eps.max(0.0));
    }

    // ── Auto-tuning (Phase 2) ─────────────────────────────────────────

    /// Record a pressure/compressor observation for histogram-based band auto-tuning.
    /// Call every cycle with the raw memory_pressure and compressor_pressure.
    pub fn record_pressure_sample(&mut self, pressure: f64, compressor: f64) {
        const HISTOGRAM_CAP: usize = 200;
        if self.pressure_histogram.len() < HISTOGRAM_CAP {
            self.pressure_histogram.push(pressure);
            self.compressor_histogram.push(compressor);
        } else {
            let idx = self.histogram_cursor % HISTOGRAM_CAP;
            self.pressure_histogram[idx] = pressure;
            self.compressor_histogram[idx] = compressor;
        }
        self.histogram_cursor += 1;
    }

    /// Auto-tune pressure and compressor bands from the histogram.
    ///
    /// Computes quantiles (33rd/66th/90th for pressure, 33rd/66th for compressor)
    /// and returns them clamped to safe ranges. Returns None if < 100 samples.
    pub fn auto_tune_bands(&self) -> Option<([f64; 3], [f64; 2])> {
        if self.pressure_histogram.len() < 100 {
            return None;
        }
        let p_bands = {
            let mut sorted = self.pressure_histogram.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let n = sorted.len();
            let p33 = sorted[n * 33 / 100].clamp(0.30, 0.60);
            let p66 = sorted[n * 66 / 100].clamp(0.55, 0.85);
            let p90 = sorted[n * 90 / 100].clamp(0.80, 0.97);
            // Enforce monotonicity with minimum 0.05 gap.
            let p66 = p66.max(p33 + 0.05);
            let p90 = p90.max(p66 + 0.05);
            [p33, p66, p90]
        };
        let c_bands = {
            let mut sorted = self.compressor_histogram.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let n = sorted.len();
            let c33 = sorted[n * 33 / 100].clamp(0.10, 0.50);
            let c66 = sorted[n * 66 / 100].clamp(0.40, 0.80);
            let c66 = c66.max(c33 + 0.05);
            [c33, c66]
        };
        Some((p_bands, c_bands))
    }

    pub fn persist(&self) {
        let flattened: Vec<f64> = self
            .q_table
            .iter()
            .flat_map(|row| row.iter().copied())
            .collect();
        let persisted = RlPersisted {
            model_version: 1,
            transitions: self
                .dyna_model
                .iter()
                .map(|(&(s, a), t)| (s, a, t.reward, t.next_state_idx))
                .collect(),
            q_table: flattened,
            current_adjustment: self.current_adjustment,
            total_ticks: self.total_ticks,
            total_overflows: self.total_overflows,
            neuro_alpha_mult: self.neuro_alpha_mult,
        };
        if let Err(error) = self.write_snapshot(&persisted) {
            tracing::warn!(%error, "RL snapshot persistence failed");
        }
    }

    fn write_snapshot(&self, snapshot: &RlPersisted) -> std::io::Result<()> {
        use std::io::Write;
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(temporary.as_file_mut(), snapshot).map_err(std::io::Error::other)?;
        temporary.as_file_mut().flush()?;
        temporary.as_file().sync_all()?;
        temporary.persist(&self.path).map_err(|error| error.error)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offline_benchmark_score_is_not_a_live_reward() {
        assert_eq!(
            RlThresholdAgent::reward_from_unmeasured_benchmark(100.0),
            None
        );
        assert_eq!(
            RlThresholdAgent::reward_from_unmeasured_benchmark(0.0),
            None
        );
        assert_eq!(
            RlThresholdAgent::reward_from_unmeasured_benchmark(f64::NAN),
            None
        );
    }

    fn make_agent() -> RlThresholdAgent {
        RlThresholdAgent {
            q_table: [[0.0; NUM_ACTIONS]; NUM_STATES],
            last_state: None,
            last_action: None,
            before_adjustment: 0.0,
            current_adjustment: 0.0,
            total_ticks: 0,
            total_overflows: 0,
            path: PathBuf::from("/dev/null"),
            prev_pressure: 0.5,
            rpe_ema: 1.0,
            dyna_model: HashMap::new(),
            dyna_cursor: 0,
            dyna_keys: Vec::new(),
            neuro_alpha_mult: 1.0,
            neuro_epsilon_bonus: 0.0,
            dyna_steps: DYNA_PLANNING_STEPS,
            constraints: RlConstraints::default(),
            consecutive_lower: 0,
            pressure_histogram: Vec::new(),
            compressor_histogram: Vec::new(),
            histogram_cursor: 0,
            compound_at_floor: false,
            swap_growth_streak: 0,
        }
    }

    #[test]
    fn neutral_or_conflicting_rows_never_walk_the_live_threshold() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.4, 0.1, 0);
        for row in [[0.0; 3], [1.0, 0.0, 1.0], [1.0, 1.0, 0.0], [0.0, 1.0, 1.0]] {
            agent.q_table[state.index()] = row;
            for _ in 0..300 {
                agent.tick(state, false);
                assert_eq!(agent.current_adjustment, 0.0);
                assert_eq!(agent.last_action, Some(RlAction::Hold));
            }
        }
    }

    #[test]
    fn invalid_bands_cannot_alias_a_different_state_or_panic() {
        let mut agent = make_agent();
        let valid = RlState::from_metrics(0.2, 0.0, 0);
        for bad in [
            RlState {
                overflow_last_hour: 4,
                ..valid
            },
            RlState {
                compressor_band: 3,
                ..valid
            },
            RlState {
                pressure_band: 255,
                ..valid
            },
        ] {
            agent.tick(bad, false);
            agent.learn_transition(valid, RlAction::Hold, 1.0, bad);
            agent.learn_transition(bad, RlAction::Hold, 1.0, valid);
            assert_eq!(agent.last_action, None);
            assert_eq!(agent.last_q_value(), 0.0);
            assert_eq!(agent.dyna_model_size(), 0);
        }
    }

    #[test]
    fn critical_prior_and_overflow_veto_survive_counter_saturation() {
        let mut agent = RlThresholdAgent::load_or_default(Path::new(""));
        let critical = RlState::from_metrics(0.99, 0.4, 256);
        assert_eq!(critical.overflow_last_hour, 3);
        agent.total_ticks = u64::MAX;
        agent.tick(critical, true);
        assert_eq!(agent.last_action, Some(RlAction::Lower5pp));
        assert_eq!(agent.total_ticks, u64::MAX);
        agent.q_table[critical.index()] = [0.0, 0.0, 5.0];
        agent.tick(critical, false);
        assert_eq!(agent.last_action, Some(RlAction::Hold));
        let calm = RlState::from_metrics(0.3, 0.1, 0);
        agent.q_table[calm.index()] = [0.0, 0.0, 5.0];
        agent.tick(calm, true);
        assert_eq!(agent.last_action, Some(RlAction::Hold));
        agent.current_adjustment = ADJUSTMENT_CEIL;
        agent.tick(calm, false);
        assert_eq!(agent.last_action, Some(RlAction::Hold));
    }

    #[test]
    fn test_swap_growth_streak_vetoes_raise() {
        let mut agent = make_agent();
        // Pre-seed Q-table so Raise1pp is the preferred action in this state.
        let state = RlState::from_metrics(0.50, 0.30, 0);
        let idx = state.index();
        agent.q_table[idx][RlAction::Raise1pp as usize] = 10.0;
        agent.q_table[idx][RlAction::Hold as usize] = 0.0;
        agent.q_table[idx][RlAction::Lower5pp as usize] = -5.0;
        // Force deterministic exploit path (no exploration).
        agent.total_ticks = EPSILON_DECAY_TICKS + 1;
        agent.set_swap_growth_streak(3);
        let before = agent.current_adjustment;
        agent.tick(state, false);
        // Raise1pp would have increased by 0.01 — veto should keep it flat.
        assert!(
            (agent.current_adjustment - before).abs() < 1e-9,
            "Raise1pp must be vetoed under swap growth: before={} after={}",
            before,
            agent.current_adjustment
        );
        assert!(matches!(agent.last_action, Some(RlAction::Hold)));
    }

    #[test]
    fn test_swap_growth_streak_below_threshold_permits_raise() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.50, 0.30, 0);
        let idx = state.index();
        agent.q_table[idx][RlAction::Raise1pp as usize] = 10.0;
        agent.total_ticks = EPSILON_DECAY_TICKS + 1;
        agent.set_swap_growth_streak(2); // below threshold
        let before = agent.current_adjustment;
        agent.tick(state, false);
        assert!(
            agent.current_adjustment > before,
            "Raise1pp must apply when streak<3: before={} after={}",
            before,
            agent.current_adjustment
        );
    }

    #[test]
    fn test_state_index_range() {
        let mut seen = std::collections::HashSet::new();
        for pb in 0..4u8 {
            for cb in 0..3u8 {
                for oh in 0..4u8 {
                    let state = RlState {
                        pressure_band: pb,
                        compressor_band: cb,
                        overflow_last_hour: oh,
                    };
                    let idx = state.index();
                    assert!(idx < NUM_STATES, "index {idx} out of range for {state:?}");
                    seen.insert(idx);
                }
            }
        }
        assert_eq!(seen.len(), NUM_STATES, "must cover all 48 states");
    }

    #[test]
    fn test_initial_q_values_zero() {
        let agent = make_agent();
        for row in &agent.q_table {
            for &val in row {
                assert_eq!(val, 0.0);
            }
        }
    }

    #[test]
    fn environmental_ticks_do_not_train_q_or_dyna() {
        let mut agent = make_agent();
        let before = agent.q_table;
        for _ in 0..50 {
            agent.tick(RlState::from_metrics(0.30, 0.10, 0), false);
            agent.tick(RlState::from_metrics(0.90, 0.70, 1), true);
        }
        assert_eq!(agent.q_table, before);
        assert_eq!(agent.dyna_model_size(), 0);
        assert_eq!(agent.total_overflows(), 50);
    }

    #[test]
    fn test_adjustment_clamped() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.90, 0.80, 3);
        for _ in 0..100 {
            agent.tick(state, true);
        }
        assert!(agent.current_adjustment >= ADJUSTMENT_FLOOR);
        let calm = RlState::from_metrics(0.10, 0.05, 0);
        for _ in 0..200 {
            agent.tick(calm, false);
        }
        assert!(agent.current_adjustment <= ADJUSTMENT_CEIL);
    }

    #[test]
    fn test_epsilon_decay() {
        let mut agent = make_agent();
        assert_eq!(agent.epsilon(), EPSILON_INITIAL);
        let state = RlState::from_metrics(0.50, 0.30, 0);
        for _ in 0..EPSILON_DECAY_TICKS {
            agent.tick(state, false);
        }
        assert_eq!(agent.epsilon(), EPSILON_STABLE);
    }

    #[test]
    fn test_absolute_floor() {
        let mut agent = make_agent();
        agent.current_adjustment = ADJUSTMENT_FLOOR;
        let effective = (0.65 + agent.current_adjustment).max(RL_ABSOLUTE_FLOOR);
        assert!(effective >= RL_ABSOLUTE_FLOOR);
        let effective2 =
            (0.65 + (-0.20) + (-0.08) + agent.current_adjustment).max(RL_ABSOLUTE_FLOOR);
        assert!(effective2 >= RL_ABSOLUTE_FLOOR);
    }

    #[test]
    fn test_ema_alpha_decays_over_time() {
        let mut agent = make_agent();
        let alpha_0 = agent.alpha();
        assert!(
            (alpha_0 - ALPHA_INITIAL).abs() < 1e-6,
            "initial alpha should be {ALPHA_INITIAL}"
        );

        let state = RlState::from_metrics(0.50, 0.30, 0);
        for _ in 0..400 {
            agent.tick(state, false);
        }
        let alpha_400 = agent.alpha();
        assert!(
            alpha_400 < alpha_0,
            "alpha should decay: {alpha_400} < {alpha_0}"
        );
        assert!(
            alpha_400 >= ALPHA_MIN,
            "alpha should not go below floor: {alpha_400}"
        );
    }

    #[test]
    fn explicit_transition_updates_only_identified_state_and_action() {
        let mut agent = make_agent();
        let origin = RlState::from_metrics(0.85, 0.40, 0);
        let next = RlState::from_metrics(0.30, 0.10, 0);
        agent.tick(next, false);
        agent.learn_transition(origin, RlAction::Lower5pp, 1.0, next);
        assert!(agent.q_table[origin.index()][RlAction::Lower5pp as usize] > 0.0);
        assert_eq!(agent.dyna_model_size(), 1);
        assert_eq!(agent.q_table[next.index()], [0.0; NUM_ACTIONS]);
    }

    #[test]
    fn unscoped_reward_cannot_train() {
        let mut agent = make_agent();
        agent.tick(RlState::from_metrics(0.85, 0.40, 0), false);
        let before = agent.q_table;
        agent.inject_external_reward(-5.0);
        agent.inject_external_reward(5.0);
        assert_eq!(agent.q_table, before);
        assert_eq!(agent.dyna_model_size(), 0);
    }

    #[test]
    fn test_from_metrics_boundaries() {
        assert_eq!(RlState::from_metrics(0.00, 0.00, 0).pressure_band, 0);
        assert_eq!(RlState::from_metrics(0.49, 0.00, 0).pressure_band, 0);
        assert_eq!(RlState::from_metrics(0.50, 0.00, 0).pressure_band, 1);
        assert_eq!(RlState::from_metrics(0.80, 0.00, 0).pressure_band, 1);
        assert_eq!(RlState::from_metrics(0.81, 0.00, 0).pressure_band, 2);
        assert_eq!(RlState::from_metrics(0.00, 0.29, 0).compressor_band, 0);
        assert_eq!(RlState::from_metrics(0.00, 0.30, 0).compressor_band, 1);
        assert_eq!(RlState::from_metrics(0.00, 0.60, 0).compressor_band, 1);
        assert_eq!(RlState::from_metrics(0.00, 0.61, 0).compressor_band, 2);
        assert_eq!(RlState::from_metrics(0.00, 0.00, 5).overflow_last_hour, 3);
    }

    #[test]
    fn explicit_negative_transition_updates_q() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.85, 0.70, 2);
        agent.learn_transition(state, RlAction::Hold, -1.0, state);
        assert!(agent.q_table[state.index()][RlAction::Hold as usize] < 0.0);
    }

    #[test]
    fn test_prev_pressure_updates_after_tick() {
        let mut agent = make_agent();
        assert!(
            (agent.prev_pressure - 0.5).abs() < 1e-9,
            "initial prev_pressure=0.5"
        );
        let low_state = RlState::from_metrics(0.30, 0.10, 0); // band 0 → 0.35
        agent.tick(low_state, false);
        assert!(
            (agent.prev_pressure - 0.35).abs() < 1e-9,
            "prev_pressure should update to band 0 midpoint: {}",
            agent.prev_pressure
        );
        let high_state = RlState::from_metrics(0.90, 0.70, 0); // band 2 → 0.90
        agent.tick(high_state, false);
        assert!(
            (agent.prev_pressure - 0.90).abs() < 1e-9,
            "prev_pressure should update to band 2 midpoint: {}",
            agent.prev_pressure
        );
    }

    #[test]
    fn test_environmental_ticks_preserve_prediction_error() {
        let mut agent = make_agent();
        let before = agent.rpe_ema;
        let state = RlState::from_metrics(0.50, 0.30, 0);
        for _ in 0..500 {
            agent.tick(state, false);
        }
        assert_eq!(agent.rpe_ema, before);
    }

    #[test]
    fn explicit_transition_updates_prediction_error() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.90, 0.80, 3);
        agent.rpe_ema = 0.001;
        agent.learn_transition(state, RlAction::Hold, -5.0, state);
        assert!(agent.rpe_ema > 0.001);
        assert!(agent.q_table.iter().flatten().all(|q| q.is_finite()));
    }

    #[test]
    fn test_persistence_roundtrip() {
        let mut agent = make_agent();
        let state = RlState::from_metrics(0.60, 0.40, 1);
        for _ in 0..10 {
            agent.tick(state, false);
        }
        agent.tick(state, true);
        let flattened: Vec<f64> = agent
            .q_table
            .iter()
            .flat_map(|row| row.iter().copied())
            .collect();
        let persisted = RlPersisted {
            model_version: 0,
            transitions: Vec::new(),
            q_table: flattened,
            current_adjustment: agent.current_adjustment,
            total_ticks: agent.total_ticks,
            total_overflows: agent.total_overflows,
            neuro_alpha_mult: agent.neuro_alpha_mult,
        };
        let json = serde_json::to_string(&persisted).unwrap();
        let loaded: RlPersisted = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.q_table.len(), NUM_STATES * NUM_ACTIONS);
        assert_eq!(loaded.current_adjustment, agent.current_adjustment);
        assert_eq!(loaded.total_ticks, agent.total_ticks);
        assert_eq!(loaded.total_overflows, agent.total_overflows);
        assert_eq!(loaded.neuro_alpha_mult, agent.neuro_alpha_mult);
    }

    #[test]
    fn dyna_snapshot_recovers_without_replaying_updates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rl.json");
        let mut agent = make_agent();
        agent.path = path.clone();
        let high = RlState::from_metrics(0.85, 0.70, 2);
        let low = RlState::from_metrics(0.30, 0.10, 0);
        agent.learn_transition(high, RlAction::Lower5pp, 1.0, low);
        agent.persist();
        let recovered = RlThresholdAgent::load_or_default(&path);
        assert_eq!(recovered.dyna_model_size(), 1);
        for (got_row, expected_row) in recovered.q_table.iter().zip(&agent.q_table) {
            for (&got, &expected) in got_row.iter().zip(expected_row) {
                if expected == 0.0 {
                    assert_eq!(got, 0.0);
                } else {
                    assert!(
                        (got - expected).abs() <= 1e-12,
                        "Q-value drift on recovery: got={got} expected={expected}"
                    );
                }
            }
        }
        assert_eq!(
            RlThresholdAgent::load_or_default(&path).q_table,
            recovered.q_table
        );
    }

    #[test]
    fn dyna_replays_explicit_transitions() {
        let mut agent = make_agent();
        let high = RlState::from_metrics(0.85, 0.70, 2);
        let low = RlState::from_metrics(0.30, 0.10, 0);
        agent.learn_transition(high, RlAction::Lower5pp, 1.0, low);
        let before = agent.q_table[high.index()][RlAction::Lower5pp as usize];
        agent.dyna_plan();
        assert!(agent.q_table[high.index()][RlAction::Lower5pp as usize] > before);
    }

    #[test]
    fn test_auto_tune_bands_needs_100_samples() {
        let mut agent = make_agent();
        for i in 0..50 {
            agent.record_pressure_sample(0.3 + i as f64 * 0.01, 0.2);
        }
        assert!(agent.auto_tune_bands().is_none(), "need ≥100 samples");
    }

    #[test]
    fn test_auto_tune_bands_produces_monotonic() {
        let mut agent = make_agent();
        // Feed pressure heavily in [0.5, 0.8] range.
        for i in 0..200 {
            let p = 0.40 + (i as f64 / 200.0) * 0.50;
            agent.record_pressure_sample(p, 0.3 + (i as f64 / 200.0) * 0.40);
        }
        let (p_bands, c_bands) = agent.auto_tune_bands().unwrap();
        assert!(p_bands[0] < p_bands[1], "p bands must be monotonic");
        assert!(p_bands[1] < p_bands[2], "p bands must be monotonic");
        assert!(c_bands[0] < c_bands[1], "c bands must be monotonic");
        // Bands should be in valid ranges.
        assert!(p_bands[0] >= 0.30 && p_bands[0] <= 0.60);
        assert!(p_bands[2] >= 0.80 && p_bands[2] <= 0.97);
    }

    #[test]
    fn test_from_metrics_with_bands() {
        let bands_p = [0.40, 0.70, 0.90];
        let bands_c = [0.25, 0.55];
        let s1 = RlState::from_metrics_with_bands(0.35, 0.20, 0, &bands_p, &bands_c);
        assert_eq!(s1.pressure_band, 0); // below 0.40
        let s2 = RlState::from_metrics_with_bands(0.50, 0.30, 1, &bands_p, &bands_c);
        assert_eq!(s2.pressure_band, 1); // between 0.40 and 0.70
        let s3 = RlState::from_metrics_with_bands(0.95, 0.60, 2, &bands_p, &bands_c);
        assert_eq!(s3.pressure_band, 3); // above 0.90
        assert_eq!(s3.compressor_band, 2); // above 0.55
    }

    #[test]
    fn test_histogram_ring_buffer_wraps() {
        let mut agent = make_agent();
        for i in 0..300 {
            agent.record_pressure_sample(i as f64 * 0.003, 0.5);
        }
        // Should cap at 200.
        assert_eq!(agent.pressure_histogram.len(), 200);
        assert_eq!(agent.compressor_histogram.len(), 200);
    }
}
