//! Unified persistence layer for all learned state.
//!
//! Single file, single struct. To add a new persisted component:
//! 1. Add a field to [`LearnedState`] with `#[serde(default)]`
//! 2. Populate it in [`LearnedState::collect`]
//! 3. Restore it in [`LearnedState::apply`]
//!
//! That's it. No daemon wiring changes needed.
//!
//! ## Self-improvement
//! Before each persist, `self_improve()` prunes stale data and decays old signals.
//! After each restore, `validate()` detects corrupt/out-of-range state and resets it.
//! The `RestoreQualityMonitor` tracks whether restored state helps or hurts,
//! and can trigger partial resets if the restored state is stale.

use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use std::collections::HashMap;

use crate::engine::adaptive_intelligence::AdaptiveIntelligence;
use crate::engine::causal_graph::{CausalEdge, CausalGraph};
use crate::engine::companion_graph::CompanionGraph;
use crate::engine::data_medallion::DataMedallionPersisted;
use crate::engine::decision_ledger::DecisionLedger;
use crate::engine::effect_ledger::EffectLedgerPersisted;
use crate::engine::effectiveness_tracker::{EffectivenessTracker, ProcessEffectiveness};
use crate::engine::exploration_scheduler::ExplorationSchedulerPersisted;
use crate::engine::local_consolidation::LocalConsolidator;
use crate::engine::maintenance_state::MaintenanceState;
use crate::engine::meta_cognition::MetaCognition;
use crate::engine::microexperiment_lab::MicroexperimentLabPersisted;
use crate::engine::nars_belief::{ArousalState, DriftDetector};
use crate::engine::nested_learner::NestedLearner;
use crate::engine::neuromodulator::NeuroState;
use crate::engine::optimization_skills::{OptimizationSkill, SkillRegistry};
use crate::engine::outcome_tracker::{
    sanitize_pattern_weights, OutcomeTracker, OutcomeTrackerPersisted,
};
use crate::engine::overflow_guard::OverflowHistory;
use crate::engine::predictive_agent::SpecialistAccuracyTracker;
use crate::engine::process_baseline::ProcessBaselineMap;
use crate::engine::signal_intelligence::{SignalIntelligence, SignalIntelligencePersisted};
use crate::engine::telemetry_medallion::TelemetryMedallionPersisted;
use crate::engine::types::FrozenStatePersisted;
use crate::engine::unfreeze_decay::TauEstimate;

/// Adaptive parameters that replace hardcoded thresholds.
///
/// Every field has a safe default matching the original hardcoded value,
/// a valid range enforced by `validate()`, and a learning pathway that
/// adjusts it from outcome data.  Persisted via `LearnedState` so learned
/// values survive daemon restarts.
///
/// ## Adding a new parameter
/// 1. Add a `#[serde(default = "default_X")]` field here
/// 2. Add a clamp rule in `LearnableParams::validate()`
/// 3. Wire the consumer to read `learnable.X` instead of its hardcoded constant
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnableParams {
    // ── Kalman filter tuning ──────────────────────────────────────────
    /// Kalman measurement noise for pressure filter.
    /// Lower = trusts measurements more. Auto-tuned from innovation variance.
    #[serde(default = "lp_kalman_pressure_r")]
    pub kalman_pressure_r: f64,

    /// Kalman process noise for pressure filter.
    #[serde(default = "lp_kalman_pressure_q")]
    pub kalman_pressure_q: f64,

    // ── RL state discretization ───────────────────────────────────────
    /// Pressure band boundaries for Q-table state discretization.
    /// Auto-tuned from pressure histogram quantiles (33rd/66th/90th).
    #[serde(default = "lp_rl_pressure_bands")]
    pub rl_pressure_bands: [f64; 3],

    /// Compressor band boundaries for Q-table state discretization.
    #[serde(default = "lp_rl_compressor_bands")]
    pub rl_compressor_bands: [f64; 2],

    // ── Zone learning ─────────────────────────────────────────────────
    /// Zone feedback learning rate. Auto-tuned: halved on oscillation, doubled on stall.
    #[serde(default = "lp_zone_alpha")]
    pub zone_alpha: f64,

    // ── Outcome tracker ───────────────────────────────────────────────
    /// Seconds to wait before checking outcome (per-process adaptive in Phase 7).
    #[serde(default = "lp_outcome_wait_secs")]
    pub outcome_wait_secs: u64,

    /// Minimum pressure drop to count as effective.
    #[serde(default = "lp_outcome_effective_threshold")]
    pub outcome_effective_threshold: f64,

    /// Pressure similarity band for experience memory queries.
    #[serde(default = "lp_experience_pressure_band")]
    pub experience_pressure_band: f64,

    // ── NARS belief system ────────────────────────────────────────────
    /// Frequency shift threshold for drift detection.
    #[serde(default = "lp_nars_drift_threshold")]
    pub nars_drift_threshold: f64,

    /// Per-persist confidence decay factor (Bayesian forgetting).
    #[serde(default = "lp_nars_decay_factor")]
    pub nars_decay_factor: f32,

    // ── Signal intelligence ───────────────────────────────────────────
    /// CUSUM drift magnitude parameter.
    #[serde(default = "lp_cusum_k")]
    pub cusum_k: f64,

    /// CUSUM threshold parameter.
    #[serde(default = "lp_cusum_h")]
    pub cusum_h: f64,

    /// PID target pressure (below = fine, above = error accumulates).
    #[serde(default = "lp_pid_target")]
    pub pid_target: f64,

    /// PID leaky integrator decay (prevents windup).
    #[serde(default = "lp_pid_decay")]
    pub pid_decay: f64,

    // ── Fluidity ──────────────────────────────────────────────────────
    /// WindowServer CPU spike threshold (%).
    #[serde(default = "lp_ws_spike_threshold")]
    pub ws_spike_threshold: f32,

    /// Fluidity degraded threshold (0–1).
    #[serde(default = "lp_fluidity_degraded_threshold")]
    pub fluidity_degraded_threshold: f32,

    // ── Hazard model ──────────────────────────────────────────────────
    /// Online hazard retrain learning rate.
    #[serde(default = "lp_hazard_lr")]
    pub hazard_lr: f64,

    // ── Memory budget ─────────────────────────────────────────────────
    /// Max fraction of allocatable RAM for foreground processes.
    #[serde(default = "lp_max_foreground_share")]
    pub max_foreground_share: f64,

    /// Max fraction of allocatable RAM for background processes.
    #[serde(default = "lp_max_background_share")]
    pub max_background_share: f64,

    // ── Meta-learning (Phase 6) ───────────────────────────────────────
    /// EMA of global effectiveness (for meta-learning velocity detection).
    #[serde(default)]
    pub meta_effectiveness_ema: f64,

    /// EMA of |param_delta|/cycle (learning velocity).
    #[serde(default)]
    pub meta_learning_velocity: f64,

    // ── Provenance ────────────────────────────────────────────────────
    /// Total tuning cycles that have contributed to these parameters.
    #[serde(default)]
    pub tuning_cycles: u64,

    // ── Diagnostics ───────────────────────────────────────────────────
    /// True when `nars_decay_factor` is stuck near its 0.90 floor (B5).
    /// At the floor, beliefs decay maximally fast and are therefore unreliable.
    /// Exposed as a diagnostic flag so future decision logic can reduce
    /// confidence in NARS outputs when this is set.
    #[serde(default)]
    pub nars_beliefs_stale: bool,

    /// Phase 4.3 WIRED (Sprint 10, 2026-05-16) — guard recording every
    /// learnable-parameter shift produced by `self_improve`, with cooldown
    /// plus recency-window logic to decide when restore-quality justifies a
    /// rollback. Lives next to the params it guards. Persisted so the
    /// recent-shifts ring buffer + cooldown survive a daemon restart.
    /// `Option<>` for backward-compat with old learned_state.json files.
    #[serde(default)]
    pub policy_rollback_guard: Option<PolicyRollbackGuard>,

    /// Motive for an RSI proposal emitted by `meta_learn`. Not persisted:
    /// a restart must observe the stuck/converged pattern again before a
    /// new candidate is allowed to exist.
    #[serde(skip)]
    rsi_motive: Option<crate::engine::rsi::RsiMotive>,
}

// ── LearnableParams defaults (match original hardcoded values) ─────────
fn lp_kalman_pressure_r() -> f64 {
    0.02
}
fn lp_kalman_pressure_q() -> f64 {
    0.005
}
fn lp_rl_pressure_bands() -> [f64; 3] {
    [0.50, 0.80, 0.92]
}
fn lp_rl_compressor_bands() -> [f64; 2] {
    [0.30, 0.60]
}
fn lp_zone_alpha() -> f64 {
    0.005
}
fn lp_outcome_wait_secs() -> u64 {
    30
}
fn lp_outcome_effective_threshold() -> f64 {
    0.01
}
fn lp_experience_pressure_band() -> f64 {
    0.10
}
fn lp_nars_drift_threshold() -> f64 {
    0.20
}
fn lp_nars_decay_factor() -> f32 {
    0.95
}
fn lp_cusum_k() -> f64 {
    0.02
}
fn lp_cusum_h() -> f64 {
    0.12
}
fn lp_pid_target() -> f64 {
    0.65
}
fn lp_pid_decay() -> f64 {
    0.98
}
fn lp_ws_spike_threshold() -> f32 {
    25.0
}
fn lp_fluidity_degraded_threshold() -> f32 {
    0.65
}
fn lp_hazard_lr() -> f64 {
    0.01
}
fn lp_max_foreground_share() -> f64 {
    0.40
}
fn lp_max_background_share() -> f64 {
    0.15
}

impl Default for LearnableParams {
    fn default() -> Self {
        Self {
            kalman_pressure_r: lp_kalman_pressure_r(),
            kalman_pressure_q: lp_kalman_pressure_q(),
            rl_pressure_bands: lp_rl_pressure_bands(),
            rl_compressor_bands: lp_rl_compressor_bands(),
            zone_alpha: lp_zone_alpha(),
            outcome_wait_secs: lp_outcome_wait_secs(),
            outcome_effective_threshold: lp_outcome_effective_threshold(),
            experience_pressure_band: lp_experience_pressure_band(),
            nars_drift_threshold: lp_nars_drift_threshold(),
            nars_decay_factor: lp_nars_decay_factor(),
            cusum_k: lp_cusum_k(),
            cusum_h: lp_cusum_h(),
            pid_target: lp_pid_target(),
            pid_decay: lp_pid_decay(),
            ws_spike_threshold: lp_ws_spike_threshold(),
            fluidity_degraded_threshold: lp_fluidity_degraded_threshold(),
            hazard_lr: lp_hazard_lr(),
            max_foreground_share: lp_max_foreground_share(),
            max_background_share: lp_max_background_share(),
            meta_effectiveness_ema: 0.0,
            meta_learning_velocity: 0.0,
            tuning_cycles: 0,
            nars_beliefs_stale: false,
            policy_rollback_guard: None,
            rsi_motive: None,
        }
    }
}

impl LearnableParams {
    /// Clamp all values to their safe ranges.
    pub fn validate(&mut self) {
        self.kalman_pressure_r = self.kalman_pressure_r.clamp(0.001, 0.5);
        self.kalman_pressure_q = self.kalman_pressure_q.clamp(0.001, 0.1);

        // RL pressure bands must be monotonically increasing in safe ranges.
        self.rl_pressure_bands[0] = self.rl_pressure_bands[0].clamp(0.30, 0.60);
        self.rl_pressure_bands[1] = self.rl_pressure_bands[1].clamp(0.55, 0.85);
        self.rl_pressure_bands[2] = self.rl_pressure_bands[2].clamp(0.80, 0.97);
        // Enforce monotonicity.
        if self.rl_pressure_bands[1] <= self.rl_pressure_bands[0] + 0.05 {
            self.rl_pressure_bands[1] = self.rl_pressure_bands[0] + 0.05;
        }
        if self.rl_pressure_bands[2] <= self.rl_pressure_bands[1] + 0.05 {
            self.rl_pressure_bands[2] = self.rl_pressure_bands[1] + 0.05;
        }

        self.rl_compressor_bands[0] = self.rl_compressor_bands[0].clamp(0.10, 0.50);
        self.rl_compressor_bands[1] = self.rl_compressor_bands[1].clamp(0.40, 0.80);
        if self.rl_compressor_bands[1] <= self.rl_compressor_bands[0] + 0.05 {
            self.rl_compressor_bands[1] = self.rl_compressor_bands[0] + 0.05;
        }

        self.zone_alpha = self.zone_alpha.clamp(0.001, 0.05);
        self.outcome_wait_secs = self.outcome_wait_secs.clamp(10, 60);
        self.outcome_effective_threshold = self.outcome_effective_threshold.clamp(0.005, 0.05);
        self.experience_pressure_band = self.experience_pressure_band.clamp(0.02, 0.25);
        self.nars_drift_threshold = self.nars_drift_threshold.clamp(0.05, 0.40);
        // B5 fix (round-3): raise decay floor 0.80 → 0.90.
        // Previously 7 persist cycles collapsed confidence to 0.80^7 ≈ 0.21
        // (79% evidence lost). New floor 0.90^7 ≈ 0.48 retains half the mass.
        self.nars_decay_factor = self.nars_decay_factor.clamp(0.90, 0.99);
        self.cusum_k = self.cusum_k.clamp(0.005, 0.10);
        self.cusum_h = self.cusum_h.clamp(0.05, 0.30);
        self.pid_target = self.pid_target.clamp(0.40, 0.85);
        self.pid_decay = self.pid_decay.clamp(0.90, 0.999);
        self.ws_spike_threshold = self.ws_spike_threshold.clamp(10.0, 50.0);
        self.fluidity_degraded_threshold = self.fluidity_degraded_threshold.clamp(0.30, 0.90);
        self.hazard_lr = self.hazard_lr.clamp(0.001, 0.1);
        self.max_foreground_share = self.max_foreground_share.clamp(0.20, 0.60);
        self.max_background_share = self.max_background_share.clamp(0.05, 0.30);
        self.meta_effectiveness_ema = self.meta_effectiveness_ema.clamp(0.0, 1.0);
        self.meta_learning_velocity = self.meta_learning_velocity.clamp(0.0, 1.0);
    }

    /// Second-order meta-learning: adjust learning rates based on system behavior.
    ///
    /// Called every 500 cycles. Tracks two signals:
    /// - `meta_effectiveness_ema`: EMA of overall optimization effectiveness
    /// - `meta_learning_velocity`: EMA of |param_delta| per tuning cycle
    ///
    /// Decision matrix:
    /// - Velocity low + effectiveness falling → stuck: multiply rates ×1.5 (explore more)
    /// - Velocity low + effectiveness stable  → converged: multiply rates ×0.8 (slow down)
    /// - Velocity high → actively adapting: no change
    ///
    /// Safety: only adjusts learning *rates*, never safety thresholds. All clamped.
    pub fn meta_learn(&mut self, current_effectiveness: f64, param_delta: f64) {
        // Update meta EMA trackers
        let alpha = 0.01; // very slow: half-life ≈ 69 cycles at 500-cycle intervals
        self.meta_effectiveness_ema =
            (1.0 - alpha) * self.meta_effectiveness_ema + alpha * current_effectiveness;
        self.meta_learning_velocity =
            (1.0 - alpha) * self.meta_learning_velocity + alpha * param_delta.abs();
        self.tuning_cycles += 1;

        // Need at least 3 meta-learning cycles before acting
        if self.tuning_cycles < 3 {
            return;
        }

        let velocity_low = self.meta_learning_velocity < 0.005;
        let effectiveness_falling = current_effectiveness < self.meta_effectiveness_ema - 0.02;
        let effectiveness_stable =
            (current_effectiveness - self.meta_effectiveness_ema).abs() < 0.02;

        if velocity_low && effectiveness_falling {
            self.rsi_motive = Some(crate::engine::rsi::RsiMotive::StuckExplore);
            // Stuck: increase exploration — multiply learning rates ×1.5.
            //
            // B4 fix (round-3): cap at an *interim* ceiling (half of the hard
            // clamp in `validate()`) before assignment so a crash between the
            // multiply and the next `validate()` call leaves rates in a still-
            // sane range.  Hard clamps: zone_alpha ≤ 0.05, hazard_lr ≤ 0.1.
            const ZONE_ALPHA_INTERIM_MAX: f64 = 0.025; // 0.05 / 2
            const HAZARD_LR_INTERIM_MAX: f64 = 0.05; // 0.1 / 2
                                                     // Phase 4.3 WIRED — record pre-shift value so the rollback guard
                                                     // can revert if the next 5 min of quality data argues this
                                                     // accelerated learning hurt more than it helped.
            let prev_zone_alpha = self.zone_alpha;
            self.zone_alpha = (self.zone_alpha * 1.5).min(ZONE_ALPHA_INTERIM_MAX);
            self.hazard_lr = (self.hazard_lr * 1.5).min(HAZARD_LR_INTERIM_MAX);
            self.policy_rollback_guard
                .get_or_insert_with(|| PolicyRollbackGuard::new(0.35))
                .record_shift(
                    PolicyShiftKind::ZoneAlpha,
                    prev_zone_alpha,
                    std::time::SystemTime::now(),
                );
            self.nars_decay_factor = (self.nars_decay_factor * 0.98).max(0.90); // faster forgetting (bounded by new 0.90 floor — B5)
        } else if velocity_low && effectiveness_stable {
            self.rsi_motive = Some(crate::engine::rsi::RsiMotive::ConvergedSlow);
            // Converged: slow down — multiply learning rates ×0.8
            // Phase 4.3 WIRED — record the slow-down shift too; the
            // rollback path doesn't discriminate between speedups and
            // slowdowns, only "did the change hurt quality".
            let prev_zone_alpha = self.zone_alpha;
            self.zone_alpha *= 0.8;
            self.hazard_lr *= 0.8;
            self.nars_decay_factor = (self.nars_decay_factor * 1.005).min(0.99);
            // slower forgetting
            self.policy_rollback_guard
                .get_or_insert_with(|| PolicyRollbackGuard::new(0.35))
                .record_shift(
                    PolicyShiftKind::ZoneAlpha,
                    prev_zone_alpha,
                    std::time::SystemTime::now(),
                );
        }
        // High velocity → actively adapting, no change needed

        // Re-validate after adjustment
        self.validate();

        // When decay is at floor, beliefs are unreliable — mark stale so
        // decision makers can reduce confidence in NARS outputs.
        // Threshold shifted with the new 0.90 floor (B5): mark stale when
        // within 2pp of the floor, indicating decay is stuck.
        self.nars_beliefs_stale = self.nars_decay_factor <= 0.92;
    }

