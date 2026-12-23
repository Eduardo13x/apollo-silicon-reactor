//! Overflow Guard — aprendizaje adaptativo para prevenir OOM/memory overflows.
//!
//! ## Problema
//! En un MacBook Air M1 de 8 GB, compilar Rust + tener Brave + Claude + Antigravity
//! abiertos puede llevar al sistema al límite en minutos. Apollo actuaba demasiado
//! tarde (threshold 90%) porque no sabía que el sistema ya había colapsado antes.
//!
//! ## Solución
//! 1. **Detección**: cuando ocurre un overflow (presión crítica / kqueue Critical),
//!    registrar qué apps corrían y cuánta presión había.
//! 2. **Thresholds adaptativos**: tras un overflow, Apollo baja sus umbrales de
//!    intervención (actúa al 75% en vez del 85%) y los sube lentamente si no hay
//!    nuevos eventos (1 pp por hora de calma).
//! 3. **Build mode**: si hay procesos de compilación corriendo, Apollo anticipa
//!    el pico de RAM y actúa desde el 65% de presión.
//! 4. **Persistencia**: el historial sobrevive reboots en `/var/lib/apollo/overflow_history.json`.
//! 5. **RL tuning (Phase 4)**: Q-learning agent adjusts thresholds online based on
//!    observed stability vs. overflow events.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::engine::rl_threshold::{RlState, RlThresholdAgent};
use crate::engine::workload_classifier::WorkloadMode;

// ── Thresholds ────────────────────────────────────────────────────────────────

pub const BASE_BG_PRESSURE: f64 = 0.65;
pub const BASE_CRITICAL_PRESSURE: f64 = 0.73;
pub const BASE_EXTREME_PRESSURE: f64 = 0.78;

/// The widest downward excursion the threshold machinery is allowed to make,
/// and therefore the distance between each base and its floor.
///
/// It is the sum of the two caps that already exist upstream: `applied_offset`
/// clamps the compound offset at `-0.15`, and `thresholds_with_d_term` adds a
/// PID derivative term capped at `-0.05`. Deriving the floors from those caps
/// means a floor can never silently void a clamp that already ran.
///
/// 2026-08-23: the floors were previously written as literals *equal to their
/// bases* (`BG_PRESSURE_FLOOR = 0.65`). Because `compute_dynamic_offset` emits
/// only non-positive terms, `(BASE + offset).max(FLOOR)` discarded every
/// tightening the guard computed — the overflow decay, the Build `-0.08` and
/// the D-term alike — while `overflow_threshold_offset_pp` kept reporting the
/// offset as applied. `rl_threshold.rs` had already documented the symptom
/// (see `compound_at_floor`, which suppresses the RL reward for a `Lower5pp`
/// "the overflow_guard clamps away") without reaching the cause, and declares
/// the intended absolute floor as `RL_ABSOLUTE_FLOOR = 0.45` — which is
/// exactly `BASE_BG_PRESSURE - MAX_THRESHOLD_TIGHTENING`. The two modules had
/// disagreed by 20 percentage points about the same floor.
///
/// This widens no clamp. It makes the existing clamps effective.
pub const MAX_THRESHOLD_TIGHTENING: f64 = 0.20;

pub const BG_PRESSURE_FLOOR: f64 = BASE_BG_PRESSURE - MAX_THRESHOLD_TIGHTENING;
pub const CRITICAL_PRESSURE_FLOOR: f64 = BASE_CRITICAL_PRESSURE - MAX_THRESHOLD_TIGHTENING;
pub const EXTREME_PRESSURE_FLOOR: f64 = BASE_EXTREME_PRESSURE - MAX_THRESHOLD_TIGHTENING;

/// Umbrales de presión de memoria que usa el sistema de decisión.
#[derive(Debug, Clone, Copy)]
pub struct OverflowThresholds {
    /// Por encima de este valor → BackgroundPressure (throttle moderado).
    pub bg_pressure: f64,
    /// Por encima de este valor → ThermalConstrained + extreme freeze eligible.
    pub critical_pressure: f64,
    /// Por encima de este valor → extreme freeze activo (la vieja 0.90 fija).
    pub extreme_pressure: f64,
    /// Workload mode: determines threshold bonus (Phase 3).
    pub workload_mode: WorkloadMode,
}

impl Default for OverflowThresholds {
    fn default() -> Self {
        Self {
            bg_pressure: BASE_BG_PRESSURE,
            critical_pressure: BASE_CRITICAL_PRESSURE,
            extreme_pressure: BASE_EXTREME_PRESSURE,
            workload_mode: WorkloadMode::Idle,
        }
    }
}

impl OverflowThresholds {
    /// RSI nucleus may tighten bands, never loosen them. Floors still hold.
    pub fn apply_rsi_core_tighten(&mut self) {
        self.tighten(crate::engine::shadow_signals::rsi_threshold_tighten());
    }

    /// All additive predictors share the same remaining headroom. A later
    /// adjustment cannot exceed a floor already reached by another model.
    pub fn tighten(&mut self, tighten: f64) {
        if !tighten.is_finite() || tighten <= 0.0 {
            return;
        }
        self.bg_pressure = (self.bg_pressure - tighten).max(BG_PRESSURE_FLOOR);
        self.critical_pressure = (self.critical_pressure - tighten).max(CRITICAL_PRESSURE_FLOOR);
        self.extreme_pressure = (self.extreme_pressure - tighten).max(EXTREME_PRESSURE_FLOOR);
    }
}