    /// A typed RSI proposal. `meta_learn` still adjusts rates in-generation;
    /// this is the candidate that must travel Foundry → replay → shadow →
    /// canary → Survival before it can become a generation.
    /// The generating signal is meta-effectiveness; later promotion may not
    /// use that same EMA as the success metric.
    pub fn take_rsi_proposal(
        &mut self,
        cycle: u64,
        _capability_revision: u64,
    ) -> Option<crate::engine::rsi::CandidateProposal> {
        let motive = self.rsi_motive.take()?;
        let hypothesis = match motive {
            crate::engine::rsi::RsiMotive::StuckExplore => {
                "learning velocity collapsed while effectiveness was falling"
            }
            crate::engine::rsi::RsiMotive::ConvergedSlow => {
                "learning velocity collapsed while effectiveness was stable"
            }
            crate::engine::rsi::RsiMotive::OptionalWorkWithoutValue
            | crate::engine::rsi::RsiMotive::JaneliaEligible
            | crate::engine::rsi::RsiMotive::PoorlyModeledRegime => return None,
        };
        Some(crate::engine::rsi::CandidateProposal {
            candidate_id: crate::engine::rsi::CandidateId(0),
            parent_generation: crate::engine::rsi::GenerationId(0),
            origin: crate::engine::rsi::ProposalOrigin::MetaLearn,
            motive,
            generating_signal: crate::engine::rsi::GeneratingSignal::MetaEffectiveness,
            surface: crate::engine::evolvable::EvolvableSurface::ExplorationRate,
            hypothesis: hypothesis.to_string(),
            proposed_delta: -0.10,
            abort_if_thermal: true,
            abort_if_pressure: 0.65,
            estimated_cost: 1.0,
            confidence: 0.35,
            created_cycle: cycle,
            rust_source: None,
            core_target: None,
        })
    }
}

/// Everything Apollo learns at runtime, in one serializable struct.
///
/// All fields use `#[serde(default)]` so old files missing new fields
/// deserialize cleanly — components fall back to cold-start defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnedState {
    /// Schema version for forward compatibility.
    #[serde(default = "default_version")]
    pub version: u32,

    /// Signal intelligence: hazard model, MPC, Kalman, zones, utility EMAs.
    #[serde(default)]
    pub signal_intelligence: Option<SignalIntelligencePersisted>,

    /// Outcome tracker: Bayesian weights, experience memory, causal graph, HRPO.
    #[serde(default)]
    pub outcome_tracker: Option<OutcomeTrackerPersisted>,

    /// Specialist voting accuracy weights (4 floats).
    #[serde(default)]
    pub specialist_accuracy: Option<SpecialistAccuracyTracker>,

    /// Metadata: how many persist cycles this state has survived.
    #[serde(default)]
    pub persist_generations: u32,

    /// Restore quality: effectiveness in the first 50 cycles after last restore.
    /// Persisted so we can compare across restarts.
    #[serde(default)]
    pub last_restore_quality: Option<f64>,

    /// Pending trial skill: (skill_name, pressure_before_trial).
    /// If the daemon restarts mid-trial, this lets the next cycle record the
    /// trial result instead of silently dropping it.
    #[serde(default)]
    pub pending_trial_skill: Option<(String, f64)>,

    /// Optimization skills — persisted here so a single file captures all learned state.
    ///
    /// When present, this field takes precedence over `optimization_skills.json`.
    /// During the transition period, both files are written (dual-write).
    /// `None` means no skills were persisted — cold start or old file format.
    #[serde(default)]
    pub skill_registry: Option<HashMap<String, OptimizationSkill>>,

    /// Overflow guard history — persisted here so overflow events and adaptive
    /// thresholds survive crashes and reboots without depending solely on
    /// `overflow_history.json`.  Dual-write: the guard still writes its own
    /// file as a fallback.  `None` on first run or old file format.
    #[serde(default)]
    pub overflow_guard_history: Option<OverflowHistory>,

    /// Historical compatibility field. Only the dedicated same-boot
    /// frozen-state snapshot can supply crash-recovery ownership.
    #[serde(default)]
    pub frozen_pids: Option<FrozenStatePersisted>,

    /// Unified effectiveness scores per process.
    #[serde(default)]
    pub effectiveness_tracker: Option<HashMap<String, ProcessEffectiveness>>,

    /// Global arousal EMA state — persisted so crisis context survives restarts.
    /// Without this, the daemon starts cold (arousal=0.0) after a restart even
    /// if the system was under heavy load. [Yerkes & Dodson 1908]
    #[serde(default)]
    pub arousal_state: Option<ArousalState>,

    /// Causal graph edges — persisted so learned causal relationships (confidence,
    /// mechanism attribution, slow-horizon data) survive daemon restarts.
    /// Without this, Apollo restarts with no causal knowledge and wastes cycles
    /// re-learning which throttles are effective. [Pearl 2009]
    #[serde(default)]
    pub causal_graph_edges: Option<Vec<((String, String), CausalEdge)>>,

    /// Cumulative medallion telemetry plus its bounded duplicate window. This
    /// keeps dashboard learning evidence truthful across daemon restarts.
    #[serde(default)]
    pub medallion_state: Option<DataMedallionPersisted>,

    /// Cumulative live-context observations for the World Model. This is
    /// descriptive telemetry, separate from action-causal evidence.
    #[serde(default)]
    pub telemetry_medallion_state: Option<TelemetryMedallionPersisted>,

    /// Bounded DecisionLedger (recent, episodic, pending). Collect leaves
    /// `None`; the live snapshot is supplied via `LearnedStateSupplement`.
    /// Absence (old files) is an empty ledger — do not bump schema version.
    #[serde(default)]
    pub decision_ledger: Option<DecisionLedger>,
    /// Durable rollback ownership for kernel effects. `Instant` is never
    /// serialized; the EffectLedger stores only remaining TTL plus PID/start
    /// identity, so a restart cannot silently discard reversal responsibility.
    #[serde(default)]
    pub effect_ledger: Option<EffectLedgerPersisted>,

    /// Live Unified Core learning overlay tied to one authenticated cognitive
    /// generation. The immutable generation bundle remains the baseline; this
    /// checkpoint carries post-activation learning and exact-once IDs.
    #[serde(default)]
    pub cognitive_runtime: Option<crate::engine::cognitive_runtime::CognitiveRuntimeCheckpoint>,

    /// Per-process hardware counter baselines for behavioral anomaly detection.
    /// EMA + EMA-MAD per {ipc, wakeup_rate, disk_mbps} per process name.
    /// Persisted so warm baselines (≥ 5 obs) survive daemon restarts — without this,
    /// every restart discards learned behavioral norms and cold-starts anomaly detection.
    /// [Holt 1957] exponential smoothing; [Chandola 2009] EMA-MAD anomaly detection.
    #[serde(default)]
    pub process_baselines: Option<ProcessBaselineMap>,

    /// Adaptive parameters replacing hardcoded thresholds.
    /// Auto-tuned from outcome data, persisted across restarts.
    /// `None` on old file format → falls back to `LearnableParams::default()`.
    #[serde(default)]
    pub learnable_params: Option<LearnableParams>,

    /// NestedLearner L0/L1/L2 hierarchy state.
    /// Persisted so EMA quality signals survive restarts — otherwise the daemon
    /// cold-starts at 0.5 neutral and needs ~50 cycles to stabilize the L1 gate.
    /// [Google Nested Learning 2025] — multi-level context flow state.
    #[serde(default)]
    pub nested_learner: Option<NestedLearner>,

    /// Local System 2 -> System 1 memory compiled exclusively from universal
    /// Gold actuator outcomes and preserved across daemon restarts.
    #[serde(default)]
    pub local_consolidator: Option<LocalConsolidator>,

    /// Per-app learned τ for the unfreeze-decay ODE.  Without this, a daemon
    /// restart cold-starts every app's decay model and the predictive thaw
    /// gate falls back to `DEFAULT_TAU_SEC` for ~3 samples per app post-thaw.
    /// [Strogatz 2015 §2.3 — learned time constants of linear relaxation]
    #[serde(default)]
    pub unfreeze_decay_tau: Option<HashMap<String, TauEstimate>>,

    /// Neuromodulator raw signal levels — DA/ACh/NA/5-HT plus the
    /// low-pressure streak counter.  Without this, every daemon restart
    /// cold-starts at neutral (0.5) regardless of the system state before
    /// shutdown, discarding all accumulated reward-prediction history.
    ///
    /// [Schultz 1997] — reward prediction error signals require continuity;
    /// cold restarts erase the entire prediction history.
    ///
    /// `None` = first run or old file format → `ApolloNeuromodulator::new()` baseline.
    #[serde(default)]
    pub neuro_state: Option<NeuroState>,

    /// MetaCognition second-order calibration tracker — per-subsystem accuracy
    /// EMA (RL, LinUCB, NARS, CausalGraph, SignalKalman, FreezeIntel),
    /// aggregate calibration_error, humble_mode flag, and observation count.
    /// Without this, every daemon restart cold-starts calibration at 0.0
    /// (humble_mode=false), making the system blindly optimistic for ~50
    /// cycles until it re-accumulates enough observations to detect a
    /// calibration gap that was visible pre-restart.
    ///
    /// [Guo 2017 §3] ECE is a population statistic — meaningful only after
    /// many observations; throwing it away on each restart resets the
    /// observability of the cognitive system to itself.
    ///
    /// `None` = first run or old file format → `MetaCognition::new()` baseline.
    #[serde(default)]
    pub meta_cognition: Option<MetaCognition>,

    /// Transversal adaptive intelligence: epistemic ledger, sealed acceptance,
    /// curriculum, and cognitive-depth state. `None` cold-starts the layer.
    #[serde(default)]
    pub adaptive_intelligence: Option<AdaptiveIntelligence>,

    /// Wall-clock timestamp of last successful purge from any tick or CLI.
    /// SystemTime survives sleep/wake. Persisted so rate-limit survives crash.
    #[serde(default)]
    pub last_any_purge_at: Option<std::time::SystemTime>,

    /// Wall-clock timestamp of last CLI-triggered purge.
    /// Separate from last_any_purge_at so 5-min CLI rate-limit is independent.
    #[serde(default)]
    pub last_cli_purge_at: Option<std::time::SystemTime>,

    /// Directional companion graph (Sprint C 2026-05-10) — `P(proc | fg_app)`
    /// with Lift normalization. Stores raw counters only; the membership
    /// decision (lift ≥ 2.0, conf ≥ 0.5, N ≥ 180) is recomputed at query
    /// time, so changing thresholds takes effect retroactively without
    /// re-learning. Decay continues post-restore on the live graph.
    #[serde(default)]
    pub companion_graph: Option<CompanionGraph>,

    /// Group C (2026-06-06) — Policy scorer aggregation mode.
    ///
    /// `"rss"` (default) keeps the Sprint 11 Root-Sum-Square uncertainty
    /// composition with saturation clamp at 1.5. `"ds"` (also accepts
    /// `"dempster"` / `"dempster_shafer"`) activates the Group C
    /// Dempster-Shafer evidential layer documented in
    /// [`crate::engine::action_policy::AggregatorMode`]. Unknown values
    /// fall back to RSS — a typo in the config file cannot silently
    /// switch on the experimental aggregator.
    ///
    /// Shadow-mode rollout: the field is read at scorer-build time, so
    /// flipping it requires a daemon restart. This is intentional —
    /// switching aggregators mid-cycle could produce inconsistent
    /// decision rationales in the journal.
    ///
    /// `None` = old file format or never set → default RSS.
    #[serde(default)]
    pub policy_aggregator_mode: Option<String>,

    /// Bounded Task 5 exploration state. Live reservations and leases are
    /// intentionally absent and are never resumed after restart.
    #[serde(default)]
    pub exploration_scheduler: Option<ExplorationSchedulerPersisted>,

    /// Bounded paired-experiment evidence. Open pairs are persisted only so a
    /// restart can terminalize them as interrupted; they are never resumed.
    #[serde(default)]
    pub microexperiment_lab: Option<MicroexperimentLabPersisted>,
    /// Perceptual observations that should survive a restart. Bounded and
    /// TTL-filtered at snapshot time: this carries recent evidence across a
    /// restart, it is not an archive of a high-frequency stream.
    #[serde(default)]
    pub perceptual_store: Option<crate::engine::perceptual::store::PerceptualStorePersisted>,

    /// Shadow ReflexMatcher + ReflexPolicy table. Absence is a cold matcher.
    #[serde(default)]
    pub reflex_matcher: Option<crate::engine::reflex_matcher::ReflexMatcher>,
}

/// Live snapshots that are owned outside the core learning context but belong
/// in the same learned-state checkpoint. Supplying them up front lets the
/// daemon commit one atomic file instead of repeatedly reading, parsing,
/// rewriting, and fsyncing the complete state for each field.
#[derive(Debug, Clone, Default)]
pub struct LearnedStateSupplement {
    /// Trial-only writer selection. Not part of the serialized model.
    pub single_checkpoint_encoding: bool,
    pub local_consolidator: Option<LocalConsolidator>,
    pub unfreeze_decay_tau: Option<HashMap<String, TauEstimate>>,
    pub neuro_state: Option<NeuroState>,
    pub meta_cognition: Option<MetaCognition>,
    pub adaptive_intelligence: Option<AdaptiveIntelligence>,
    pub companion_graph: Option<CompanionGraph>,
    pub medallion_state: Option<DataMedallionPersisted>,
    pub telemetry_medallion_state: Option<TelemetryMedallionPersisted>,
    pub decision_ledger: Option<DecisionLedger>,
    pub effect_ledger: Option<EffectLedgerPersisted>,
    pub cognitive_runtime: Option<crate::engine::cognitive_runtime::CognitiveRuntimeCheckpoint>,
    pub exploration_scheduler: Option<ExplorationSchedulerPersisted>,
    pub microexperiment_lab: Option<MicroexperimentLabPersisted>,
    pub perceptual_store: Option<crate::engine::perceptual::store::PerceptualStorePersisted>,
    pub reflex_matcher: Option<crate::engine::reflex_matcher::ReflexMatcher>,
    /// When saga authority is configured, JSON must not remain the operational
    /// source of DecisionLedger or cognitive runtime. Those snapshots stay in
    /// APCB / durable learning recovery. This flag is not serialized.
    pub omit_saga_json_authority: bool,
}

/// Current schema version for [`LearnedState`].
///
/// Bump this constant whenever a structural change is made to `LearnedState`
/// that cannot be handled by `#[serde(default)]` alone (e.g., a field whose
/// absence must trigger a data-shape migration, not just a default value).
/// The migration logic lives in [`try_migrate`].
///
/// Version history:
/// - 0: implicit (files written before versioning was added — no `version` key)
/// - 1: first versioned baseline; no structural changes from v0
/// - 2: KalmanMV8 slot 3 semantics changed (pressure proxy → lyapunov_norm);
///   kf_mv is reset to None so the filter reconverges cleanly [Wolf 1985 FTLE]
pub const CURRENT_SCHEMA_VERSION: u32 = 2;
/// Hard cap for the unified checkpoint before JSON deserialization. Component
/// visitors impose tighter collection bounds; this outer cap prevents a corrupt
/// or hostile checkpoint from forcing an unbounded String allocation first.
const MAX_LEARNED_STATE_BYTES: usize = 64 * 1024 * 1024;