// ── Historial persistido ──────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct OverflowEvent {
    /// Unix timestamp (segundos) del evento.
    pub timestamp_secs: u64,
    /// Presión de memoria en el momento del overflow.
    pub memory_pressure: f64,
    /// Swap delta en bytes/s.
    pub swap_delta_bps: f64,
    /// Top N nombres de proceso más pesados en ese momento.
    pub heavy_apps: Vec<String>,
    /// Cómo fue detectado el overflow.
    pub cause: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct OverflowHistory {
    /// Últimos eventos (máximo 20).
    pub events: Vec<OverflowEvent>,
    /// Ajuste acumulado al threshold (negativo = más conservador).
    /// Rango: [-0.20, 0.0]. Cada overflow resta 0.05; cada hora sin overflow suma 0.01.
    pub threshold_offset: f64,
    /// Cuántos overflows en total (contador de vida).
    pub total_overflows: u64,
}

// ── Guard ─────────────────────────────────────────────────────────────────────

/// Detector y aprendiz de overflows. Cargado al arrancar el daemon, persistido
/// tras cada evento relevante.
pub struct OverflowGuard {
    pub history: OverflowHistory,
    path: PathBuf,
    last_decay_check: Instant,
    /// Evitar registrar múltiples eventos del mismo overflow en rápida sucesión.
    last_event_at: Option<Instant>,
    overflow_this_cycle: bool,
    /// Q-learning RL agent for adaptive threshold tuning (Phase 4).
    pub rl_agent: Option<RlThresholdAgent>,
    /// Device-level offset: shifts base thresholds down on memory-constrained devices.
    /// -0.05 for ≤8 GB, 0.0 for ≤16 GB, +0.05 for >16 GB.
    device_offset: f64,
    /// Memoized offset: (computed_at, value). 30s TTL.
    /// INVALIDATION RULE: cleared (set to None) whenever a new overflow event is
    /// recorded (see `record_event` — `self.history.events.push`). [Lampson 1983]
    /// hint: cache stable answers, invalidate on dependency change. Aging beyond
    /// 30s already triggers recompute organically; explicit invalidation handles
    /// sudden OOM ramps (NLM "Optimization Blindness" caveat).
    cached_offset: std::cell::Cell<Option<(Instant, f64)>>,
}

/// Herramientas de compilación que causan picos de RAM.
/// "stable" es el wrapper del Rust toolchain que rustup antepone a rustc/cargo —
/// aparece como proceso padre durante compilación y consume RAM proporcional.
pub const BUILD_TOOLS: &[&str] = &[
    "rustc", "cargo", "swift", "clang", "make", "gcc", "ld", "link", "stable",
];

/// Match a process name against build tool patterns.
///
/// Short patterns (≤4 chars) use exact matching to prevent false positives:
/// - `"ld"` should match the linker (`ld`) but NOT `triald`, `linkd`,
///   `IOUserBluetoothSerialDriver`, etc.
/// - `"link"` should match the Windows linker stub but NOT `linkd`,
///   `contentlinkingd`, etc.
///
/// Longer patterns use `contains()` as before (e.g. `"rustc"` in `"rustc-1.77"`).
fn build_tool_exact_set() -> &'static std::collections::HashSet<&'static str> {
    static SET: std::sync::OnceLock<std::collections::HashSet<&'static str>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| {
        BUILD_TOOLS
            .iter()
            .copied()
            .filter(|t| t.len() <= 4)
            .collect()
    })
}

fn build_tool_long_ac() -> &'static aho_corasick::AhoCorasick {
    static AC: std::sync::OnceLock<aho_corasick::AhoCorasick> = std::sync::OnceLock::new();
    AC.get_or_init(|| {
        let long: Vec<&'static str> = BUILD_TOOLS
            .iter()
            .copied()
            .filter(|t| t.len() > 4)
            .collect();
        aho_corasick::AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .build(long)
            .expect("build_tools long AC")
    })
}

pub fn is_build_tool_name(name: &str) -> bool {
    // Short patterns (≤4 chars) require exact match (preserves 5675527: prevents
    // "ld" matching "triald", "linkd", "IOUserBluetoothSerialDriver").
    // Long patterns use AC w/ ascii_case_insensitive (replaces per-call to_lowercase).
    let lower = name.to_ascii_lowercase();
    if build_tool_exact_set().contains(lower.as_str()) {
        return true;
    }
    build_tool_long_ac().is_match(name)
}

/// Read total RAM without spawning a sysctl process during initialization.
/// Falls back to 8.0 GB if the query fails (conservative default for M1 Air).
fn query_ram_gb() -> f64 {
    super::sysctl_direct::read_u64("hw.memsize")
        .filter(|bytes| *bytes > 0)
        .map(ram_gib_from_bytes)
        .unwrap_or(8.0)
}