fn read_learned_state_bounded(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LEARNED_STATE_BYTES as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity((metadata.len() as usize).min(MAX_LEARNED_STATE_BYTES));
    file.take(MAX_LEARNED_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_LEARNED_STATE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn default_version() -> u32 {
    // Files that pre-date schema versioning have no `version` key.
    // Deserializing them yields 0, so `try_migrate` can handle the upgrade path.
    0
}

/// Migrate a [`LearnedState`] from `schema_version` up to [`CURRENT_SCHEMA_VERSION`].
///
/// This is a pure function: it never performs I/O and never panics.
/// Each `match` arm must leave `state.version` set to the version it produces.
///
/// # Adding a new migration
/// 1. Bump `CURRENT_SCHEMA_VERSION`.
/// 2. Add a `match` arm for the old version that transforms `state` and sets
///    `state.version` to the new version, then `continue`s the loop.
///
/// [Gray & Reuter 1992 §11] — write-ahead versioning prevents crash-recovery
/// from reading structurally-stale data.
pub fn try_migrate(schema_version: u32, mut state: LearnedState) -> LearnedState {
    let mut v = schema_version;
    loop {
        match v {
            // v0 → v1: first versioned baseline; no structural changes needed —
            // all fields already carry `#[serde(default)]`. Just stamp the version.
            0 => {
                state.version = 1;
                v = 1;
            }
            // v1 → v2: KalmanMV8 slot 3 changed from pressure proxy to lyapunov_norm.
            // Stale x[3] carries wrong-domain state; reset so the filter reconverges
            // in ~10 cycles rather than starting with a corrupted initial estimate.
            // [Wolf et al. 1985 Physica D §3] — FTLE slot is orthogonal to pressure.
            1 => {
                if let Some(si) = state.signal_intelligence.as_mut() {
                    si.kf_mv = None;
                }
                state.version = 2;
                v = 2;
            }
            // Up to date — nothing left to migrate.
            _ if v == CURRENT_SCHEMA_VERSION => return state,
            // Unknown future version loaded by an older binary. Keep as-is so
            // we do not destroy data the older binary cannot understand.
            _ if v > CURRENT_SCHEMA_VERSION => return state,
            _ => return state,
        }
    }
}

// ── Self-improvement constants ──────────────────────────────────────────────

/// Co-occurrence decay factor per persist (×0.90 = 10% decay per save).
const CO_OCC_DECAY: f64 = 0.90;
/// Co-occurrence entries below this count after decay are pruned.
const CO_OCC_PRUNE_THRESHOLD: u32 = 2;
/// Bayesian weights with fewer than this many throttles AND effectiveness
/// indistinguishable from prior (0.5) are pruned on persist.
const WEIGHT_MIN_THROTTLES: u32 = 3;
/// Experience records cap after compression.
const EXPERIENCE_CAP: usize = 300;
/// Aggregate history remains useful as a prior, but must not permanently
/// dominate the feedback loop after a machine or workload change.
const OUTCOME_TOTAL_EVIDENCE_CAP: u32 = 256;

fn bound_outcome_totals(ot: &mut OutcomeTrackerPersisted) {
    if ot.total_resolved <= OUTCOME_TOTAL_EVIDENCE_CAP {
        return;
    }
    let old_total = u64::from(ot.total_resolved);
    ot.total_effective = ((u64::from(ot.total_effective) * u64::from(OUTCOME_TOTAL_EVIDENCE_CAP)
        + old_total / 2)
        / old_total)
        .min(u64::from(u32::MAX)) as u32;
    ot.total_resolved = OUTCOME_TOTAL_EVIDENCE_CAP;
}

type ApplyRestored = (
    Option<OverflowHistory>,
    Option<FrozenStatePersisted>,
    Option<ArousalState>,
    Option<ProcessBaselineMap>,
    LearnableParams,
    Option<NestedLearner>,
);

impl LearnedState {
    fn preserve_uncollected_fields(&mut self, previous: Self) {
        if self.process_baselines.is_none() {
            self.process_baselines = previous.process_baselines;
        }
        if self.local_consolidator.is_none() {
            self.local_consolidator = previous.local_consolidator;
        }
        if self.unfreeze_decay_tau.is_none() {
            self.unfreeze_decay_tau = previous.unfreeze_decay_tau;
        }
        if self.neuro_state.is_none() {
            self.neuro_state = previous.neuro_state;
        }
        if self.meta_cognition.is_none() {
            self.meta_cognition = previous.meta_cognition;
        }
        if self.adaptive_intelligence.is_none() {
            self.adaptive_intelligence = previous.adaptive_intelligence;
        }
        if self.companion_graph.is_none() {
            self.companion_graph = previous.companion_graph;
        }
        if self.medallion_state.is_none() {
            self.medallion_state = previous.medallion_state;
        }
        if self.telemetry_medallion_state.is_none() {
            self.telemetry_medallion_state = previous.telemetry_medallion_state;
        }
        if self.decision_ledger.is_none() {
            self.decision_ledger = previous.decision_ledger;
        }
        if self.effect_ledger.is_none() {
            self.effect_ledger = previous.effect_ledger;
        }
        if self.cognitive_runtime.is_none() {
            self.cognitive_runtime = previous.cognitive_runtime;
        }
        if self.policy_aggregator_mode.is_none() {
            self.policy_aggregator_mode = previous.policy_aggregator_mode;
        }
        if self.exploration_scheduler.is_none() {
            self.exploration_scheduler = previous.exploration_scheduler;
        }
        if self.microexperiment_lab.is_none() {
            self.microexperiment_lab = previous.microexperiment_lab;
        }
        if self.perceptual_store.is_none() {
            self.perceptual_store = previous.perceptual_store;
        }
        if self.reflex_matcher.is_none() {
            self.reflex_matcher = previous.reflex_matcher;
        }
    }

    /// Collect snapshots from all live components into a single struct.
    #[allow(clippy::too_many_arguments)]
    pub fn collect(
        signal_intel: &SignalIntelligence,
        outcome_tracker: &OutcomeTracker,
        specialist_accuracy: &SpecialistAccuracyTracker,
        skill_registry: &SkillRegistry,
        effectiveness_tracker: &EffectivenessTracker,
        overflow_history: Option<OverflowHistory>,
        frozen_state: Option<FrozenStatePersisted>,
        arousal_state: Option<ArousalState>,
        causal_graph: Option<&CausalGraph>,
        process_baselines: Option<ProcessBaselineMap>,
        learnable_params: Option<LearnableParams>,
        nested_learner: Option<NestedLearner>,
        maintenance_state: &MaintenanceState,
    ) -> Self {
        Self {
            version: CURRENT_SCHEMA_VERSION,
            // Supplied by the caller after collect, like the other components
            // the engine does not own.
            perceptual_store: None,
            signal_intelligence: Some(signal_intel.to_persisted()),
            outcome_tracker: Some(outcome_tracker.to_persisted()),
            specialist_accuracy: Some(specialist_accuracy.clone()),
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: Some(skill_registry.snapshot()),
            effectiveness_tracker: Some(effectiveness_tracker.snapshot()),
            overflow_guard_history: overflow_history,
            frozen_pids: frozen_state,
            arousal_state,
            causal_graph_edges: causal_graph.map(|cg| cg.to_persisted()),
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines,
            learnable_params,
            nested_learner,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: maintenance_state.last_any_purge_at,
            last_cli_purge_at: maintenance_state.last_cli_purge_at,
            // Filled by patch_companion_graph after persist_improved (same
            // pattern as unfreeze_decay / neuro_state); collect leaves None.
            companion_graph: None,
            // Group C (2026-06-06) — aggregator mode is operator-set, not
            // collected from a live subsystem. `collect()` preserves
            // whatever was loaded from disk by reading the field-default
            // None → callers wanting to change the mode write the JSON
            // field directly (or use a future CLI tool).
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        }
    }

    /// Apply persisted state back to live components.
    /// Runs `validate()` first to sanitize corrupt or out-of-range data.
    /// Each component handles missing data gracefully (keeps defaults).
    ///
    /// The historical frozen-PID slot is retained for decoding compatibility.
    /// It does not grant ownership; crash recovery uses the dedicated snapshot.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        mut self,
        signal_intel: &mut SignalIntelligence,
        outcome_tracker: &mut OutcomeTracker,
        specialist_accuracy: &mut SpecialistAccuracyTracker,
        skill_registry: &mut SkillRegistry,
        effectiveness_tracker: &mut EffectivenessTracker,
        causal_graph: Option<&mut CausalGraph>,
        maintenance_state: &mut MaintenanceState,
    ) -> ApplyRestored {
        self.validate();
        // Restore purge timestamps so rate-limit survives crash.
        // swap_delta_window NOT restored — warms up in ~90s post-restart.
        // last_wake_at NOT restored — Instant is process-relative (meaningless across restarts).
        maintenance_state.last_any_purge_at = self.last_any_purge_at;
        maintenance_state.last_cli_purge_at = self.last_cli_purge_at;
        if let Some(si) = self.signal_intelligence {
            signal_intel.restore(si);
        }
        if let Some(ot) = self.outcome_tracker {
            outcome_tracker.restore(ot);
        }
        if let Some(sa) = self.specialist_accuracy {
            *specialist_accuracy = sa;
        }
        // Restore skills only if the field is present — backwards compat:
        // old learned_state.json files (field absent) fall through to the
        // legacy optimization_skills.json load that the caller performs after.
        if let Some(skills) = self.skill_registry {
            skill_registry.restore_from_map(skills);
        }
        if let Some(eff) = self.effectiveness_tracker {
            effectiveness_tracker.restore_from_map(eff);
        }
        if let Some(edges) = self.causal_graph_edges {
            if let Some(cg) = causal_graph {
                cg.restore(edges);
            }
        }
        // Restore learnable params — validated + default-fallback.
        let mut lp = self.learnable_params.unwrap_or_default();
        lp.validate();
        (
            self.overflow_guard_history,
            self.frozen_pids,
            self.arousal_state,
            self.process_baselines,
            lp,
            self.nested_learner,
        )
    }

    // ── Self-improvement: called before persist ─────────────────────────

    /// Prune stale data, decay old signals, compress bloated sections.
    /// Called automatically by `persist_improved()`.
    pub fn self_improve(&mut self) {
        // NOTE: persist_generations is incremented by persist_improved() before
        // calling self_improve(), so we must NOT increment here too.
        // Double-incrementing causes all half-life / decay calculations to run
        // at 2× the intended speed (beliefs forgotten prematurely).
        // [Hamilton 2007] — version counters must increment exactly once per operation.

        if let Some(ot) = &mut self.outcome_tracker {
            // 1. Decay co-occurrence counts — old pairs fade out.
            for entry in &mut ot.co_occurrence {
                entry.2 = ((entry.2 as f64) * CO_OCC_DECAY).round() as u32;
            }
            ot.co_occurrence.retain(|e| e.2 >= CO_OCC_PRUNE_THRESHOLD);

            // 2. Prune Bayesian weights that carry no signal.
            //    Processes with <3 throttles and effectiveness ~0.5 (prior)
            //    are noise — discard them to keep the file lean.
            ot.weights
                .retain(|_, w| w.throttle_count >= WEIGHT_MIN_THROTTLES || w.effective_count > 0);
            sanitize_pattern_weights(&mut ot.weights);
            bound_outcome_totals(ot);

            // 3. Compress experience memory: keep last EXPERIENCE_CAP records.
            //    Older records are less relevant as workload patterns shift.
            if ot.experience_records.len() > EXPERIENCE_CAP {
                let drain = ot.experience_records.len() - EXPERIENCE_CAP;
                ot.experience_records.drain(..drain);
            }

            // 4. Prune HRPO groups with <2 throttles — not enough signal.
            ot.hop_groups.retain(|_, g| g.throttle_count >= 2);

            // 5. NARS belief confidence decay: old evidence becomes less certain.
            //    Processes not observed recently lose confidence → new observations
            //    have more influence, preventing stale beliefs from dominating.
            //    Factor from LearnableParams (default 0.95 → half-life ≈ 14 persist cycles).
            //    Meta-learning adjusts it: stuck→faster forgetting, converged→slower.
            //
            //    Phase 3.2 (Sprint 6, 2026-05-16) — Arousal-Modulated Decay.
            //    Under high system stress (ArousalState in Stressed/Crisis zone)
            //    the daemon flushes stale beliefs faster so post-crisis
            //    re-learning dominates. [McGaugh 2004] amygdala-driven memory
            //    consolidation/forgetting; [Yerkes & Dodson 1908] inverted-U
            //    arousal vs. learning efficiency.
            if let Some(dd) = &mut ot.drift_detector {
                let base_decay = self
                    .learnable_params
                    .as_ref()
                    .map(|lp| lp.nars_decay_factor)
                    .unwrap_or(0.95);
                let arousal_level = self
                    .arousal_state
                    .as_ref()
                    .map(|a| a.level as f64)
                    .unwrap_or(0.0);
                let effective =
                    DriftDetector::arousal_modulated_decay_factor(arousal_level, base_decay as f64);
                // Telemetry: bump the counter only when modulation actually
                // accelerated decay (i.e. Stressed/Crisis zone). Tiny epsilon
                // guards against floating-point equality drift.
                if effective + 1e-9 < base_decay as f64 {
                    crate::engine::lse_counters::LSE_COUNTERS.add_arousal_decay_accelerations(1);
                }
                dd.decay_confidence(effective as f32);
            }
        }

        // 6. Process baseline prune: remove entries with 0 observations (defensive).
        if let Some(pb) = &mut self.process_baselines {
            pb.prune_stale();
        }

        // 7. Causal graph decay: stale edges lose confidence over time.
        //    [Bayesian forgetting] factor=0.97 → half-life ≈ 23 persist cycles.
        //    Prune edges with near-zero impact AND low evidence.
        if let Some(edges) = &mut self.causal_graph_edges {
            for (_, edge) in edges.iter_mut() {
                // Decay both fast and slow confidence toward uninformed prior (0.5).
                edge.confidence = 0.5 + (edge.confidence - 0.5) * 0.97;
                edge.slow_confidence = 0.5 + (edge.slow_confidence - 0.5) * 0.97;
                edge.sanitize_curated();
                // Decay mechanism attribution EMAs.
                edge.mechanism.rss_delta_mb *= 0.95;
                edge.mechanism.cpu_delta_pct *= 0.95;
                edge.mechanism.swap_delta_mb *= 0.95;
            }
            // Prune edges that have lost signal:
            //   a) near-prior confidence + low evidence (cold edge, never converged), OR
            //   b) mechanism EMAs all decayed to near-zero (high-evidence edge that
            //      hasn't been updated in many persists — staleness gate).
            // Without (b) a stale edge with e.g. evidence_count=200 from a workload
            // that no longer runs survives forever and corrupts ranking.
            edges.retain(|(_, e)| {
                let near_prior =
                    (e.confidence - 0.5).abs() < 0.05 && (e.slow_confidence - 0.5).abs() < 0.05;
                let mech_dead = e.mechanism.rss_delta_mb.abs() < 0.5
                    && e.mechanism.cpu_delta_pct.abs() < 0.5
                    && e.mechanism.swap_delta_mb.abs() < 0.5;
                let cold_unconverged = near_prior && e.evidence_count < 10;
                let stale_high_evidence = near_prior && mech_dead;
                e.has_curated_evidence() || !(cold_unconverged || stale_high_evidence)
            });
        }

        // Phase 4.3 AUTO-REVERT (Sprint 11, 2026-05-16) — closes the
        // policy-quality feedback loop. When restore-quality dropped
        // below the safety floor AND a shift sits in the recency window
        // AND cooldown has elapsed, ACTUALLY restore each shifted
        // parameter to its pre-shift value. v1 (Sprint 10) only LOGGED
        // the plan; v2 (this commit) applies it.
        //
        // Cooldown semantics (already in PolicyRollbackGuard):
        //   - 5-minute recency window: only shifts within window are
        //     considered for rollback
        //   - 10-minute cooldown after fire: blocks repeat rollbacks
        //     to prevent thrashing if quality stays low for unrelated
        //     reasons (workload spike, OS event)
        //   - safety_floor (default 0.35): hysteresis vs the
        //     RestoreQualityMonitor's own 0.35 stale threshold.
        //
        // Per-shift restore: take the freshest entry per PolicyShiftKind
        // (plan.entries is most-recent-first per evaluate impl) and
        // assign back to the matching LearnableParams field. Validate()
        // runs at the end and re-clamps, so an out-of-range pre_value
        // is bounded back into the safe envelope.
        //
        // [Sutton & Barto 2018 §11.7] — model-free policy correction:
        // when measured outcome contradicts predicted, undo the most
        // recent learning step rather than waiting for the EMA to
        // re-converge over many cycles.
        if let Some(lp) = self.learnable_params.as_mut() {
            if let Some(guard) = lp.policy_rollback_guard.as_mut() {
                let quality = self.last_restore_quality.unwrap_or(1.0);
                if let Some(plan) = guard.evaluate(quality, std::time::SystemTime::now()) {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_policy_rollback_execution();
                    let mut restored: Vec<&'static str> = Vec::with_capacity(plan.entries.len());
                    // Walk entries once; first-seen per kind wins (entries
                    // are already most-recent-first from guard.evaluate).
                    let mut zone_alpha_done = false;
                    let mut rl_upper_done = false;
                    let mut overflow_done = false;
                    for entry in &plan.entries {
                        match entry.kind {
                            PolicyShiftKind::ZoneAlpha if !zone_alpha_done => {
                                lp.zone_alpha = entry.pre_value;
                                zone_alpha_done = true;
                                restored.push("zone_alpha");
                            }
                            PolicyShiftKind::RlBandUpper if !rl_upper_done => {
                                // Top band (index 2) — the only RL band
                                // currently shift-tracked; assignment is
                                // intentionally narrow until Sprint 12+
                                // wires the lower bands too.
                                lp.rl_pressure_bands[2] = entry.pre_value;
                                rl_upper_done = true;
                                restored.push("rl_band_upper");
                            }
                            PolicyShiftKind::OverflowThresholdBgPressure if !overflow_done => {
                                // No direct field on LearnableParams for
                                // overflow bg_pressure (lives in
                                // OverflowGuard, owned by the daemon).
                                // Restore is a no-op here; the OverflowGuard
                                // accessor would have to receive the
                                // pre_value via channel. Logged but not
                                // applied — operator can still trace the
                                // intent in tracing logs.
                                overflow_done = true;
                                restored.push("overflow_bg_pressure(deferred)");
                            }
                            _ => {} // duplicate kind or unhandled — skip
                        }
                    }
                    tracing::warn!(
                        target: "apollo.policy_rollback",
                        quality = quality,
                        entries = plan.entries.len(),
                        restored = ?restored,
                        "AUTO-REVERT fired: restored learnable params to pre-shift values"
                    );
                    guard.mark_executed(std::time::SystemTime::now());
                }
            }
        }
    }

    // ── Validation: called before apply ─────────────────────────────────

    /// Sanitize restored state: detect out-of-range values and reset them
    /// to cold-start defaults rather than letting corrupt data propagate.
    pub fn validate(&mut self) {
        if let Some(si) = &mut self.signal_intelligence {
            // Zone entries must be in their clamp ranges.
            si.learned_mid_entry = si.learned_mid_entry.clamp(0.20, 0.40);
            si.learned_high_entry = si.learned_high_entry.clamp(0.35, 0.60);
            // Mid must be < high.
            if si.learned_mid_entry >= si.learned_high_entry {
                si.learned_mid_entry = 0.30;
                si.learned_high_entry = 0.50;
            }
            // Utility EMAs must be in [0, 1].
            si.utility_entropy = si.utility_entropy.clamp(0.0, 1.0);
            si.utility_hazard = si.utility_hazard.clamp(0.0, 1.0);
            si.utility_lotka = si.utility_lotka.clamp(0.0, 1.0);
            si.utility_mpc = si.utility_mpc.clamp(0.0, 1.0);
            // Kalman pressure position should be in [0, 1].
            if let Some(kf) = &si.kf_pressure {
                if kf.position() < -0.1 || kf.position() > 1.5 {
                    si.kf_pressure = None; // let it re-initialize from live data
                }
            }
        }

        if let Some(ot) = &mut self.outcome_tracker {
            sanitize_pattern_weights(&mut ot.weights);
            bound_outcome_totals(ot);
            // natural_drift_ema should be small (typical: -0.05 to +0.05).
            ot.natural_drift_ema = ot.natural_drift_ema.clamp(-0.2, 0.2);
            // baseline_drop_ema is a probability-like value in [0, 1].
            ot.baseline_drop_ema = ot.baseline_drop_ema.clamp(0.0, 1.0);
            if let Some(drift_detector) = &mut ot.drift_detector {
                drift_detector.validate_imported_state();
            }
        }

        if let Some(arousal_state) = &mut self.arousal_state {
            arousal_state.validate_imported_state();
        }

        if let Some(sa) = &mut self.specialist_accuracy {
            // All accuracy weights must be in [0, 1].
            for w in sa.weights_mut() {
                *w = w.clamp(0.0, 1.0);
            }
        }

        // Causal graph: clamp confidence values to [0, 1].
        if let Some(edges) = &mut self.causal_graph_edges {
            for (_, edge) in edges.iter_mut() {
                edge.confidence = edge.confidence.clamp(0.0, 1.0);
                edge.slow_confidence = edge.slow_confidence.clamp(0.0, 1.0);
                edge.avg_delta = edge.avg_delta.clamp(0.0, 1.0);
                edge.slow_avg_delta = edge.slow_avg_delta.clamp(0.0, 1.0);
                edge.sanitize_curated();
            }
        }

        // LearnableParams: clamp all adaptive thresholds to safe ranges.
        if let Some(lp) = &mut self.learnable_params {
            lp.validate();
        }

        if self
            .cognitive_runtime
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.learning.validate().is_err())
        {
            self.cognitive_runtime = None;
        }
    }

    // ── Persist with self-improvement ───────────────────────────────────

    /// Collect + self-improve + persist in one call.
    /// This is the recommended way to persist — replaces raw `collect().persist()`.
    #[allow(clippy::too_many_arguments)]
    pub fn persist_improved(
        signal_intel: &SignalIntelligence,
        outcome_tracker: &OutcomeTracker,
        specialist_accuracy: &SpecialistAccuracyTracker,
        skill_registry: &SkillRegistry,
        effectiveness_tracker: &EffectivenessTracker,
        overflow_history: Option<OverflowHistory>,
        frozen_state: Option<FrozenStatePersisted>,
        path: &Path,
        prev_generations: u32,
        last_quality: Option<f64>,
        pending_trial_skill: Option<(String, f64)>,
        arousal_state: Option<ArousalState>,
        causal_graph: Option<&CausalGraph>,
        process_baselines: Option<ProcessBaselineMap>,
        learnable_params: Option<LearnableParams>,
        nested_learner: Option<NestedLearner>,
        maintenance_state: &MaintenanceState,
        supplement: LearnedStateSupplement,
    ) -> bool {
        let mut state = Self::collect(
            signal_intel,
            outcome_tracker,
            specialist_accuracy,
            skill_registry,
            effectiveness_tracker,
            overflow_history,
            frozen_state,
            arousal_state,
            causal_graph,
            process_baselines,
            learnable_params,
            nested_learner,
            maintenance_state,
        );
        state.persist_generations = prev_generations.saturating_add(1);
        state.last_restore_quality = last_quality;
        state.pending_trial_skill = pending_trial_skill;
        state.local_consolidator = supplement.local_consolidator;
        state.unfreeze_decay_tau = supplement.unfreeze_decay_tau;
        state.neuro_state = supplement.neuro_state;
        state.meta_cognition = supplement.meta_cognition;
        state.adaptive_intelligence = supplement.adaptive_intelligence;
        state.companion_graph = supplement.companion_graph;
        state.medallion_state = supplement.medallion_state;
        state.telemetry_medallion_state = supplement.telemetry_medallion_state;
        state.decision_ledger = supplement.decision_ledger;
        state.effect_ledger = supplement.effect_ledger;
        state.cognitive_runtime = supplement.cognitive_runtime;
        state.exploration_scheduler = supplement.exploration_scheduler;
        state.microexperiment_lab = supplement.microexperiment_lab;
        state.perceptual_store = supplement.perceptual_store;
        state.reflex_matcher = supplement.reflex_matcher;
        // Components not owned by this checkpoint keep their last committed
        // snapshot. Load and parse once, then merge all such fields in memory.
        if let Some(previous) = Self::load(path) {
            state.preserve_uncollected_fields(previous);
        }
        if supplement.omit_saga_json_authority {
            // Historic JSON ledger/runtime must not be rewritten as saga
            // authority, including values preserved from the previous file.
            state.decision_ledger = None;
            state.cognitive_runtime = None;
        }
        state.self_improve();
        state.persist_checkpoint(path, supplement.single_checkpoint_encoding)
    }

    /// Persist to disk (best-effort, never panics).
    ///
    /// Uses atomic write (tmp → rename) so a crash mid-write leaves the
    /// PREVIOUS state intact rather than a truncated/empty file. Without
    /// this, a kernel panic, OOM kill or power loss during the write
    /// would corrupt learned_state.json and destroy ALL learned state
    /// (RL thresholds, NARS beliefs, causal graph, experience memory,
    /// learnable params, arousal state).
    ///
    /// [Gray & Reuter 1992] §10 — WAL/atomic-replace: the previous
    /// committed state must survive any single-point failure.
    pub fn persist(&self, path: &Path) {
        self.persist_checkpoint(path, false);
    }

    fn persist_checkpoint(&self, path: &Path, single_encoding: bool) -> bool {
        if read_learned_state_bounded(path)
            .and_then(|data| serde_json::from_str::<serde_json::Value>(&data).ok())
            .and_then(|value| value.get("version").and_then(serde_json::Value::as_u64))
            .is_some_and(|version| version > CURRENT_SCHEMA_VERSION as u64)
        {
            tracing::error!(
                path = %path.display(),
                supported = CURRENT_SCHEMA_VERSION,
                "refusing to overwrite newer learned-state schema"
            );
            return false;
        }
        // The transactional writer serializes checkpoints, retains one previous
        // generation, fsyncs the replacement, atomically renames it, and fsyncs
        // the parent directory. It never falls back to truncate-in-place.
        // [Gray & Reuter 1992 §10 — durability requires fsync, not just
        // atomic rename].
        use crate::engine::policy_store::{
            write_learned_state_single_encoding, write_learned_state_transactional,
        };
        let write = if single_encoding {
            write_learned_state_single_encoding
        } else {
            write_learned_state_transactional
        };
        if let Err(error) = write(path, self, Some(0o600)) {
            tracing::error!(path = %path.display(), %error, "learned-state checkpoint failed");
            return false;
        }
        true
    }

    /// Patch only the `process_baselines` field of an existing persisted file.
    /// Reads the file, updates the field, writes back. No-op if file is missing.
    /// Used by periodic persist which doesn't have access to the baseline map.
    pub fn patch_process_baselines(path: &Path, baselines: ProcessBaselineMap) {
        let Some(mut state) = Self::load(path) else {
            return;
        };
        state.process_baselines = Some(baselines);
        state.persist(path);
    }

    /// Patch only the `unfreeze_decay_tau` field of an existing persisted file.
    /// Same pattern as the other bounded learned-state snapshots: persist_improved() does
    /// not thread the UnfreezeDecayModel through its signature; callers invoke
    /// this after persist_improved() to snapshot learned τ per app.
    /// No-op if file is missing (cold start is safe).
    pub fn patch_unfreeze_decay(path: &Path, tau_map: HashMap<String, TauEstimate>) {
        let Some(mut state) = Self::load(path) else {
            return;
        };
        state.unfreeze_decay_tau = Some(tau_map);
        state.persist(path);
    }

    /// Patch only the `neuro_state` field of an existing persisted file.
    ///
    /// Same pattern as `patch_unfreeze_decay` — `persist_improved()` does not
    /// thread `ApolloNeuromodulator` through its signature.  Callers invoke this
    /// after `persist_improved()` to snapshot the four neurotransmitter levels so
    /// DA/ACh/NA/5-HT state survives daemon restarts without cold-starting at 0.5.
    ///
    /// No-op if the file is missing (cold start is safe — neuromodulator
    /// initialises at baseline on the first ever run).
    ///
    /// [Schultz 1997] — reward prediction error signals require continuity.
    pub fn patch_neuro_state(path: &Path, ns: NeuroState) {
        let Some(mut state) = Self::load(path) else {
            return;
        };
        state.neuro_state = Some(ns);
        state.persist(path);
    }

    /// Load only the `neuro_state` field from disk (cold-start safe).
    /// Returns `None` if the file is missing, unreadable, malformed, or the
    /// field is absent (old file format pre-dating NeuroState persistence).
    pub fn load_neuro_state(path: &Path) -> Option<NeuroState> {
        Self::load(path)?.neuro_state
    }

    /// Patch only the `companion_graph` field. Same pattern as
    /// `patch_unfreeze_decay` / `patch_neuro_state`. No-op when the file is
    /// missing — cold start is safe; the live graph rebuilds in ~15 min of
    /// foreground use even without persistence.
    pub fn patch_companion_graph(path: &Path, graph: &CompanionGraph) {
        let Some(mut state) = Self::load(path) else {
            return;
        };
        state.companion_graph = Some(graph.clone());
        state.persist(path);
    }

    /// Load only the `companion_graph` field, applying defensive checks.
    ///
    /// Robustness layers (in order):
    /// 1. File missing / unreadable / malformed JSON → return None (cold start).
    /// 2. Field absent (older binary's persisted file) → return None.
    /// 3. Counters absurdly large (≥ ABSURD_COUNTER_CAP, suggesting
    ///    corruption or an old run-away test fixture) → return None so the
    ///    daemon starts fresh rather than carrying poisoned weights.
    /// 4. Otherwise return the graph; the caller should run
    ///    `self_improve(current_cycle)` once after restore to apply decay
    ///    (any data sitting on disk is by definition >= 1 cycle stale).
    ///
    /// Note: the lift gate at query time is the primary defense against
    /// false-positive companions. These load-time checks only guard against
    /// outright corruption; ordinary stale data is handled by ongoing decay.
    pub fn load_companion_graph(path: &Path) -> Option<CompanionGraph> {
        const ABSURD_COUNTER_CAP: u64 = 100_000_000; // ~16 years @ 5s/cycle
        let graph = Self::load(path)?.companion_graph?;
        let json = serde_json::to_string(&graph).ok()?;
        if json.contains("\"NaN\"") || json.contains("\"Infinity\"") {
            return None;
        }
        if graph.total_cycles() > ABSURD_COUNTER_CAP {
            return None;
        }
        Some(graph)
    }

    /// Patch only the `meta_cognition` field of an existing persisted file.
    /// Reads the file, updates the field, writes back. No-op if the file is
    /// missing — cold start is safe; MetaCognition initialises at baseline
    /// (calibration_error=0.0, humble_mode=false, no subsystem observations).
    ///
    /// [Guo 2017 §3] — calibration is a population statistic; persisting it
    /// across restarts preserves second-order observability of the system.
    pub fn patch_meta_cognition(path: &Path, mc: MetaCognition) {
        let Some(mut state) = Self::load(path) else {
            return;
        };
        state.meta_cognition = Some(mc);
        state.persist(path);
    }

    /// Load only the local consolidation memory from disk (cold-start safe).
    pub fn load_local_consolidator(path: &Path) -> Option<LocalConsolidator> {
        Self::load(path)?.local_consolidator
    }

    /// Load from disk. Returns None on any error (cold start is safe).
    ///
    /// Automatically runs [`try_migrate`] so callers always receive a struct
    /// at [`CURRENT_SCHEMA_VERSION`], regardless of how old the on-disk file is.
    pub fn load(path: &Path) -> Option<Self> {
        fn parse_supported(data: &str) -> Result<LearnedState, bool> {
            #[derive(Deserialize)]
            struct VersionProbe {
                #[serde(default)]
                version: u32,
            }

            let version = serde_json::from_str::<VersionProbe>(data)
                .map_err(|_| false)?
                .version;
            if version > CURRENT_SCHEMA_VERSION {
                return Err(true);
            }
            // Parse directly so bounded field visitors reject hostile scheduler
            // collections before an unrestricted Value tree is materialized.
            let state: LearnedState = serde_json::from_str(data).map_err(|_| false)?;
            Ok(try_migrate(state.version, state))
        }

        if let Some(data) = read_learned_state_bounded(path) {
            match parse_supported(&data) {
                Ok(state) => return Some(state),
                // Never hide an incompatible future checkpoint behind an old
                // fallback: the older binary must fail closed.
                Err(true) => {
                    tracing::error!(path = %path.display(), "learned-state schema is newer than this binary");
                    return None;
                }
                Err(false) => {}
            }
        }

        let file_name = path.file_name()?.to_str()?;
        let previous = path.parent()?.join(format!("{file_name}.previous"));
        let data = read_learned_state_bounded(&previous)?;
        match parse_supported(&data) {
            Ok(state) => {
                tracing::warn!(path = %path.display(), backup = %previous.display(), "restored learned state from previous checkpoint");
                Some(state)
            }
            Err(_) => None,
        }
    }
}

// ── Restore Quality Monitor ─────────────────────────────────────────────────

/// Tracks whether restored state is helping or hurting.
///
/// Two-phase measurement:
///   1. Warmup (20 cycles, ~40s): observations are discarded because post-restart
///      data is contaminated by stale pending outcomes and startup scan noise.
///   2. Observation (50 cycles, ~100s): clean measurement of effectiveness.
///
/// The verdict compares the measured quality against the long-term steady-state
/// effective rate (supplied by the caller via `overall_effectiveness()`), not
/// against a hardcoded threshold. Stale = quality dropped to <50% of baseline.
pub struct RestoreQualityMonitor {
    /// Number of cycles observed since restore.
    cycles: u32,
    /// Number of effective throttles in the observation window.
    effective: u32,
    /// Total throttles resolved in the observation window.
    resolved: u32,
    /// Whether this monitor has already fired its verdict.
    fired: bool,
}

/// Warmup cycles to skip after restore (~60s at 2s/cycle).
///
/// Observation at cycle N judges a throttle started at cycle N - (outcome_wait
/// /cycle_interval) ≈ N - 15. So a 30-cycle warmup ensures we observe only
/// throttles that were started after cycle 15 — past the initial daemon scan
/// and log ingester burst. Combined with the 50-cycle observation window, the
/// full (warmup + observation) window is 80 cycles ≈ 160 seconds post-restart.
const WARMUP_CYCLES: u32 = 30;
/// Observation window: 50 cycles of *clean* data after warmup (~100s).
const QUALITY_WINDOW: u32 = 50;
/// Minimum resolved outcomes required for a statistically meaningful verdict.
/// Below this, we assume OK (can't judge with too few samples).
const MIN_RESOLVED: u32 = 30;
/// Stale detection: quality must drop below this fraction of the long-term
/// steady-state effectiveness rate. A 50% drop from baseline is clearly broken;
/// smaller fluctuations are normal variance.
///
/// Why relative, not absolute: the previous code used an absolute threshold
/// of 0.35, but real steady-state effective rate is ~0.20 (19.67% in production).
/// An absolute threshold of 0.35 would flag *any* healthy system as stale.
const STALE_RATIO: f64 = 0.5;