/// `hw.memsize` is a power-of-two byte count, so this must be a binary
/// conversion. Dividing by 1e9 reported 8 GiB as 8.59 and 16 GiB as 17.18,
/// pushing every real Apple Silicon capacity one bucket too high in
/// [`device_threshold_offset`]: the 8 GiB machines lost their `-0.03` and the
/// 16 GiB machines gained a `+0.05` meant for larger hosts. Fixed 2026-08-23.
///
/// Split out of `query_ram_gb` so the conversion is testable without a sysctl.
pub fn ram_gib_from_bytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// Compute a device-level threshold offset based on total RAM.
/// Memory-constrained devices (≤8 GB) get -0.03 (act slightly sooner).
/// Previous -0.05 was too aggressive: combined with other offsets it
/// pushed thresholds low enough to trigger false positives on M1 8GB.
/// Mid-range (≤16 GB) get 0.0 (no change).
/// Large-memory devices (>16 GB) get +0.05 (more headroom).
pub fn device_threshold_offset(ram_gb: f64) -> f64 {
    if ram_gb <= 8.0 {
        -0.03
    } else if ram_gb <= 16.0 {
        0.0
    } else {
        0.05
    }
}

impl OverflowGuard {
    pub fn begin_cycle(&mut self) {
        self.overflow_this_cycle = false;
    }

    pub fn overflow_this_cycle(&self) -> bool {
        self.overflow_this_cycle
    }

    /// Carga el historial desde disco, o crea uno vacío si no existe.
    /// If `rl_path` is provided, also loads the RL threshold agent from that path.
    pub fn load_or_default(path: &Path, rl_path: Option<&Path>) -> Self {
        let history = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let rl_agent = rl_path.map(RlThresholdAgent::load_or_default);
        let device_offset = device_threshold_offset(query_ram_gb());
        Self {
            history,
            path: path.to_path_buf(),
            last_decay_check: Instant::now(),
            last_event_at: None,
            overflow_this_cycle: false,
            rl_agent,
            device_offset,
            cached_offset: std::cell::Cell::new(None),
        }
    }

    /// Registra un evento de overflow. Llama esto cuando:
    /// - kqueue dispara VmPressureLevel::Critical o SuddenTerminate
    /// - survival_mode se activa
    /// - presión RAM > 0.92 sostenida
    ///
    /// `compressor_pressure` is the raw compressor ratio (0.0-1.0) for RL state.
    #[allow(clippy::too_many_arguments)]
    pub fn record_event(
        &mut self,
        memory_pressure: f64,
        swap_delta_bps: f64,
        heavy_apps: &[String],
        cause: &str,
        compressor_pressure: f64,
        pressure_bands: &[f64; 3],
        compressor_bands: &[f64; 2],
    ) {
        // A repeated signal still precludes a calm tick. Event history and
        // neural feedback have different lifetimes.
        let first_signal = !std::mem::replace(&mut self.overflow_this_cycle, true);
        // B3 fix (round-3): reduce dedup window 60s → 8s so bursts of overflow
        // events (e.g. rapid compressor thrashing during a memory storm) each
        // get registered. Previously, 60s dedup collapsed a burst to a single
        // event, leaving the RL agent + dynamic offset with no signal.
        if let Some(last) = self.last_event_at {
            if last.elapsed() < Duration::from_secs(8) {
                return;
            }
        }
        self.last_event_at = Some(Instant::now());

        let timestamp_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let event = OverflowEvent {
            timestamp_secs,
            memory_pressure,
            swap_delta_bps,
            heavy_apps: heavy_apps.iter().take(10).cloned().collect(),
            cause: cause.to_string(),
        };

        self.history.events.push(event);
        if self.history.events.len() > 20 {
            self.history.events.remove(0);
        }
        // INVALIDATE: new event → next compute_dynamic_offset must recompute
        // immediately, not honor up-to-30s stale memoized value.
        self.cached_offset.set(None);
        self.history.total_overflows = self.history.total_overflows.saturating_add(1);

        // Bajar threshold: cada overflow resta 5%, piso en -20%.
        self.history.threshold_offset = (self.history.threshold_offset - 0.05).max(-0.20);

        eprintln!(
            "overflow-guard: evento #{} — presión={:.0}% swap={:.0}KB/s offset={:+.0}%pp apps=[{}]",
            self.history.total_overflows,
            memory_pressure * 100.0,
            swap_delta_bps / 1024.0,
            self.history.threshold_offset * 100.0,
            heavy_apps
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );

        // RL agent: tick with overflow=true using adaptive bands.
        let overflows_1h = self.recent_overflow_count_hours(1);
        // BUG-D fix: compute dynamic offset BEFORE the mutable borrow of rl_agent
        // to satisfy the borrow checker (compute_dynamic_offset takes &self).
        let dynamic_off_for_rl = self.compute_dynamic_offset();
        let device_offset_snap = self.device_offset;
        if let Some(rl) = self.rl_agent.as_mut().filter(|_| first_signal) {
            let rl_state = RlState::from_metrics_with_bands(
                memory_pressure,
                compressor_pressure,
                overflows_1h,
                pressure_bands,
                compressor_bands,
            );
            // Compound = dynamic_offset + rl_adjustment + device_offset.
            // When at the hard floor (-0.15), Lower5pp has no real effect.
            let compound = dynamic_off_for_rl + rl.current_adjustment + device_offset_snap;
            rl.compound_at_floor = compound <= -0.15 + 0.005;
            rl.tick(rl_state, true);
            rl.persist();
        }

        self.persist();
    }