impl Default for RestoreQualityMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl RestoreQualityMonitor {
    /// Create a new monitor. Call right after `LearnedState::apply()`.
    pub fn new() -> Self {
        Self {
            cycles: 0,
            effective: 0,
            resolved: 0,
            fired: false,
        }
    }

    /// Feed an outcome observation. Call each cycle with the batch results.
    /// During the warmup period the call is counted toward cycle progress but
    /// the effective/resolved accumulators are NOT touched — post-restart noise
    /// must not pollute the quality measurement.
    pub fn observe(&mut self, batch_effective: u32, batch_resolved: u32) {
        if self.fired {
            return;
        }
        self.cycles += 1;
        if self.cycles <= WARMUP_CYCLES {
            return;
        }
        self.effective += batch_effective;
        self.resolved += batch_resolved;
    }

    /// Check if the observation window is complete and return a verdict.
    ///
    /// The verdict compares the measured quality against the caller's long-term
    /// steady-state effective rate, NOT against a hardcoded constant. Stale is
    /// defined as a drop to less than `STALE_RATIO` of steady-state.
    ///
    /// Returns `Some(verdict)` once the full (warmup + observation) window has
    /// elapsed; `None` while still observing or after the monitor has fired.
    pub fn verdict(&mut self, long_term_rate: f64) -> Option<RestoreVerdict> {
        if self.fired || self.cycles < WARMUP_CYCLES + QUALITY_WINDOW {
            return None;
        }
        self.fired = true;
        if self.resolved < MIN_RESOLVED {
            // Not enough clean samples to judge — assume OK.
            return Some(RestoreVerdict {
                quality: 0.5,
                stale: false,
            });
        }
        let quality = (self.effective as f64 + 1.0) / (self.resolved as f64 + 2.0);
        // Stale threshold: half of steady-state. Floored at 0.02 so a cold-start
        // system (long_term_rate ≈ 0) still has a sane comparison point.
        let stale_threshold = (long_term_rate * STALE_RATIO).max(0.02);
        Some(RestoreVerdict {
            quality,
            stale: quality < stale_threshold,
        })
    }

    /// True if the monitor has already produced a verdict.
    pub fn is_done(&self) -> bool {
        self.fired
    }
}

/// Result of the restore quality assessment.
#[derive(Debug, Clone)]
pub struct RestoreVerdict {
    /// Effectiveness ratio [0, 1] in the first 50 cycles post-restore.
    pub quality: f64,
    /// True if restored state appears stale (quality < threshold).
    /// Daemon should partially reset learned state.
    pub stale: bool,
}

// ── Phase 4.3 — Policy Rollback Guard (Sprint 7) ─────────────────────────────
//
// Real-time circuit breaker for aggressive parameter shifts.
//
// When meta-learning or RL-driven self-tuning pushes a `LearnableParams`
// field toward a more aggressive value (higher band ceiling, faster zone
// alpha, lower overflow threshold), the daemon may discover only later that
// the new value degrades outcome quality — visible as a drop in
// `RestoreQualityMonitor::quality`. This guard:
//
// 1. Records the *pre-shift* value of any tracked parameter whenever the
//    caller mutates it (callers must opt-in via `record_shift`).
// 2. Each cycle, the caller asks `evaluate(quality, now)` whether the
//    current observed quality demands a rollback to a recent pre-shift
//    value. The decision is conservative: only fires when quality is
//    below the safety floor AND at least one shift happened in the last
//    5 minutes AND the previous rollback cooldown has elapsed.
// 3. The caller applies the rollback (this module DECIDES; it does not
//    mutate `LearnableParams`) and then calls `mark_executed`, which
//    starts a 10-minute cooldown and clears the recent-shifts buffer.
//
// References:
// - [Nygard 2018] "Release It!" Ch.5 — circuit breaker as the canonical
//   pattern for auto-reverting a misbehaving downstream policy.
// - [Goodfellow 2016] "Deep Learning" §7 — when a learning rule degrades
//   validation loss, regress to the last-known-good parameter snapshot
//   rather than continuing to descend a poisoned gradient.

/// Discriminator for which kind of `LearnableParams` field was shifted.
/// Extend this enum (NEVER reorder existing variants — wire protocol
/// invariant for journal lines downstream) when a new tracked parameter
/// is added in a follow-up commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PolicyShiftKind {
    /// `overflow_thresholds.bg_pressure` shifted (background-pressure floor).
    OverflowThresholdBgPressure,
    /// `rl_pressure_bands` upper bound shifted (RL Q-table discretization).
    RlBandUpper,
    /// `zone_alpha` shifted (zone learning rate).
    ZoneAlpha,
}

/// Maximum number of recent shifts retained in the ring buffer. Bounded
/// per CLAUDE.md "bounded per-cycle work" and prevents memory growth in a
/// long-running daemon.
pub const POLICY_ROLLBACK_RING_CAP: usize = 20;

/// Recency window for shift relevance. A shift older than this is treated
/// as having "stuck" — its outcome is already baked into the long-term
/// quality EMA and rolling back would be paper-shuffling.
const POLICY_ROLLBACK_RECENT_WINDOW: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Cooldown after a rollback fires. Prevents thrashing if quality stays
/// low for unrelated reasons (e.g., a workload spike).
const POLICY_ROLLBACK_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Approach-3 wire (2026-06-07). Minimum number of hard-protected
/// disagreements (per `effect_decay::DecayWatchdog::hard_protected_decay_count_5min`)
/// inside the 5-min sliding window required to trigger an auto-revert
/// via `PolicyRollbackGuard::evaluate_from_decay`.
///
/// Calibrated against the observed prod incident (2026-06-07T19:35Z,
/// PID 16105): 27 decays in the session window with ~110 boosts on
/// Brave Browser Helper. Five disagreements in 5 minutes corresponds
/// to ≥1 ineffective action per 60 s — a clear signal the kernel is
/// not honouring our jetsam hints on the hard-protected target. The
/// 10-min cooldown on the guard itself prevents thrashing even if
/// decays stay elevated.
pub const HARD_PROTECTED_DECAY_THRESHOLD: usize = 5;

/// One entry in the rollback ring buffer: which parameter, what its value
/// was BEFORE the shift, and when the shift happened.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct PolicyShiftRecord {
    at: std::time::SystemTime,
    kind: PolicyShiftKind,
    pre_value: f64,
}

/// Public output of `PolicyRollbackGuard::evaluate`. One entry per
/// recent shift kind, with the value the caller should restore. The
/// caller is responsible for actually applying the restoration to
/// `LearnableParams` — this module only DECIDES.
#[derive(Debug, Clone)]
pub struct RollbackPlan {
    pub entries: Vec<RollbackPlanEntry>,
}

/// A single restoration instruction within a [`RollbackPlan`].
#[derive(Debug, Clone, Copy)]
pub struct RollbackPlanEntry {
    pub kind: PolicyShiftKind,
    pub pre_value: f64,
}

/// Real-time guard that decides when recent policy shifts must be
/// reverted on the basis of `RestoreQualityMonitor::quality`. See module
/// header for the full contract.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PolicyRollbackGuard {
    /// Bounded FIFO of recent shifts. Newest at the back, oldest at the
    /// front; evicted at `POLICY_ROLLBACK_RING_CAP`.
    recent_shifts: std::collections::VecDeque<PolicyShiftRecord>,
    /// Quality threshold below which a rollback fires.
    safety_floor: f64,
    /// `None` if no rollback has ever fired; otherwise the timestamp
    /// before which `evaluate` must continue to return `None`.
    cooldown_until: Option<std::time::SystemTime>,
}

impl PolicyRollbackGuard {
    /// Construct a guard with the given safety floor on quality. Typical
    /// production default is `0.35` (matches `RestoreQualityMonitor`'s
    /// historical stale threshold pre-2026-05).
    pub fn new(safety_floor: f64) -> Self {
        Self {
            recent_shifts: std::collections::VecDeque::with_capacity(POLICY_ROLLBACK_RING_CAP),
            safety_floor,
            cooldown_until: None,
        }
    }

    /// Record that a tracked parameter was shifted. `pre_value` is the
    /// value BEFORE the shift — i.e., the value the caller should restore
    /// to if a rollback is later triggered.
    ///
    /// Bounded: oldest record is evicted once the ring reaches
    /// [`POLICY_ROLLBACK_RING_CAP`].
    pub fn record_shift(
        &mut self,
        kind: PolicyShiftKind,
        pre_value: f64,
        at: std::time::SystemTime,
    ) {
        if self.recent_shifts.len() == POLICY_ROLLBACK_RING_CAP {
            self.recent_shifts.pop_front();
        }
        self.recent_shifts.push_back(PolicyShiftRecord {
            at,
            kind,
            pre_value,
        });
    }

    /// Decide whether a rollback should fire. O(1) ring scan — bounded by
    /// `POLICY_ROLLBACK_RING_CAP`.
    ///
    /// Fires when:
    /// - quality is strictly below `safety_floor`, AND
    /// - cooldown has elapsed (or no rollback has ever fired), AND
    /// - at least one recent shift sits within
    ///   [`POLICY_ROLLBACK_RECENT_WINDOW`] of `now`.
    ///
    /// Increments the observability counter once per call (success or
    /// not) so dashboards can compute "evaluation frequency / fire ratio".
    pub fn evaluate(&mut self, quality: f64, now: std::time::SystemTime) -> Option<RollbackPlan> {
        crate::engine::lse_counters::LSE_COUNTERS.inc_policy_rollback_evaluation();

        if quality >= self.safety_floor {
            return None;
        }
        if let Some(until) = self.cooldown_until {
            if now < until {
                return None;
            }
        }

        // Build a plan from shifts that fall inside the recency window.
        // Most-recent-first so the caller's vec[0] is the freshest.
        let mut entries: Vec<RollbackPlanEntry> = Vec::new();
        for rec in self.recent_shifts.iter().rev() {
            // SystemTime arithmetic is fallible across clock changes; on
            // failure we treat the record as out-of-window (safer than
            // panicking, matches daemon best-effort discipline).
            let in_window = match now.duration_since(rec.at) {
                Ok(elapsed) => elapsed <= POLICY_ROLLBACK_RECENT_WINDOW,
                Err(_) => false,
            };
            if in_window {
                entries.push(RollbackPlanEntry {
                    kind: rec.kind,
                    pre_value: rec.pre_value,
                });
            }
        }
        if entries.is_empty() {
            None
        } else {
            Some(RollbackPlan { entries })
        }
    }

    /// Caller invokes this after applying a `RollbackPlan` so the guard
    /// can start the cooldown and clear the now-stale shift buffer.
    pub fn mark_executed(&mut self, now: std::time::SystemTime) {
        self.cooldown_until = Some(now + POLICY_ROLLBACK_COOLDOWN);
        self.recent_shifts.clear();
        crate::engine::lse_counters::LSE_COUNTERS.inc_policy_rollback_execution();
    }

    /// Mark the guard as executed WITHOUT bumping the
    /// `policy_rollback_executions_total` counter — used by the
    /// decay-driven path so the dashboard can attribute the revert to
    /// `policy_rollback_triggered_by_decay_total` instead.
    pub fn mark_executed_silent(&mut self, now: std::time::SystemTime) {
        self.cooldown_until = Some(now + POLICY_ROLLBACK_COOLDOWN);
        self.recent_shifts.clear();
    }

    /// Approach-3 wire (2026-06-07). Effect-decay-driven evaluator.
    ///
    /// Decides whether a rollback should fire on the basis of the
    /// hard-protected disagreement count (rather than
    /// `RestoreQualityMonitor::quality`). Mirrors [`Self::evaluate`]'s
    /// gating discipline — cooldown + 5-min recency window on
    /// `recent_shifts` — but uses the decay-count threshold instead of
    /// the safety_floor comparison.
    ///
    /// Fires when:
    /// - `hp_decay_count >= HARD_PROTECTED_DECAY_THRESHOLD`, AND
    /// - the guard's cooldown has elapsed (or no rollback has ever fired), AND
    /// - at least one recent shift sits within
    ///   [`POLICY_ROLLBACK_RECENT_WINDOW`] of `now`.
    ///
    /// Does NOT consume `RestoreQualityMonitor::quality` — the two
    /// paths are independent quality signals; the cooldown gates both,
    /// so a quality-driven fire and a decay-driven fire cannot both
    /// land in the same 10-minute window. Strict superset of current
    /// behaviour: never prevents a quality-driven revert.
    pub fn evaluate_from_decay(
        &mut self,
        hp_decay_count: usize,
        now: std::time::SystemTime,
    ) -> Option<RollbackPlan> {
        crate::engine::lse_counters::LSE_COUNTERS.inc_policy_rollback_evaluation();
        if hp_decay_count < HARD_PROTECTED_DECAY_THRESHOLD {
            return None;
        }
        if let Some(until) = self.cooldown_until {
            if now < until {
                return None;
            }
        }
        let mut entries: Vec<RollbackPlanEntry> = Vec::new();
        for rec in self.recent_shifts.iter().rev() {
            let in_window = match now.duration_since(rec.at) {
                Ok(elapsed) => elapsed <= POLICY_ROLLBACK_RECENT_WINDOW,
                Err(_) => false,
            };
            if in_window {
                entries.push(RollbackPlanEntry {
                    kind: rec.kind,
                    pre_value: rec.pre_value,
                });
            }
        }
        if entries.is_empty() {
            None
        } else {
            Some(RollbackPlan { entries })
        }
    }

    /// Observability helper: current ring depth (for tests + dashboards).
    pub fn recent_shifts_len(&self) -> usize {
        self.recent_shifts.len()
    }

    /// Observability helper: oldest `pre_value` in the ring (for tests).
    pub fn oldest_pre_value(&self) -> Option<f64> {
        self.recent_shifts.front().map(|r| r.pre_value)
    }
}

/// Approach-3 wire (2026-06-07). Apply a [`RollbackPlan`] to the given
/// [`LearnableParams`]: restores `zone_alpha` and `rl_pressure_bands[2]`
/// to their pre-shift values. First-seen per kind wins (plan entries
/// are already most-recent-first per `evaluate` / `evaluate_from_decay`).
///
/// Returns the list of restored parameter names — the caller logs them.
///
/// IMPORTANT: this helper does NOT touch
/// `OutcomeTracker.weights` or any per-process learning state. That's
/// owned by other approaches (per the task spec). Only the
/// `LearnableParams` fields that the rollback guard actively tracks
/// (`PolicyShiftKind::ZoneAlpha` / `RlBandUpper`) are mutated here.
pub fn apply_rollback_plan(lp: &mut LearnableParams, plan: &RollbackPlan) -> Vec<&'static str> {
    let mut restored: Vec<&'static str> = Vec::with_capacity(plan.entries.len());
    let mut zone_alpha_done = false;
    let mut rl_upper_done = false;
    let mut overflow_done = false;
    for entry in &plan.entries {
        match entry.kind {
            PolicyShiftKind::ZoneAlpha if !zone_alpha_done => {
                lp.zone_alpha = entry.pre_value;
                zone_alpha_done = true;
                restored.push("zone_alpha");
            }
            PolicyShiftKind::RlBandUpper if !rl_upper_done => {
                lp.rl_pressure_bands[2] = entry.pre_value;
                rl_upper_done = true;
                restored.push("rl_band_upper");
            }
            PolicyShiftKind::OverflowThresholdBgPressure if !overflow_done => {
                // No direct field on `LearnableParams` — owned by
                // `OverflowGuard` in the daemon. Logged-only so the
                // operator can trace the intent.
                overflow_done = true;
                restored.push("overflow_bg_pressure(deferred)");
            }
            _ => {}
        }
    }
    restored
}