    /// Cómputo dinámico del offset de threshold, ponderado exponencialmente
    /// por la antigüedad de cada evento (half-life = 8 horas).
    ///
    /// Cada evento contribuye `-0.05 * 2^(-age_h / 8)` al offset.
    /// Efectos: un evento de hace 8h aporta -0.025; de hace 24h, -0.006;
    /// de hace 48h, < -0.001. Así el offset se recupera naturalmente
    /// sin necesitar un tick de decay — la calma ya es su propia recompensa.
    pub fn compute_dynamic_offset(&self) -> f64 {
        // 30s TTL memoize. Interior mutability via Cell — `&self` signature
        // preserved (BUG-D fix at line 246 relies on this).
        if let Some((ts, v)) = self.cached_offset.get() {
            if ts.elapsed() < Duration::from_secs(30) {
                return v;
            }
        }
        let v = self.compute_dynamic_offset_uncached();
        self.cached_offset.set(Some((Instant::now(), v)));
        v
    }

    fn compute_dynamic_offset_uncached(&self) -> f64 {
        let now_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let raw: f64 = self
            .history
            .events
            .iter()
            .map(|e| {
                let age_h = now_secs.saturating_sub(e.timestamp_secs) as f64 / 3600.0;
                -0.05 * (2.0_f64).powf(-age_h / 8.0)
            })
            .sum();

        raw.max(-0.20)
    }

    /// Mantiene `history.threshold_offset` sincronizado con el offset dinámico.
    /// Llamar una vez por ciclo para que las métricas sean precisas.
    ///
    /// `memory_pressure` and `compressor_pressure` feed the RL agent state
    /// so it can select thresholds from current observations without causal credit.
    pub fn tick_decay(
        &mut self,
        memory_pressure: f64,
        compressor_pressure: f64,
        pressure_bands: &[f64; 3],
        compressor_bands: &[f64; 2],
    ) {
        // record_event already performed any eligible RL step. Keep the
        // decay below, but never apply a second, contradictory calm step.
        // Use adaptive bands from LearnableParams so Q-table state
        // discretization stays aligned with auto-tuned boundaries.
        if !self.overflow_this_cycle && self.rl_agent.is_some() {
            let overflows_1h = self.recent_overflow_count_hours(1);
            let dynamic_off_for_rl = self.compute_dynamic_offset();
            let device_offset_snap = self.device_offset;
            let rl_state = RlState::from_metrics_with_bands(
                memory_pressure,
                compressor_pressure,
                overflows_1h,
                pressure_bands,
                compressor_bands,
            );
            // Inform the RL agent whether the compound offset is already at the
            // hard floor (-0.15) so it can suppress Lower5pp rewards that have
            // no real effect (overflow_guard clamps them away anyway).
            if let Some(rl) = &mut self.rl_agent {
                let compound = dynamic_off_for_rl + rl.current_adjustment + device_offset_snap;
                rl.compound_at_floor = compound <= -0.15 + 0.005;
                rl.tick(rl_state, false);
                if rl.total_ticks() % 50 == 0 {
                    rl.persist();
                }
            }
        }

        if self.last_decay_check.elapsed() < Duration::from_secs(600) {
            return;
        }
        self.last_decay_check = Instant::now();

        let dynamic = self.compute_dynamic_offset();
        let prev = self.history.threshold_offset;

        if (dynamic - prev).abs() > 0.005 {
            self.history.threshold_offset = dynamic;
            eprintln!(
                "overflow-guard: offset dinámico {:.0}%pp → {:.0}%pp ({} eventos)",
                prev * 100.0,
                dynamic * 100.0,
                self.history.events.len(),
            );
            self.persist();
        }
    }

    /// Calcula los thresholds adaptativos para este ciclo.
    ///
    /// `workload_mode` comes from the nearest-centroid classifier (Phase 3).
    /// Each mode applies a different threshold bonus via `WorkloadMode::threshold_bonus()`.
    pub fn thresholds(&self, workload_mode: WorkloadMode) -> OverflowThresholds {
        let total_offset = self.applied_offset(workload_mode);

        let mut thresholds = OverflowThresholds {
            bg_pressure: (BASE_BG_PRESSURE + total_offset).max(BG_PRESSURE_FLOOR),
            critical_pressure: (BASE_CRITICAL_PRESSURE + total_offset).max(CRITICAL_PRESSURE_FLOOR),
            extreme_pressure: (BASE_EXTREME_PRESSURE + total_offset).max(EXTREME_PRESSURE_FLOOR),
            workload_mode,
        };
        thresholds.apply_rsi_core_tighten();
        thresholds
    }

    /// Same as [`thresholds`] but adds a PID derivative term so thresholds
    /// tighten when pressure is rising fast, not only when levels are high.
    ///
    /// `d_offset = -(velocity * kd).clamp(0, 0.05)`; kd=0.30 so 0.17/tick
    /// velocity produces the maximum 0.05 offset (≈5 pp tighter threshold).
    ///
    /// [Hellerstein 2004] §9 — PID operating-regime control.
    pub fn thresholds_with_d_term(
        &self,
        workload_mode: WorkloadMode,
        pressure_velocity: f64,
    ) -> OverflowThresholds {
        const KD: f64 = 0.30;
        const MAX_D_OFFSET: f64 = 0.05;
        let mut thresholds = self.thresholds(workload_mode);
        thresholds.tighten((pressure_velocity.max(0.0) * KD).min(MAX_D_OFFSET));
        thresholds
    }

    /// The compound offset actually applied to thresholds this cycle.
    ///
    /// B6 fix (round-3): single source of truth for reporting. Metric
    /// `overflow_threshold_offset_pp` previously read only the dynamic
    /// component (`compute_dynamic_offset`) and so could show "recovered"
    /// while the live threshold was still pinned at the floor due to the
    /// RL + device + workload contributions.  Callers that report to the
    /// operator must use this value.
    pub fn applied_offset(&self, workload_mode: WorkloadMode) -> f64 {
        let off = self.compute_dynamic_offset();
        let workload_bonus = workload_mode.threshold_bonus();
        let rl_adj = self
            .rl_agent
            .as_ref()
            .map(|r| r.current_adjustment)
            .unwrap_or(0.0);
        (off + workload_bonus + rl_adj + self.device_offset).max(-0.15)
    }

    /// ¿Hay herramientas de compilación corriendo activamente?
    pub fn detect_build_mode(proc_names: &[&str]) -> bool {
        let count = proc_names.iter().filter(|n| is_build_tool_name(n)).count();
        count >= 2
    }

    /// How many overflow events are retained right now.
    ///
    /// Bounded at 20 by `record_event`, which drops the oldest after each
    /// push — a ring buffer, the same shape as `causal_graph.external_events`.
    ///
    /// The doc this replaces claimed the opposite, and so did the message of
    /// the commit that introduced this method: that the history grew without
    /// a prune, citing 692 total events against 20 in the last 7 days. The
    /// 692 is `total_overflows`, a persisted counter; the events themselves
    /// never exceed 20. The audit missed the cap because it grepped for
    /// `truncate` / `retain` / `pop_front`, and the cap is spelled
    /// `remove(0)` — the identical miss that had already produced a false
    /// positive on `causal_graph` earlier the same day.
    ///
    /// Kept because the number is still worth publishing: it makes the cap
    /// observable, so a regression that removes it shows up as growth instead
    /// of hiding. `compute_dynamic_offset_uncached` walks all of them,
    /// memoized 30 s, and that walk is bounded only because this is.
    pub fn retained_event_count(&self) -> usize {
        self.history.events.len()
    }

    /// Número de overflows en los últimos N días.
    pub fn recent_overflow_count(&self, days: u64) -> usize {
        let cutoff = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(days * 86400);
        self.history
            .events
            .iter()
            .filter(|e| e.timestamp_secs >= cutoff)
            .count()
    }

    /// Número de overflows en las últimas N horas.
    pub fn recent_overflow_count_hours(&self, hours: u64) -> usize {
        let cutoff = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(hours * 3600);
        self.history
            .events
            .iter()
            .filter(|e| e.timestamp_secs >= cutoff)
            .count()
    }