/// Approach-3 wire (2026-06-07). One-shot entry point for the daemon
/// to consult the effect-decay → rollback guard wire each cycle.
///
/// `hp_decay_count` is the result of
/// [`crate::engine::effect_decay::DecayWatchdog::hard_protected_decay_count_5min`].
/// `hp_decay_pids` is the snapshot from
/// [`crate::engine::effect_decay::DecayWatchdog::hard_protected_decay_pids`]
/// used for the operator-visible log line.
///
/// Returns `true` when a rollback fired; `false` otherwise (count
/// below threshold, cooldown active, no in-window shifts, or
/// learnable_params guard not yet initialised).
///
/// Side effects on success:
/// - Mutates `lp.zone_alpha` / `lp.rl_pressure_bands[2]` back to their
///   pre-shift values (per `apply_rollback_plan`).
/// - Bumps `LSE_COUNTERS.policy_rollback_triggered_by_decay_total` once.
/// - Emits one structured `tracing::warn!` line at target
///   `apollo.policy_rollback.decay` with the trigger PID list and the
///   restored fields.
/// - Starts the 10-min cooldown on the guard (via `mark_executed_silent`).
///
/// Does NOT touch `OutcomeTracker.weights` (per task spec — that's
/// owned by other approaches), `CausalGraph`, `NarsBelief`, or any
/// other learned-state component.
pub fn poke_rollback_guard_via_decay(
    lp: &mut LearnableParams,
    hp_decay_count: usize,
    hp_decay_pids: &[u32],
) -> bool {
    let now = std::time::SystemTime::now();
    // Compute the plan and end the &mut borrow on `policy_rollback_guard`
    // before we touch the rest of `lp`. `mark_executed_silent` happens in
    // a second short borrow after `apply_rollback_plan` mutates the params.
    let plan = match lp.policy_rollback_guard.as_mut() {
        Some(g) => match g.evaluate_from_decay(hp_decay_count, now) {
            Some(p) => p,
            None => return false,
        },
        None => return false,
    };
    let restored = apply_rollback_plan(lp, &plan);
    if let Some(g) = lp.policy_rollback_guard.as_mut() {
        g.mark_executed_silent(now);
    }
    crate::engine::lse_counters::LSE_COUNTERS.inc_policy_rollback_triggered_by_decay();
    // Single log line with the trigger PIDs and the reverted fields.
    // Sample to bound spam under pathological pressure — the 10-min
    // cooldown on the guard means this line can fire at most ~6× per
    // hour regardless of how often the daemon polls.
    tracing::warn!(
        target: "apollo.policy_rollback.decay",
        hp_decay_count = hp_decay_count,
        hp_decay_pids = ?hp_decay_pids,
        restored = ?restored,
        threshold = HARD_PROTECTED_DECAY_THRESHOLD,
        "EFFECT-DECAY AUTO-REVERT fired: hard-protected disagreements crossed threshold; \
         restored learnable params to pre-shift values"
    );
    true
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::outcome_tracker::{ExperienceRecord, PatternWeight};
    use std::collections::HashMap;

    /// `policy_rollback_executions_total` is a process-global LSE counter, and
    /// lib tests share one process. Three tests here touch it — one asserts it
    /// does *not* move, two make it move — so they take turns. Without this the
    /// reader fails roughly one run in three, having observed a sibling's bump.
    /// Poisoning is irrelevant: the lock orders access, it guards no invariant.
    static ROLLBACK_EXECUTIONS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn make_ot_persisted() -> OutcomeTrackerPersisted {
        let mut weights = HashMap::new();
        // Process with signal: keep.
        weights.insert(
            "brave".to_string(),
            PatternWeight {
                throttle_count: 10,
                effective_count: 7,
            },
        );
        // Process without signal: prune (1 throttle, 0 effective).
        weights.insert(
            "noise".to_string(),
            PatternWeight {
                throttle_count: 1,
                effective_count: 0,
            },
        );

        let co_occurrence = vec![
            ("a".into(), "b".into(), 20), // will decay to 18, kept
            ("c".into(), "d".into(), 2),  // will decay to ~2, borderline
            ("e".into(), "f".into(), 1),  // will decay to ~1, pruned
        ];

        let mut experience_records = Vec::new();
        for i in 0..400 {
            experience_records.push(ExperienceRecord {
                process_name: format!("proc_{}", i % 10),
                pressure_at_action: 0.6,
                pressure_drop: 0.03,
                effective: i % 3 == 0,
                workload: 0,
                action_type: Some(crate::engine::learning_pipeline::ActionKind::Throttle),
                ..Default::default()
            });
        }

        OutcomeTrackerPersisted {
            weights,
            total_effective: 50,
            total_resolved: 100,
            baseline_drop_ema: 0.25,
            baseline_samples: 100,
            experience_records,
            co_occurrence,
            natural_drift_ema: 0.01,
            hop_groups: HashMap::new(),
            drift_detector: None,
            blocked_patterns: HashMap::new(),
        }
    }

    #[test]
    fn aggregate_outcome_history_is_bounded_without_changing_its_rate() {
        let mut outcomes = make_ot_persisted();
        outcomes.total_resolved = 10_000;
        outcomes.total_effective = 6_250;

        bound_outcome_totals(&mut outcomes);

        assert_eq!(outcomes.total_resolved, OUTCOME_TOTAL_EVIDENCE_CAP);
        let rate = outcomes.total_effective as f64 / outcomes.total_resolved as f64;
        assert!((rate - 0.625).abs() < 0.005);
    }

    #[test]
    fn self_improve_decays_co_occurrence() {
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: Some(make_ot_persisted()),
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        state.self_improve();
        let ot = state.outcome_tracker.as_ref().unwrap();
        // (a, b, 20) → 18 after decay, kept.
        assert!(ot.co_occurrence.iter().any(|e| e.0 == "a" && e.2 == 18));
        // (e, f, 1) → ~1 after decay, pruned.
        assert!(!ot.co_occurrence.iter().any(|e| e.0 == "e"));
    }

    #[test]
    fn self_improve_prunes_noisy_weights() {
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: Some(make_ot_persisted()),
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        state.self_improve();
        let ot = state.outcome_tracker.as_ref().unwrap();
        assert!(ot.weights.contains_key("brave"), "high-signal weight kept");
        assert!(!ot.weights.contains_key("noise"), "no-signal weight pruned");
    }

    #[test]
    fn self_improve_caps_experience() {
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: Some(make_ot_persisted()),
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        assert_eq!(
            state
                .outcome_tracker
                .as_ref()
                .unwrap()
                .experience_records
                .len(),
            400
        );
        state.self_improve();
        assert_eq!(
            state
                .outcome_tracker
                .as_ref()
                .unwrap()
                .experience_records
                .len(),
            EXPERIENCE_CAP
        );
    }

    #[test]
    fn self_improve_does_not_increment_generations() {
        // persist_generations is incremented exactly once per persist cycle by
        // persist_improved() BEFORE calling self_improve(). self_improve() must
        // NOT increment it again — doing so would advance the counter by 2 per
        // cycle, making all decay / half-life calculations run at 2× intended rate.
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 5,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        state.self_improve();
        assert_eq!(
            state.persist_generations, 5,
            "self_improve must not touch persist_generations"
        );
    }

    #[test]
    fn validate_clamps_zones() {
        let si = SignalIntelligencePersisted {
            hazard: crate::engine::hazard_model::HazardModel::new(),
            mpc: crate::engine::mpc_horizon::MpcController::new(3, 0.5).to_persisted(),
            learned_mid_entry: 0.99,  // way out of range
            learned_high_entry: 0.10, // below mid
            utility_entropy: 5.0,     // out of [0,1]
            utility_hazard: -1.0,
            utility_lotka: 0.7,
            utility_mpc: 0.3,
            overflow_episode_active: false,
            overflow_episode_recorded: false,
            kf_pressure: None,
            kf_swap: None,
            kf_mv: None,
        };
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: Some(si),
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        state.validate();
        let si = state.signal_intelligence.as_ref().unwrap();
        // Zones reset to defaults because mid >= high after clamping.
        assert_eq!(si.learned_mid_entry, 0.30);
        assert_eq!(si.learned_high_entry, 0.50);
        // Utilities clamped.
        assert_eq!(si.utility_entropy, 1.0);
        assert_eq!(si.utility_hazard, 0.0);
    }

    #[test]
    fn validate_clamps_drift() {
        let ot = OutcomeTrackerPersisted {
            weights: HashMap::new(),
            total_effective: 0,
            total_resolved: 0,
            baseline_drop_ema: 2.0, // out of range
            baseline_samples: 0,
            experience_records: vec![],
            co_occurrence: vec![],
            natural_drift_ema: -0.5, // out of range
            hop_groups: HashMap::new(),
            drift_detector: None,
            blocked_patterns: HashMap::new(),
        };
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: Some(ot),
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        state.validate();
        let ot = state.outcome_tracker.as_ref().unwrap();
        assert_eq!(ot.baseline_drop_ema, 1.0);
        assert_eq!(ot.natural_drift_ema, -0.2);
    }

    #[test]
    fn restore_quality_monitor_detects_stale() {
        let mut monitor = RestoreQualityMonitor::new();
        // Feed WARMUP_CYCLES + QUALITY_WINDOW total. Within the observation
        // window (post-warmup), only 2 of 50 outcomes are effective — that is
        // well below half of a 20% steady-state.
        for i in 0..(WARMUP_CYCLES + QUALITY_WINDOW) {
            let in_observation = i >= WARMUP_CYCLES;
            let eff = if in_observation && i < WARMUP_CYCLES + 2 {
                1
            } else {
                0
            };
            monitor.observe(eff, 1);
        }
        // Simulate a healthy steady-state of 20% (matches real production).
        let verdict = monitor.verdict(0.20).expect("should have verdict");
        assert!(
            verdict.stale,
            "effectiveness < 50% of steady-state must be flagged stale"
        );
        // quality ≈ 3/52 ≈ 0.058; stale_threshold = 0.20 * 0.5 = 0.10.
        assert!(verdict.quality < 0.10);
    }

    #[test]
    fn restore_quality_monitor_approves_good_state() {
        let mut monitor = RestoreQualityMonitor::new();
        // 40/50 effective in the observation window — clearly above baseline.
        for i in 0..(WARMUP_CYCLES + QUALITY_WINDOW) {
            let in_observation = i >= WARMUP_CYCLES;
            let eff = if in_observation && i < WARMUP_CYCLES + 40 {
                1
            } else {
                0
            };
            monitor.observe(eff, 1);
        }
        let verdict = monitor.verdict(0.20).expect("should have verdict");
        assert!(!verdict.stale, "good effectiveness should not be stale");
        assert!(verdict.quality > 0.7);
    }

    #[test]
    fn restore_quality_fires_only_once() {
        let mut monitor = RestoreQualityMonitor::new();
        for _ in 0..(WARMUP_CYCLES + QUALITY_WINDOW) {
            monitor.observe(1, 1);
        }
        assert!(monitor.verdict(0.20).is_some());
        assert!(
            monitor.verdict(0.20).is_none(),
            "second call should return None"
        );
        assert!(monitor.is_done());
    }

    #[test]
    fn restore_quality_monitor_ignores_warmup_noise() {
        // This test reproduces the production bug: the first cycles post-restart
        // have 0 effective outcomes (pending actions resolving with stale data).
        // Before the fix, this contaminated the measurement; after the fix, the
        // warmup is skipped and the clean observation window sees good data.
        let mut monitor = RestoreQualityMonitor::new();

        // Warmup: 20 cycles of pure noise (0 effective, 1 resolved each).
        for _ in 0..WARMUP_CYCLES {
            monitor.observe(0, 1);
        }
        // Observation: 50 cycles at healthy 20% effectiveness.
        for i in 0..QUALITY_WINDOW {
            let eff = if i < 10 { 1 } else { 0 };
            monitor.observe(eff, 1);
        }

        let verdict = monitor.verdict(0.20).expect("should have verdict");
        // Measured quality should reflect ONLY the observation window.
        // 10/50 effective → (10+1)/(50+2) = 11/52 ≈ 0.212 (healthy).
        assert!(
            !verdict.stale,
            "warmup noise must NOT contaminate verdict (quality={})",
            verdict.quality
        );
        assert!(verdict.quality > 0.18 && verdict.quality < 0.25);
    }

    #[test]
    fn restore_quality_monitor_waits_for_minimum_samples() {
        // Even after the full window, if too few outcomes resolved (sparse
        // traffic), the monitor returns neutral 0.5 instead of a noisy verdict.
        let mut monitor = RestoreQualityMonitor::new();
        for i in 0..(WARMUP_CYCLES + QUALITY_WINDOW) {
            // Only 10 resolved outcomes total in the observation window —
            // below MIN_RESOLVED = 30.
            let resolved = if (WARMUP_CYCLES..WARMUP_CYCLES + 10).contains(&i) {
                1
            } else {
                0
            };
            monitor.observe(0, resolved);
        }
        let verdict = monitor.verdict(0.20).expect("should have verdict");
        assert!(!verdict.stale, "too-few-samples verdict must not be stale");
        assert_eq!(verdict.quality, 0.5);
    }

    // ── LearnableParams tests ───────────────────────────────────────────

    #[test]
    fn learnable_params_defaults_match_hardcoded() {
        let lp = LearnableParams::default();
        assert_eq!(lp.kalman_pressure_r, 0.02);
        assert_eq!(lp.kalman_pressure_q, 0.005);
        assert_eq!(lp.rl_pressure_bands, [0.50, 0.80, 0.92]);
        assert_eq!(lp.rl_compressor_bands, [0.30, 0.60]);
        assert_eq!(lp.zone_alpha, 0.005);
        assert_eq!(lp.outcome_wait_secs, 30);
        assert_eq!(lp.outcome_effective_threshold, 0.01);
        assert_eq!(lp.experience_pressure_band, 0.10);
        assert_eq!(lp.nars_drift_threshold, 0.20);
        assert_eq!(lp.nars_decay_factor, 0.95);
        assert_eq!(lp.cusum_k, 0.02);
        assert_eq!(lp.cusum_h, 0.12);
        assert_eq!(lp.pid_target, 0.65);
        assert_eq!(lp.pid_decay, 0.98);
        assert_eq!(lp.ws_spike_threshold, 25.0);
        assert_eq!(lp.fluidity_degraded_threshold, 0.65);
        assert_eq!(lp.hazard_lr, 0.01);
        assert_eq!(lp.max_foreground_share, 0.40);
        assert_eq!(lp.max_background_share, 0.15);
        assert_eq!(lp.tuning_cycles, 0);
    }

    #[test]
    fn learnable_params_serde_roundtrip() {
        let lp = LearnableParams {
            kalman_pressure_r: 0.03,
            rl_pressure_bands: [0.45, 0.75, 0.90],
            zone_alpha: 0.01,
            tuning_cycles: 42,
            ..Default::default()
        };
        let json = serde_json::to_string(&lp).unwrap();
        let restored: LearnableParams = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.kalman_pressure_r, 0.03);
        assert_eq!(restored.rl_pressure_bands, [0.45, 0.75, 0.90]);
        assert_eq!(restored.zone_alpha, 0.01);
        assert_eq!(restored.tuning_cycles, 42);
    }

    #[test]
    fn learnable_params_validate_clamps_out_of_range() {
        let mut lp = LearnableParams {
            kalman_pressure_r: 999.0,
            kalman_pressure_q: -1.0,
            rl_pressure_bands: [0.01, 0.02, 0.03], // way below range
            rl_compressor_bands: [0.99, 0.01],     // inverted
            zone_alpha: 0.0,
            outcome_wait_secs: 0,
            nars_decay_factor: 0.0,
            pid_target: 0.0,
            meta_effectiveness_ema: 5.0,
            ..Default::default()
        };
        lp.validate();
        assert_eq!(lp.kalman_pressure_r, 0.5);
        assert_eq!(lp.kalman_pressure_q, 0.001);
        assert!(lp.rl_pressure_bands[0] >= 0.30);
        assert!(lp.rl_pressure_bands[1] > lp.rl_pressure_bands[0]);
        assert!(lp.rl_pressure_bands[2] > lp.rl_pressure_bands[1]);
        assert!(lp.rl_compressor_bands[1] > lp.rl_compressor_bands[0]);
        assert_eq!(lp.zone_alpha, 0.001);
        assert_eq!(lp.outcome_wait_secs, 10);
        assert_eq!(lp.nars_decay_factor, 0.90);
        assert_eq!(lp.pid_target, 0.40);
        assert_eq!(lp.meta_effectiveness_ema, 1.0);
    }

    #[test]
    fn learnable_params_backward_compat_missing_field() {
        // Simulate old learned_state.json without learnable_params field.
        let json = r#"{"version":1}"#;
        let state: LearnedState = serde_json::from_str(json).unwrap();
        assert!(state.learnable_params.is_none());
        // Default fallback works.
        let lp = state.learnable_params.unwrap_or_default();
        assert_eq!(lp.pid_target, 0.65);
    }

    #[test]
    fn learnable_params_monotonicity_enforcement() {
        let mut lp = LearnableParams {
            rl_pressure_bands: [0.55, 0.55, 0.55], // all same
            ..Default::default()
        };
        lp.validate();
        // After validation, must be strictly increasing with ≥0.05 gap.
        assert!(lp.rl_pressure_bands[1] > lp.rl_pressure_bands[0]);
        assert!(lp.rl_pressure_bands[2] > lp.rl_pressure_bands[1]);
    }

    // ── Meta-learning tests (Phase 6) ───────────────────────────────────────

    #[test]
    fn meta_learn_stuck_increases_learning_rates() {
        let mut lp = LearnableParams::default();
        // Build up a solid meta_effectiveness_ema by running many cycles
        // α=0.01 → need ~100 cycles to converge
        for _ in 0..200 {
            lp.meta_learn(0.60, 0.001);
        }
        let alpha_before = lp.zone_alpha;
        let lr_before = lp.hazard_lr;
        // Now effectiveness drops below the EMA - 0.02 → stuck
        lp.meta_learn(0.30, 0.001);
        assert!(
            lp.zone_alpha > alpha_before || lp.hazard_lr > lr_before,
            "stuck system should increase learning rates: zone_alpha {} vs {}, hazard_lr {} vs {}",
            lp.zone_alpha,
            alpha_before,
            lp.hazard_lr,
            lr_before
        );
    }

    #[test]
    fn meta_learn_converged_decreases_learning_rates() {
        let mut lp = LearnableParams::default();
        // Build up stable effectiveness EMA
        for _ in 0..200 {
            lp.meta_learn(0.50, 0.001);
        }
        let alpha_before = lp.zone_alpha;
        let lr_before = lp.hazard_lr;
        // Simulate converged: low velocity, stable effectiveness (within ±0.02)
        lp.meta_learn(0.50, 0.001);
        assert!(
            lp.zone_alpha <= alpha_before && lp.hazard_lr <= lr_before,
            "converged system should decrease learning rates: zone_alpha {} vs {}, hazard_lr {} vs {}",
            lp.zone_alpha, alpha_before, lp.hazard_lr, lr_before
        );
    }

    #[test]
    fn meta_learn_respects_clamps_after_many_stuck_cycles() {
        let mut lp = LearnableParams::default();
        // Many stuck cycles → rates should be clamped
        for i in 0..100 {
            lp.meta_learn(0.50 - (i as f64) * 0.005, 0.001);
        }
        assert!(
            lp.zone_alpha <= 0.05,
            "zone_alpha should be clamped: {}",
            lp.zone_alpha
        );
        assert!(
            lp.hazard_lr <= 0.1,
            "hazard_lr should be clamped: {}",
            lp.hazard_lr
        );
    }

    #[test]
    fn meta_learn_no_action_before_warmup() {
        let mut lp = LearnableParams::default();
        let alpha_before = lp.zone_alpha;
        // Only 2 cycles → no adjustment yet
        lp.meta_learn(0.30, 0.001);
        lp.meta_learn(0.30, 0.001);
        assert_eq!(
            lp.zone_alpha, alpha_before,
            "should not adjust before warmup"
        );
    }

    #[test]
    fn meta_learn_tuning_cycles_increment() {
        let mut lp = LearnableParams::default();
        assert_eq!(lp.tuning_cycles, 0);
        lp.meta_learn(0.50, 0.01);
        assert_eq!(lp.tuning_cycles, 1);
        lp.meta_learn(0.50, 0.01);
        assert_eq!(lp.tuning_cycles, 2);
    }

    #[test]
    fn local_consolidator_default_absent_on_collect() {
        use crate::engine::effectiveness_tracker::EffectivenessTracker;
        use crate::engine::optimization_skills::SkillRegistry;
        use crate::engine::outcome_tracker::OutcomeTracker;
        use crate::engine::predictive_agent::SpecialistAccuracyTracker;
        use crate::engine::signal_intelligence::SignalIntelligence;

        let si = SignalIntelligence::new();
        let ot = OutcomeTracker::new();
        let sa = SpecialistAccuracyTracker::new();
        let sr = SkillRegistry::new();
        let et = EffectivenessTracker::new();
        let maint = MaintenanceState::default();
        let state = LearnedState::collect(
            &si, &ot, &sa, &sr, &et, None, None, None, None, None, None, None, &maint,
        );
        assert!(
            state.local_consolidator.is_none(),
            "collect() leaves local consolidation to the live supplement"
        );
    }

    #[test]
    fn checkpoint_merge_preserves_unowned_fields_and_prefers_live_snapshots() {
        use crate::engine::effectiveness_tracker::EffectivenessTracker;
        use crate::engine::optimization_skills::SkillRegistry;
        use crate::engine::outcome_tracker::OutcomeTracker;
        use crate::engine::predictive_agent::SpecialistAccuracyTracker;
        use crate::engine::signal_intelligence::SignalIntelligence;

        let si = SignalIntelligence::new();
        let ot = OutcomeTracker::new();
        let sa = SpecialistAccuracyTracker::new();
        let sr = SkillRegistry::new();
        let et = EffectivenessTracker::new();
        let maint = MaintenanceState::default();
        let mut previous = LearnedState::collect(
            &si, &ot, &sa, &sr, &et, None, None, None, None, None, None, None, &maint,
        );
        previous.local_consolidator = Some(LocalConsolidator::default());
        previous.policy_aggregator_mode = Some("ds".to_string());
        previous.meta_cognition = Some(MetaCognition::new());

        let mut checkpoint = LearnedState::collect(
            &si, &ot, &sa, &sr, &et, None, None, None, None, None, None, None, &maint,
        );
        let mut live_meta = MetaCognition::new();
        live_meta.humble_mode = true;
        checkpoint.meta_cognition = Some(live_meta);
        checkpoint.preserve_uncollected_fields(previous);

        assert!(checkpoint.local_consolidator.is_some());
        assert_eq!(checkpoint.policy_aggregator_mode.as_deref(), Some("ds"));
        assert!(checkpoint.meta_cognition.unwrap().humble_mode);
    }

    #[test]
    fn omitted_perceptual_store_survives_the_next_learned_checkpoint() {
        use crate::engine::effectiveness_tracker::EffectivenessTracker;
        use crate::engine::optimization_skills::SkillRegistry;
        use crate::engine::outcome_tracker::OutcomeTracker;
        use crate::engine::perceptual::store::{
            PerceptualStoreMetrics, PerceptualStorePersisted, PERCEPTUAL_STORE_SCHEMA_VERSION,
        };
        use crate::engine::predictive_agent::SpecialistAccuracyTracker;
        use crate::engine::signal_intelligence::SignalIntelligence;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        let si = SignalIntelligence::new();
        let ot = OutcomeTracker::new();
        let sa = SpecialistAccuracyTracker::new();
        let sr = SkillRegistry::new();
        let et = EffectivenessTracker::new();
        let maint = MaintenanceState::default();
        let store = PerceptualStorePersisted {
            schema_version: PERCEPTUAL_STORE_SCHEMA_VERSION,
            observations: Vec::new(),
            metrics: PerceptualStoreMetrics {
                ingested_total: 4,
                stored_total: 4,
                ..PerceptualStoreMetrics::default()
            },
        };

        assert!(LearnedState::persist_improved(
            &si,
            &ot,
            &sa,
            &sr,
            &et,
            None,
            None,
            &path,
            0,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &maint,
            LearnedStateSupplement {
                perceptual_store: Some(store.clone()),
                ..LearnedStateSupplement::default()
            },
        ));
        assert!(LearnedState::persist_improved(
            &si,
            &ot,
            &sa,
            &sr,
            &et,
            None,
            None,
            &path,
            1,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &maint,
            LearnedStateSupplement::default(),
        ));

        let loaded = LearnedState::load(&path).expect("learned-state checkpoint must load");
        assert_eq!(loaded.perceptual_store, Some(store));
    }

    #[test]
    fn live_process_baselines_replace_the_previous_checkpoint() {
        use crate::engine::effectiveness_tracker::EffectivenessTracker;
        use crate::engine::optimization_skills::SkillRegistry;
        use crate::engine::outcome_tracker::OutcomeTracker;
        use crate::engine::predictive_agent::SpecialistAccuracyTracker;
        use crate::engine::process_baseline::ProcessBaselineMap;
        use crate::engine::signal_intelligence::SignalIntelligence;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        let si = SignalIntelligence::new();
        let ot = OutcomeTracker::new();
        let sa = SpecialistAccuracyTracker::new();
        let sr = SkillRegistry::new();
        let et = EffectivenessTracker::new();
        let maint = MaintenanceState::default();

        let mut boot = ProcessBaselineMap::new();
        boot.observe("boot-only", 1.0, 1.0, 1.0);
        assert!(LearnedState::persist_improved(
            &si,
            &ot,
            &sa,
            &sr,
            &et,
            None,
            None,
            &path,
            0,
            None,
            None,
            None,
            None,
            Some(boot),
            None,
            None,
            &maint,
            LearnedStateSupplement::default(),
        ));

        let mut live = ProcessBaselineMap::new();
        for _ in 0..5 {
            live.observe("live-process", 4.0, 2.0, 0.5);
        }
        assert!(LearnedState::persist_improved(
            &si,
            &ot,
            &sa,
            &sr,
            &et,
            None,
            None,
            &path,
            1,
            None,
            None,
            None,
            None,
            Some(live.clone()),
            None,
            None,
            &maint,
            LearnedStateSupplement::default(),
        ));

        let loaded = LearnedState::load(&path).expect("learned-state checkpoint must load");
        let baselines = loaded
            .process_baselines
            .expect("live process baselines must be in the checkpoint");
        assert!(baselines.entries.contains_key("live-process"));
        assert!(!baselines.entries.contains_key("boot-only"));
        assert_eq!(baselines.warm_count(), live.warm_count());
    }

    #[test]
    fn local_consolidator_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("apollo_local_s2_{}.json", std::process::id()));
        let seed = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: Some(LocalConsolidator::default()),
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        seed.persist(&tmp);
        let loaded = LearnedState::load_local_consolidator(&tmp)
            .expect("local consolidation memory must survive round-trip");
        assert_eq!(loaded.total_consolidations, 0);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn load_local_consolidator_missing_file_returns_none() {
        let tmp =
            std::env::temp_dir().join(format!("apollo_local_missing_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        assert!(LearnedState::load_local_consolidator(&tmp).is_none());
    }

    #[test]
    fn local_consolidator_serde_backward_compat_and_teacher_retirement() {
        // Legacy prompt-teacher memory is deliberately ignored. The local
        // path starts from measured evidence on this installation.
        let old_json = r#"{"version":1,"teacher_consolidator":{"total_consolidations":99}}"#;
        let state: LearnedState =
            serde_json::from_str(old_json).expect("legacy teacher data must not prevent restore");
        assert!(state.local_consolidator.is_none());
    }

    // ── Schema versioning tests ─────────────────────────────────────────────

    #[test]
    fn test_schema_version_default_is_zero() {
        // JSON with no `version` key represents a pre-versioning file.
        // `default_version()` must return 0 so `try_migrate` can upgrade it.
        let state: LearnedState =
            serde_json::from_str("{}").expect("empty object must deserialize");
        assert_eq!(
            state.version, 0,
            "missing version key must deserialize as 0 (pre-versioning baseline)"
        );
    }

    #[test]
    fn test_migrate_v0_to_current() {
        // v0 → v1 is a no-op baseline: no structural changes, just stamps version.
        let state = LearnedState {
            perceptual_store: None,
            version: 0,
            signal_intelligence: None,
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        let migrated = try_migrate(0, state);
        assert_eq!(
            migrated.version, CURRENT_SCHEMA_VERSION,
            "try_migrate(0, _) must stamp version == CURRENT_SCHEMA_VERSION"
        );
    }

    #[test]
    fn test_migrate_v1_resets_kf_mv() {
        // v1 → v2: kf_mv slot 3 changed semantics (pressure proxy → lyapunov_norm).
        // Migration must clear kf_mv so the filter reconverges cleanly rather than
        // inheriting stale slot-3 state from the previous signal assignment.
        use crate::engine::signal_intelligence::SignalIntelligence;
        let si_persisted = SignalIntelligence::new().to_persisted();
        assert!(si_persisted.kf_mv.is_some(), "precondition: kf_mv present");
        let state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: Some(si_persisted),
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            effectiveness_tracker: None,
            overflow_guard_history: None,
            frozen_pids: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        let migrated = try_migrate(1, state);
        assert_eq!(migrated.version, CURRENT_SCHEMA_VERSION);
        assert!(
            migrated
                .signal_intelligence
                .as_ref()
                .and_then(|si| si.kf_mv.as_ref())
                .is_none(),
            "v1→v2 must clear kf_mv to None"
        );
    }

    #[test]
    fn future_schema_is_preserved_by_migration_and_rejected_by_load() {
        let future_version = CURRENT_SCHEMA_VERSION + 1;
        let state: LearnedState = serde_json::from_value(serde_json::json!({
            "version": future_version
        }))
        .expect("minimal learned state");
        let migrated = try_migrate(future_version, state);
        assert_eq!(migrated.version, future_version);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        std::fs::write(
            &path,
            serde_json::json!({"version": future_version}).to_string(),
        )
        .expect("write future checkpoint");
        assert!(LearnedState::load(&path).is_none());

        let older: LearnedState = serde_json::from_value(serde_json::json!({
            "version": CURRENT_SCHEMA_VERSION,
            "persist_generations": 9
        }))
        .expect("older state");
        older.persist(&path);
        let retained: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("future checkpoint retained"),
        )
        .expect("valid retained checkpoint");
        assert_eq!(retained["version"].as_u64(), Some(future_version as u64));
    }

    #[test]
    fn malformed_primary_recovers_previous_transactional_checkpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        let mut state: LearnedState = serde_json::from_value(serde_json::json!({
            "version": CURRENT_SCHEMA_VERSION,
            "persist_generations": 1
        }))
        .expect("minimal learned state");
        state.persist(&path);
        state.persist_generations = 2;
        state.persist(&path);
        std::fs::write(&path, "{truncated").expect("corrupt primary");

        let recovered = LearnedState::load(&path).expect("previous checkpoint fallback");
        assert_eq!(recovered.persist_generations, 1);
    }

    #[test]
    fn hostile_scheduler_fields_are_rejected_during_load_and_recover_previous() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        let previous = dir.path().join("learned_state.json.previous");
        std::fs::write(
            &previous,
            serde_json::json!({
                "version": CURRENT_SCHEMA_VERSION,
                "persist_generations": 7
            })
            .to_string(),
        )
        .expect("write previous checkpoint");

        let cooldown = serde_json::json!({
            "key": {
                "family": "markov_prewarm",
                "mode": "treatment",
                "arm": "markov_cache_only",
                "action_class": "markov_predicted_app",
                "context": "general"
            },
            "expires_wall_unix_secs": 100000
        });
        std::fs::write(
            &path,
            serde_json::json!({
                "version": CURRENT_SCHEMA_VERSION,
                "persist_generations": 99,
                "exploration_scheduler": {
                    "schema_version": 1,
                    "origin": {
                        "installation_id": 7,
                        "hardware": {"p_core_count": 4, "e_core_count": 4, "ram_gib": 8}
                    },
                    "cooldowns": vec![cooldown; 257]
                }
            })
            .to_string(),
        )
        .expect("write over-cap primary");
        assert_eq!(
            LearnedState::load(&path)
                .expect("previous checkpoint")
                .persist_generations,
            7
        );

        std::fs::write(
            &path,
            serde_json::json!({
                "version": CURRENT_SCHEMA_VERSION,
                "persist_generations": 100,
                "exploration_scheduler": {
                    "schema_version": 1,
                    "origin": {
                        "installation_id": 7,
                        "hardware": {"p_core_count": 4, "e_core_count": 4, "ram_gib": 8}
                    },
                    "reserved": "x".repeat(crate::engine::exploration_scheduler::MAX_SERIALIZED_BYTES + 1)
                }
            })
            .to_string(),
        )
        .expect("write oversized primary");
        assert_eq!(
            LearnedState::load(&path)
                .expect("previous checkpoint")
                .persist_generations,
            7
        );
    }

    #[test]
    fn companion_graph_patch_load_roundtrip() {
        use crate::engine::companion_graph::CompanionGraph;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ls.json");

        // Seed an empty file so patch_companion_graph can load+update.
        let blank = LearnedState {
            perceptual_store: None,
            version: CURRENT_SCHEMA_VERSION,
            signal_intelligence: None,
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            effectiveness_tracker: None,
            overflow_guard_history: None,
            frozen_pids: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        blank.persist(&path);

        // Mirror the lift-gate test fixture: Slack co-occurs with Brave but
        // a separate workload runs without Slack, so its global base rate
        // stays low and lift > 2.0.
        let mut g = CompanionGraph::new();
        for c in 0..200 {
            g.observe_cycle(Some("Brave"), &["Slack".into()], c);
        }
        for c in 200..1000 {
            g.observe_cycle(Some("Other"), &["unrelated".into()], c);
        }
        LearnedState::patch_companion_graph(&path, &g);

        let restored =
            LearnedState::load_companion_graph(&path).expect("companion graph should be restored");
        assert!(restored.is_companion_of("Brave", "Slack"));
        assert_eq!(restored.total_cycles(), g.total_cycles());
    }

    #[test]
    fn load_companion_graph_returns_none_when_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing.json");
        assert!(LearnedState::load_companion_graph(&path).is_none());
    }

    // ── Phase 4.3 — PolicyRollbackGuard tests ─────────────────────────────
    //
    // Discipline: each test exercises ONE behavior of the guard's contract,
    // and all four sit alongside the existing `RestoreQualityMonitor` tests
    // because they share the same quality signal as input.

    #[test]
    fn policy_rollback_no_recent_shift_returns_none() {
        // No shifts recorded → evaluate must return None even at terrible
        // quality. Rationale: rollback only undoes a *recent* action; with
        // no actions to undo, there is nothing to do.
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH;
        let plan = guard.evaluate(0.05, now);
        assert!(plan.is_none(), "no shifts → no plan");
    }

    #[test]
    fn policy_rollback_low_quality_with_recent_shift_returns_plan() {
        // A shift was just recorded; quality drops below the floor → plan.
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        guard.record_shift(PolicyShiftKind::OverflowThresholdBgPressure, 0.62, now);
        let plan = guard.evaluate(0.10, now + std::time::Duration::from_secs(30));
        let plan = plan.expect("low quality with recent shift must produce a plan");
        assert_eq!(plan.entries.len(), 1);
        assert!(matches!(
            plan.entries[0].kind,
            PolicyShiftKind::OverflowThresholdBgPressure
        ));
        assert!((plan.entries[0].pre_value - 0.62).abs() < f64::EPSILON);
    }

    #[test]
    fn policy_rollback_cooldown_blocks_subsequent_eval() {
        let _serialized = ROLLBACK_EXECUTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // After mark_executed, the next call must return None even if
        // quality is still bad and new shifts were recorded. Prevents
        // rollback storms during a sustained-bad-quality regime.
        let mut guard = PolicyRollbackGuard::new(0.35);
        let t0 = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        guard.record_shift(PolicyShiftKind::ZoneAlpha, 0.005, t0);
        let plan = guard.evaluate(0.10, t0 + std::time::Duration::from_secs(60));
        assert!(plan.is_some(), "first eval should fire");
        guard.mark_executed(t0 + std::time::Duration::from_secs(60));

        // Even with a new shift right after, cooldown blocks for 10 min.
        guard.record_shift(
            PolicyShiftKind::RlBandUpper,
            0.92,
            t0 + std::time::Duration::from_secs(120),
        );
        let plan2 = guard.evaluate(0.05, t0 + std::time::Duration::from_secs(180));
        assert!(plan2.is_none(), "cooldown must block within 10 min");

        // After the 10-minute cooldown elapses, a freshly-recorded shift
        // plus low quality must fire again. The recency window (5 min)
        // forces the new shift to be near the post-cooldown timestamp;
        // anything older is correctly out-of-window.
        let post_cooldown = t0 + std::time::Duration::from_secs(665);
        guard.record_shift(PolicyShiftKind::ZoneAlpha, 0.01, post_cooldown);
        let plan3 = guard.evaluate(0.05, post_cooldown + std::time::Duration::from_secs(5));
        assert!(plan3.is_some(), "after cooldown, eval should fire again");
    }

    #[test]
    fn policy_rollback_ring_buffer_caps_at_20() {
        // Recording > 20 shifts must evict oldest (bounded memory).
        let mut guard = PolicyRollbackGuard::new(0.35);
        let base = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        for i in 0..30u64 {
            guard.record_shift(
                PolicyShiftKind::ZoneAlpha,
                0.001 * i as f64,
                base + std::time::Duration::from_secs(i),
            );
        }
        assert_eq!(
            guard.recent_shifts_len(),
            POLICY_ROLLBACK_RING_CAP,
            "ring buffer must cap at {POLICY_ROLLBACK_RING_CAP}"
        );
        // Oldest evicted: first remaining entry is shift #10 (index 10).
        let oldest = guard.oldest_pre_value().expect("ring not empty");
        assert!(
            (oldest - 0.001 * 10.0).abs() < f64::EPSILON,
            "oldest pre_value should be from shift #10, got {oldest}"
        );
    }

    /// Sprint 11 — Phase 4.3 AUTO-REVERT end-to-end. Mutate zone_alpha
    /// in LearnableParams, drop restore quality below floor, run the
    /// outer `LearnedState::self_improve`, assert zone_alpha was
    /// restored to its pre-shift value. Locks the loop closure that
    /// distinguishes Sprint 10 (log-only) from Sprint 11 (apply).
    #[test]
    fn auto_revert_restores_zone_alpha_after_low_quality() {
        let _serialized = ROLLBACK_EXECUTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Construct a LearnedState with a learnable_params + an
        // already-populated guard with a recent ZoneAlpha shift.
        let mut state = LearnedState {
            perceptual_store: None,
            version: 1,
            signal_intelligence: None,
            outcome_tracker: None,
            specialist_accuracy: None,
            persist_generations: 0,
            last_restore_quality: None,
            pending_trial_skill: None,
            skill_registry: None,
            overflow_guard_history: None,
            frozen_pids: None,
            effectiveness_tracker: None,
            arousal_state: None,
            causal_graph_edges: None,
            medallion_state: None,
            telemetry_medallion_state: None,
            process_baselines: None,
            learnable_params: None,
            nested_learner: None,
            local_consolidator: None,
            unfreeze_decay_tau: None,
            neuro_state: None,
            meta_cognition: None,
            adaptive_intelligence: None,
            last_any_purge_at: None,
            last_cli_purge_at: None,
            companion_graph: None,
            policy_aggregator_mode: None,
            exploration_scheduler: None,
            microexperiment_lab: None,
            decision_ledger: None,
            effect_ledger: None,
            cognitive_runtime: None,
            reflex_matcher: None,
        };
        let mut lp = LearnableParams::default();
        let pre = lp.zone_alpha;
        // Simulate a mutation: bump zone_alpha up.
        lp.zone_alpha = (pre * 1.5).min(0.025);
        // And record the shift in a fresh guard.
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::now();
        guard.record_shift(PolicyShiftKind::ZoneAlpha, pre, now);
        lp.policy_rollback_guard = Some(guard);
        state.learnable_params = Some(lp);
        // Quality below the safety floor — the rollback path should fire.
        state.last_restore_quality = Some(0.20);

        let post_shift_alpha = state.learnable_params.as_ref().unwrap().zone_alpha;
        assert!(
            (post_shift_alpha - pre).abs() > f64::EPSILON,
            "test setup invariant: zone_alpha must have shifted from {pre} \
             but was {post_shift_alpha} — record_shift sanity"
        );

        state.self_improve();

        // After self_improve, zone_alpha must be back at the pre-shift
        // value (modulo validate() clamp, which won't bite — `pre` came
        // from a fresh LearnableParams::default()).
        let restored = state.learnable_params.as_ref().unwrap().zone_alpha;
        assert!(
            (restored - pre).abs() < f64::EPSILON,
            "AUTO-REVERT failed: zone_alpha={restored} expected pre={pre}"
        );
    }

    #[test]
    fn policy_rollback_safe_quality_does_not_trigger() {
        // Quality at or above the safety floor → no plan, even with a
        // recent shift. Rollback is reserved for clearly-bad post-shift
        // outcomes.
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(5_000);
        guard.record_shift(PolicyShiftKind::RlBandUpper, 0.92, now);
        let plan = guard.evaluate(0.50, now + std::time::Duration::from_secs(30));
        assert!(plan.is_none(), "quality ≥ floor must not trigger rollback");
    }

    // ── Approach-3 wire (2026-06-07) — effect_decay → PolicyRollbackGuard ──

    #[test]
    fn decay_eval_below_threshold_does_not_fire() {
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        guard.record_shift(PolicyShiftKind::ZoneAlpha, 0.005, now);
        // 4 < HARD_PROTECTED_DECAY_THRESHOLD (5).
        let plan = guard.evaluate_from_decay(4, now + std::time::Duration::from_secs(30));
        assert!(
            plan.is_none(),
            "below-threshold decay count must not fire rollback"
        );
    }

    #[test]
    fn decay_eval_at_threshold_with_in_window_shift_fires() {
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20_000);
        guard.record_shift(PolicyShiftKind::ZoneAlpha, 0.005, now);
        let plan = guard
            .evaluate_from_decay(
                HARD_PROTECTED_DECAY_THRESHOLD,
                now + std::time::Duration::from_secs(60),
            )
            .expect("at-threshold decay must fire when an in-window shift exists");
        assert_eq!(plan.entries.len(), 1);
        assert!(matches!(plan.entries[0].kind, PolicyShiftKind::ZoneAlpha));
    }

    #[test]
    fn decay_eval_respects_cooldown() {
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(30_000);
        guard.record_shift(PolicyShiftKind::ZoneAlpha, 0.005, now);
        let _first = guard
            .evaluate_from_decay(10, now + std::time::Duration::from_secs(60))
            .expect("first fire ok");
        guard.mark_executed_silent(now + std::time::Duration::from_secs(60));
        // 5 minutes later — still within the 10-minute cooldown.
        guard.record_shift(
            PolicyShiftKind::RlBandUpper,
            0.92,
            now + std::time::Duration::from_secs(180),
        );
        let plan2 = guard.evaluate_from_decay(20, now + std::time::Duration::from_secs(240));
        assert!(
            plan2.is_none(),
            "decay-driven evaluate must respect the 10-min cooldown"
        );
    }

    #[test]
    fn decay_eval_empty_shifts_returns_none() {
        let mut guard = PolicyRollbackGuard::new(0.35);
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(40_000);
        // No recorded shifts: even ≥threshold decay count must not fire.
        let plan = guard.evaluate_from_decay(50, now);
        assert!(
            plan.is_none(),
            "no in-window shifts → nothing to revert, must be None"
        );
    }

    #[test]
    fn poke_via_decay_reverts_zone_alpha_and_bumps_counter() {
        use std::sync::atomic::Ordering;
        let _serialized = ROLLBACK_EXECUTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut lp = LearnableParams::default();
        let pre = lp.zone_alpha;
        lp.zone_alpha = pre + 0.003; // simulate a meta-learn shift up
        let mut guard = PolicyRollbackGuard::new(0.35);
        guard.record_shift(
            PolicyShiftKind::ZoneAlpha,
            pre,
            std::time::SystemTime::now(),
        );
        lp.policy_rollback_guard = Some(guard);

        let pre_counter = crate::engine::lse_counters::LSE_COUNTERS
            .policy_rollback_triggered_by_decay_total
            .load(Ordering::Relaxed);
        let pre_executions = crate::engine::lse_counters::LSE_COUNTERS
            .policy_rollback_executions_total
            .load(Ordering::Relaxed);
        let fired =
            poke_rollback_guard_via_decay(&mut lp, HARD_PROTECTED_DECAY_THRESHOLD, &[1234, 5678]);
        assert!(fired, "poke must fire when threshold met + shift in window");
        assert!(
            (lp.zone_alpha - pre).abs() < f64::EPSILON,
            "zone_alpha must be restored to pre-shift value"
        );
        let post_counter = crate::engine::lse_counters::LSE_COUNTERS
            .policy_rollback_triggered_by_decay_total
            .load(Ordering::Relaxed);
        assert_eq!(
            post_counter,
            pre_counter + 1,
            "decay-driven counter must increment"
        );
        // Critical: the decay path must NOT bump the quality-driven
        // executions counter — operators attribute reverts by source.
        let post_executions = crate::engine::lse_counters::LSE_COUNTERS
            .policy_rollback_executions_total
            .load(Ordering::Relaxed);
        assert_eq!(
            post_executions, pre_executions,
            "decay-driven path must NOT bump policy_rollback_executions_total"
        );
    }

    #[test]
    fn poke_via_decay_no_guard_returns_false() {
        let mut lp = LearnableParams::default();
        assert!(lp.policy_rollback_guard.is_none());
        let fired = poke_rollback_guard_via_decay(&mut lp, 999, &[]);
        assert!(!fired, "missing guard must early-return false");
    }

    #[test]
    fn poke_via_decay_below_threshold_does_not_revert() {
        let mut lp = LearnableParams::default();
        let pre = lp.zone_alpha;
        lp.zone_alpha = pre + 0.003;
        let mut guard = PolicyRollbackGuard::new(0.35);
        guard.record_shift(
            PolicyShiftKind::ZoneAlpha,
            pre,
            std::time::SystemTime::now(),
        );
        lp.policy_rollback_guard = Some(guard);
        let fired = poke_rollback_guard_via_decay(&mut lp, 1, &[]); // 1 < 5
        assert!(!fired);
        assert!(
            (lp.zone_alpha - (pre + 0.003)).abs() < f64::EPSILON,
            "zone_alpha must NOT be reverted below threshold"
        );
    }

    #[test]
    fn apply_rollback_plan_first_seen_per_kind_wins() {
        // Plan with two ZoneAlpha entries: only the first should apply
        // (matches `evaluate_from_decay` most-recent-first ordering).
        let mut lp = LearnableParams::default();
        let plan = RollbackPlan {
            entries: vec![
                RollbackPlanEntry {
                    kind: PolicyShiftKind::ZoneAlpha,
                    pre_value: 0.111,
                },
                RollbackPlanEntry {
                    kind: PolicyShiftKind::ZoneAlpha,
                    pre_value: 0.999,
                },
                RollbackPlanEntry {
                    kind: PolicyShiftKind::RlBandUpper,
                    pre_value: 0.77,
                },
            ],
        };
        let restored = apply_rollback_plan(&mut lp, &plan);
        // Default zone_alpha is 0.005 and validate isn't called here, so
        // the raw assigned value should be 0.111.
        assert!((lp.zone_alpha - 0.111).abs() < f64::EPSILON);
        assert!((lp.rl_pressure_bands[2] - 0.77).abs() < f64::EPSILON);
        assert_eq!(restored.len(), 2);
        assert!(restored.contains(&"zone_alpha"));
        assert!(restored.contains(&"rl_band_upper"));
    }

    #[test]
    fn decision_ledger_recent_and_episodic_survive_learned_state_restart() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        use crate::engine::effectiveness_tracker::EffectivenessTracker;
        use crate::engine::optimization_skills::SkillRegistry;
        use crate::engine::outcome_tracker::OutcomeTracker;
        use crate::engine::predictive_agent::SpecialistAccuracyTracker;
        use crate::engine::signal_intelligence::SignalIntelligence;

        let mut live = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "app-class",
            12,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "applied freeze",
        ));
        let ingested = live.ingest_cycle_events(&mut events);
        assert_eq!(
            ingested.len(),
            1,
            "precondition: ingest one applied episode"
        );
        assert_eq!(
            live.recent().len(),
            1,
            "precondition: recent envelope exists"
        );
        assert_eq!(
            live.episodic().len(),
            1,
            "precondition: episodic envelope exists"
        );
        let expected_id = ingested[0].id;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("learned_state.json");
        let si = SignalIntelligence::new();
        let ot = OutcomeTracker::new();
        let sa = SpecialistAccuracyTracker::new();
        let sr = SkillRegistry::new();
        let et = EffectivenessTracker::new();
        let maint = MaintenanceState::default();

        LearnedState::persist_improved(
            &si,
            &ot,
            &sa,
            &sr,
            &et,
            None,
            None,
            &path,
            0,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &maint,
            LearnedStateSupplement {
                decision_ledger: Some(live.clone()),
                ..LearnedStateSupplement::default()
            },
        );

        let loaded = LearnedState::load(&path).expect("learned-state checkpoint must load");
        let mut cold = DecisionLedger::new();
        cold.seed_high_water(live.high_water());
        if let Some(persisted) = loaded.decision_ledger {
            cold.restore_from(persisted);
        }

        assert_eq!(
            cold.recent().len(),
            1,
            "decision ledger recent envelopes must survive learned-state restart"
        );
        assert_eq!(
            cold.episodic().len(),
            1,
            "decision ledger episodic envelopes must survive learned-state restart"
        );
        assert_eq!(cold.recent()[0].id, expected_id);
        assert_eq!(cold.episodic()[0].id, expected_id);
        assert!(
            cold.high_water() >= live.high_water(),
            "restored ledger must preserve seeded high-water"
        );
    }
}