    fn persist(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.history) {
            let _ = std::fs::write(&self.path, json);
        }
    }

    /// Export the overflow history for unified persistence (LearnedState).
    /// The returned value is a clone of the internal history struct.
    pub fn export_history(&self) -> OverflowHistory {
        self.history.clone()
    }

    /// Import overflow history from unified persistence (LearnedState).
    /// Replaces the in-memory history; the path-based fallback file is not touched.
    /// Called at startup before the guard begins observing new events.
    pub fn import_history(&mut self, history: OverflowHistory) {
        self.history = history;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_guard_with_events(event_ages_hours: &[f64]) -> OverflowGuard {
        let now_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut history = OverflowHistory::default();
        for &age_h in event_ages_hours {
            let ts = now_secs.saturating_sub((age_h * 3600.0) as u64);
            history.events.push(OverflowEvent {
                timestamp_secs: ts,
                memory_pressure: 0.90,
                swap_delta_bps: 0.0,
                heavy_apps: vec![],
                cause: "test".to_string(),
            });
        }
        history.threshold_offset = -0.20;
        OverflowGuard {
            history,
            path: PathBuf::from("/tmp/test_overflow.json"),
            last_decay_check: Instant::now(),
            last_event_at: None,
            overflow_this_cycle: false,
            rl_agent: None,
            device_offset: 0.0,
            cached_offset: std::cell::Cell::new(None),
        }
    }

    fn make_guard_with_device_offset(offset: f64) -> OverflowGuard {
        OverflowGuard {
            history: OverflowHistory::default(),
            path: PathBuf::from("/tmp/test_overflow_device.json"),
            last_decay_check: Instant::now(),
            last_event_at: None,
            overflow_this_cycle: false,
            rl_agent: None,
            device_offset: offset,
            cached_offset: std::cell::Cell::new(None),
        }
    }

    #[test]
    fn current_overflow_signal_is_not_lifetime_history_or_a_second_rl_step() {
        let mut guard = make_guard_with_device_offset(0.0);
        let directory = tempfile::tempdir().unwrap();
        guard.path = directory.path().join("history.json");
        guard.rl_agent = Some(RlThresholdAgent::load_or_default(
            &directory.path().join("rl.json"),
        ));
        guard.history.total_overflows = u64::MAX;
        guard.begin_cycle();
        assert!(!guard.overflow_this_cycle());
        let p = [0.50, 0.80, 0.92];
        let c = [0.30, 0.60];
        guard.record_event(0.99, 0.0, &[], "test", 0.40, &p, &c);
        assert!(guard.overflow_this_cycle());
        assert_eq!(guard.history.total_overflows, u64::MAX);
        let ticks = guard.rl_agent.as_ref().unwrap().total_ticks();
        guard.last_event_at = None; // Simulate a long cycle spanning event dedup.
        guard.record_event(0.99, 0.0, &[], "test", 0.40, &p, &c);
        guard.tick_decay(0.99, 0.4, &p, &c);
        assert_eq!(guard.rl_agent.as_ref().unwrap().total_ticks(), ticks);
        guard.begin_cycle();
        assert!(!guard.overflow_this_cycle());
        guard.tick_decay(0.35, 0.4, &p, &c);
        assert_eq!(guard.rl_agent.as_ref().unwrap().total_ticks(), ticks + 1);
    }

    #[test]
    fn dynamic_offset_zero_with_no_events() {
        let guard = make_guard_with_events(&[]);
        assert_eq!(guard.compute_dynamic_offset(), 0.0);
    }

    #[test]
    fn dynamic_offset_decays_with_age() {
        let guard_fresh = make_guard_with_events(&[0.0]);
        let guard_old = make_guard_with_events(&[8.0]);

        let offset_fresh = guard_fresh.compute_dynamic_offset();
        let offset_old = guard_old.compute_dynamic_offset();

        assert!(
            offset_fresh < -0.04,
            "evento reciente debe tener offset alto: {offset_fresh}"
        );
        assert!(
            offset_old > -0.03,
            "evento de 8h debe tener offset reducido: {offset_old}"
        );
        assert!(
            offset_old > offset_fresh,
            "evento más viejo debe tener menor impacto"
        );
    }

    #[test]
    fn dynamic_offset_recovers_after_24h_calm() {
        let ages: Vec<f64> = (24..=168).step_by(8).map(|h| h as f64).collect();
        let guard = make_guard_with_events(&ages);
        let offset = guard.compute_dynamic_offset();
        assert!(
            offset > -0.10,
            "20 eventos de 24h+ no deben mantener offset al piso: {offset}"
        );
    }

    #[test]
    fn dynamic_offset_capped_at_floor() {
        let guard = make_guard_with_events(&[0.1, 0.2, 0.3, 0.4, 0.5]);
        let offset = guard.compute_dynamic_offset();
        assert!(
            offset >= -0.20,
            "offset nunca debe bajar del piso -20pp: {offset}"
        );
    }

    #[test]
    fn thresholds_recover_when_events_age() {
        let ages: Vec<f64> = (24..=168).step_by(8).map(|h| h as f64).collect();
        let guard = make_guard_with_events(&ages);
        let t = guard.thresholds(WorkloadMode::Idle);
        assert!(
            t.bg_pressure > BASE_BG_PRESSURE,
            "bg_pressure debe haberse recuperado: {}",
            t.bg_pressure
        );
        // Idle mode adds +0.03 bonus, so ceiling is base + 0.03.
        assert!(
            t.bg_pressure <= BASE_BG_PRESSURE + 0.03,
            "no puede superar el default + idle bonus: {}",
            t.bg_pressure
        );
    }

    #[test]
    fn device_offset_8gb_lowers_thresholds() {
        let guard_8gb = make_guard_with_device_offset(-0.03);
        let guard_base = make_guard_with_device_offset(0.0);
        let t_8gb = guard_8gb.thresholds(WorkloadMode::Idle);
        let t_base = guard_base.thresholds(WorkloadMode::Idle);
        assert!(
            t_8gb.bg_pressure < t_base.bg_pressure,
            "8 GB device should have lower bg_pressure threshold: {} vs {}",
            t_8gb.bg_pressure,
            t_base.bg_pressure
        );
        assert!(
            (t_base.bg_pressure - t_8gb.bg_pressure - 0.03).abs() < 1e-9,
            "offset should be exactly -0.03pp: diff={}",
            t_base.bg_pressure - t_8gb.bg_pressure
        );
    }

    #[test]
    fn device_offset_32gb_raises_thresholds() {
        let guard_32gb = make_guard_with_device_offset(0.05);
        let guard_base = make_guard_with_device_offset(0.0);
        let t_32gb = guard_32gb.thresholds(WorkloadMode::Idle);
        let t_base = guard_base.thresholds(WorkloadMode::Idle);
        assert!(
            t_32gb.bg_pressure > t_base.bg_pressure,
            "32 GB device should have higher bg_pressure threshold: {} vs {}",
            t_32gb.bg_pressure,
            t_base.bg_pressure
        );
        assert!(
            (t_32gb.bg_pressure - t_base.bg_pressure - 0.05).abs() < 1e-9,
            "offset should be exactly +0.05pp"
        );
    }

    #[test]
    fn device_threshold_offset_buckets() {
        assert!(
            (device_threshold_offset(8.0) - (-0.03)).abs() < 1e-9,
            "8 GB exactly -> -0.03"
        );
        assert!(
            (device_threshold_offset(7.9) - (-0.03)).abs() < 1e-9,
            "< 8 GB -> -0.03"
        );
        assert!(
            (device_threshold_offset(16.0) - 0.0).abs() < 1e-9,
            "16 GB exactly -> 0.0"
        );
        assert!(
            (device_threshold_offset(12.0) - 0.0).abs() < 1e-9,
            "12 GB -> 0.0"
        );
        assert!(
            (device_threshold_offset(32.0) - 0.05).abs() < 1e-9,
            "32 GB -> +0.05"
        );
        assert!(
            (device_threshold_offset(16.1) - 0.05).abs() < 1e-9,
            "> 16 GB -> +0.05"
        );
    }

    /// `record_event` caps the history with `remove(0)` after each push. That
    /// spelling is why the audit missed it, so pin it here: an unbounded
    /// history would make `compute_dynamic_offset_uncached` walk a growing
    /// vector on a 30 s cadence forever.
    #[test]
    fn the_event_history_is_a_ring_buffer_not_a_log() {
        let mut guard = make_guard_with_device_offset(0.0);
        for i in 0..60 {
            guard.last_event_at = None; // bypass the 8s dedup window
            guard.record_event(
                0.9,
                0.0,
                &[format!("app{i}")],
                "test",
                0.5,
                &[0.3, 0.5, 0.7],
                &[0.3, 0.6],
            );
        }
        assert_eq!(
            guard.retained_event_count(),
            20,
            "60 recorded events must leave 20 retained, not 60"
        );
        assert_eq!(
            guard.history.total_overflows, 60,
            "the counter stays monotonic even though the history does not"
        );
    }

    /// The seam that was missing. `rl_threshold` declares the intended
    /// absolute floor and tests its own arithmetic locally; `overflow_guard`
    /// computes the threshold that production actually uses. Nothing tied the
    /// two together, so they drifted 20 percentage points apart and neither
    /// module's tests could see it.
    /// The retained count has to track what is actually held, or publishing
    /// it is worse than not publishing it.
    #[test]
    fn the_retained_count_reflects_what_is_held() {
        let empty = make_guard_with_device_offset(0.0);
        assert_eq!(empty.retained_event_count(), 0);

        let ages: Vec<f64> = (0..7).map(|i| i as f64 * 24.0).collect();
        let aged = make_guard_with_events(&ages);
        assert_eq!(
            aged.retained_event_count(),
            7,
            "events outside the 7-day window are still retained while under the cap"
        );
        assert!(
            aged.recent_overflow_count(7) <= aged.retained_event_count(),
            "the windowed count can never exceed what is retained"
        );
    }

    #[test]
    fn derivative_integral_and_seasonal_tightening_share_the_same_absolute_floors() {
        let guard = make_guard_with_device_offset(-0.03);
        let mut thresholds = guard.thresholds_with_d_term(WorkloadMode::Build, 0.20);
        thresholds.tighten(0.05);
        thresholds.tighten(0.06);
        for adjustment in [0.01, 0.05, -1.0, f64::NAN, f64::INFINITY] {
            thresholds.tighten(adjustment);
            assert_eq!(thresholds.bg_pressure, BG_PRESSURE_FLOOR);
            assert_eq!(thresholds.critical_pressure, CRITICAL_PRESSURE_FLOOR);
            assert_eq!(thresholds.extreme_pressure, EXTREME_PRESSURE_FLOOR);
        }
        let mut fresh = OverflowThresholds::default();
        let before = fresh.bg_pressure;
        fresh.tighten(f64::NAN);
        fresh.tighten(f64::INFINITY);
        fresh.tighten(-0.03);
        assert_eq!(fresh.bg_pressure, before);
        fresh.tighten(0.02);
        assert_eq!(fresh.bg_pressure, before - 0.02);
    }

    #[test]
    fn the_guard_floor_is_the_floor_the_rl_agent_was_promised() {
        use crate::engine::rl_threshold::RL_ABSOLUTE_FLOOR;
        assert!(
            (BG_PRESSURE_FLOOR - RL_ABSOLUTE_FLOOR).abs() < 1e-9,
            "overflow_guard floors bg_pressure at {BG_PRESSURE_FLOOR}, \
             rl_threshold promises {RL_ABSOLUTE_FLOOR}"
        );
    }

    /// Repairing the floor must not change what a *positive* offset does.
    /// A machine with headroom should still be allowed to relax.
    #[test]
    fn a_positive_offset_is_unchanged_by_the_repair() {
        let guard = make_guard_with_device_offset(0.05);
        let t = guard.thresholds(WorkloadMode::Idle);
        assert!(
            (t.bg_pressure - (BASE_BG_PRESSURE + 0.08)).abs() < 1e-9,
            "device +0.05 and idle +0.03 must still add to +0.08: {}",
            t.bg_pressure
        );
    }

    /// The floor still has to be a floor.
    #[test]
    fn the_floor_still_bounds_a_runaway_tightening() {
        let ages: Vec<f64> = (0..40).map(|i| i as f64 * 0.1).collect();
        let mut guard = make_guard_with_events(&ages);
        guard.device_offset = device_threshold_offset(8.0);
        let t = guard.thresholds_with_d_term(WorkloadMode::Build, 10.0);
        assert!(
            t.bg_pressure >= BG_PRESSURE_FLOOR - 1e-9,
            "bg_pressure {} broke the floor {BG_PRESSURE_FLOOR}",
            t.bg_pressure
        );
        assert!(
            t.critical_pressure >= CRITICAL_PRESSURE_FLOOR - 1e-9
                && t.extreme_pressure >= EXTREME_PRESSURE_FLOOR - 1e-9,
            "critical/extreme broke their floors: {} {}",
            t.critical_pressure,
            t.extreme_pressure
        );
    }

    /// `hw.memsize` is a power-of-two byte count. Every Apple Silicon Mac
    /// reports 8/16/24/32 GiB exactly, so the bucket boundaries in
    /// `device_threshold_offset` — written as 8 and 16 — must be reached by
    /// the machines that actually have 8 and 16 GiB of RAM.
    #[test]
    fn ram_buckets_land_on_real_apple_silicon_capacities() {
        let gib = |n: u64| n * 1024 * 1024 * 1024;
        for (name, bytes, expected) in [
            ("8 GiB", gib(8), -0.03),
            ("16 GiB", gib(16), 0.0),
            ("32 GiB", gib(32), 0.05),
        ] {
            let as_gib = ram_gib_from_bytes(bytes);
            let got = device_threshold_offset(as_gib);
            eprintln!("{name}: hw.memsize={bytes} -> ram_gib_from_bytes()={as_gib:.2} -> offset={got:+.2} (want {expected:+.2})");
            assert!(
                (got - expected).abs() < 1e-9,
                "{name} must get {expected:+.2}, got {got:+.2}"
            );
        }
    }

    /// The host that actually runs this daemon: 16 GiB (device_offset 0.0),
    /// building (workload bonus -0.08), with a long overflow history driving
    /// the decay term to its -0.20 limit. `applied_offset` reports the
    /// compound tightening; `thresholds` is where it is supposed to land.
    #[test]
    fn adaptive_tightening_survives_the_floor_on_a_16gib_host() {
        let ages: Vec<f64> = (0..12).map(|i| i as f64).collect();
        let mut guard = make_guard_with_events(&ages);
        guard.device_offset = device_threshold_offset(16.0);

        let offset = guard.applied_offset(WorkloadMode::Build);
        let t = guard.thresholds(WorkloadMode::Build);
        let d = guard.thresholds_with_d_term(WorkloadMode::Build, 0.20);

        eprintln!(
            "applied_offset={offset:.4}  bg={:.4}  critical={:.4}  bg_with_d_term={:.4}",
            t.bg_pressure, t.critical_pressure, d.bg_pressure
        );

        assert!(
            offset < -0.10,
            "the guard computed a real tightening: {offset}"
        );
        assert!(
            t.bg_pressure < BASE_BG_PRESSURE,
            "a -{:.2} offset must lower bg_pressure below {BASE_BG_PRESSURE}, got {}",
            offset.abs(),
            t.bg_pressure
        );
        assert!(
            d.bg_pressure < t.bg_pressure,
            "rising pressure must tighten further: {} vs {}",
            d.bg_pressure,
            t.bg_pressure
        );
    }

    #[test]
    fn d_term_zero_velocity_matches_base_thresholds() {
        let guard = make_guard_with_device_offset(0.0);
        let base = guard.thresholds(WorkloadMode::Idle);
        let d = guard.thresholds_with_d_term(WorkloadMode::Idle, 0.0);
        assert!(
            (base.bg_pressure - d.bg_pressure).abs() < 1e-9,
            "zero velocity: D-term should add no offset"
        );
    }

    #[test]
    fn d_term_positive_velocity_tightens_thresholds() {
        let guard = make_guard_with_device_offset(0.05);
        let base = guard.thresholds(WorkloadMode::Idle);
        let d = guard.thresholds_with_d_term(WorkloadMode::Idle, 0.1);
        assert!(
            d.bg_pressure < base.bg_pressure,
            "rising pressure: D-term should lower bg threshold {}<{}",
            d.bg_pressure,
            base.bg_pressure
        );
        assert!(
            d.critical_pressure < base.critical_pressure,
            "rising pressure: D-term should lower critical threshold"
        );
    }

    #[test]
    fn d_term_capped_at_max_offset() {
        let guard = make_guard_with_device_offset(0.05);
        let base = guard.thresholds(WorkloadMode::Idle);
        // velocity=10.0 >> kd threshold — should be capped at MAX_D_OFFSET=0.05
        let d = guard.thresholds_with_d_term(WorkloadMode::Idle, 10.0);
        assert!(
            (base.bg_pressure - d.bg_pressure - 0.05).abs() < 1e-9,
            "D-term capped: offset should be exactly 0.05, got {}",
            base.bg_pressure - d.bg_pressure
        );
    }
}
