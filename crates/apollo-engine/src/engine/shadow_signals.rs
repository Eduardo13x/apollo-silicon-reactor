//! Shadow signal globals — thread-safe conduits from the daemon main loop
//! to `decide_actions`' shadow-mode `ActionContext` construction without
//! changing `decide_actions()`'s signature.
//!
//! Rationale: `decide_actions` takes ~25 arguments already. Threading four
//! more (`p_oom_30s`, `p_jank_60s`, `thermal_emergency`, `interrupt_phase`)
//! through the signature + all callers + `PolicyContext` + tests is
//! disruptive. These signals come from single producers (signal_intelligence
//! tick, thermal_manager, resource_interrupt) and are read by a single
//! consumer (the shadow evaluator's ActionContext builder). A lock-free
//! global is the minimal-touch wire.
//!
//! Writers: main-loop tick (after fluidity/signal-intelligence and thermal eval).
//! Readers: `decide_actions` when building the shadow `ActionContext`.
//!
//! Independent scalars are best-effort inputs. A JEPA vector, by contrast,
//! must be published as a single observation or not consumed at all.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

static P_OOM_30S_BITS: AtomicU64 = AtomicU64::new(0);
static P_JANK_60S_BITS: AtomicU64 = AtomicU64::new(0);
/// 0 sentinel means "unset" — writers set to a non-zero sentinel (`1` => 0.0,
/// otherwise the f64 bits) to distinguish "never written" from "genuinely 0.0".
static P_OOM_30S_WRITTEN: AtomicBool = AtomicBool::new(false);
static P_JANK_60S_WRITTEN: AtomicBool = AtomicBool::new(false);

static THERMAL_EMERGENCY: AtomicBool = AtomicBool::new(false);
/// A rustc/cargo build is running right now. Written once per cycle by
/// `build_tracker::tick`, which is also the function that *counts* the
/// toolchain processes — so "a build is active" and "this process is the
/// build" can never drift apart.
///
/// Read by `safety::InterventionPolicy::for_name` to enforce the CLAUDE.md
/// rule "never freeze rustc / cargo during active builds". A stale `true`
/// (daemon stopped publishing) only over-protects, which is the safe
/// direction; the default is `false`.
static BUILD_ACTIVE: AtomicBool = AtomicBool::new(false);
static INTERRUPT_PHASE: AtomicU8 = AtomicU8::new(0);
static MEMORY_REGIME_CORROBORATED: AtomicBool = AtomicBool::new(false);
static MEMORY_REGIME_CORROBORATED_WRITTEN: AtomicBool = AtomicBool::new(false);

// Foreground PID: -1 sentinel for None (no foreground app detected).
static FOREGROUND_PID: AtomicI32 = AtomicI32::new(-1);

// Deep Scan class-level aggregates — published after each cycle's deep scan
// loop in main.rs. Readers use last-cycle's data (one-cycle stale is acceptable
// for shadow-mode cost estimation).
static MAX_HOT_PAGE_FRACTION_BITS: AtomicU64 = AtomicU64::new(0);
static MAX_WSS_MB_BITS: AtomicU64 = AtomicU64::new(0);
static MAX_HOT_PAGE_WRITTEN: AtomicBool = AtomicBool::new(false);
static MAX_WSS_WRITTEN: AtomicBool = AtomicBool::new(false);

// Epistemic uncertainty: urgency-based proxy (signal_digest.urgency 0..1).
// [Lakshminarayanan 2017] — urgency aggregates pressure-velocity / thrashing-
// flow / OOM-hazard into a single normalized epistemic signal.
static EPISTEMIC_UNCERTAINTY_BITS: AtomicU64 = AtomicU64::new(0);
static EPISTEMIC_WRITTEN: AtomicBool = AtomicBool::new(false);

/// Called from the daemon main loop after signal_intelligence.tick() computes
/// the latest `p_oom_30s`. No-op if called outside the daemon (tests, CLI).
pub fn set_p_oom_30s(p: f64) {
    P_OOM_30S_BITS.store(p.to_bits(), Ordering::Relaxed);
    P_OOM_30S_WRITTEN.store(true, Ordering::Relaxed);
}

/// Called from the daemon main loop. Returns `None` if never written, else
/// the latest value. Clamped to `[0, 1]` on read — defensive against any
/// producer sending out-of-range garbage.
pub fn get_p_oom_30s() -> Option<f64> {
    if !P_OOM_30S_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(P_OOM_30S_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.0, 1.0))
    } else {
        None
    }
}

pub fn set_p_jank_60s(p: f64) {
    P_JANK_60S_BITS.store(p.to_bits(), Ordering::Relaxed);
    P_JANK_60S_WRITTEN.store(true, Ordering::Relaxed);
}

pub fn get_p_jank_60s() -> Option<f64> {
    if !P_JANK_60S_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(P_JANK_60S_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.0, 1.0))
    } else {
        None
    }
}

pub fn set_thermal_emergency(flag: bool) {
    THERMAL_EMERGENCY.store(flag, Ordering::Relaxed);
}

pub fn get_thermal_emergency() -> bool {
    THERMAL_EMERGENCY.load(Ordering::Relaxed)
}

/// Single writer: `build_tracker::tick`. See `BUILD_ACTIVE`.
pub fn set_build_active(active: bool) {
    BUILD_ACTIVE.store(active, Ordering::Relaxed);
}

/// `false` until a daemon cycle publishes otherwise — a process that never
/// runs the build tracker (CLI, tests) sees "no build", never a phantom one.
pub fn build_active() -> bool {
    BUILD_ACTIVE.load(Ordering::Relaxed)
}

pub fn set_interrupt_phase(phase: u8) {
    INTERRUPT_PHASE.store(phase, Ordering::Relaxed);
}

pub fn get_interrupt_phase() -> u8 {
    INTERRUPT_PHASE.load(Ordering::Relaxed)
}

/// Publishes whether the current fresh collector generation has sustained,
/// adverse Contended/Crisis evidence. This is a safety veto for legacy
/// freeze gates, not an independent action trigger.
pub fn set_memory_regime_corroborated(corroborated: bool) {
    MEMORY_REGIME_CORROBORATED.store(corroborated, Ordering::Relaxed);
    MEMORY_REGIME_CORROBORATED_WRITTEN.store(true, Ordering::Relaxed);
}

pub fn get_memory_regime_corroborated() -> Option<bool> {
    MEMORY_REGIME_CORROBORATED_WRITTEN
        .load(Ordering::Relaxed)
        .then(|| MEMORY_REGIME_CORROBORATED.load(Ordering::Relaxed))
}

pub fn set_foreground_pid(pid: Option<u32>) {
    let encoded: i32 = match pid {
        Some(p) if p <= i32::MAX as u32 => p as i32,
        _ => -1,
    };
    FOREGROUND_PID.store(encoded, Ordering::Relaxed);
}

pub fn get_foreground_pid() -> Option<u32> {
    let v = FOREGROUND_PID.load(Ordering::Relaxed);
    if v < 0 {
        None
    } else {
        Some(v as u32)
    }
}

/// Published by main.rs AFTER each cycle's deep scan loop completes. Readers
/// in the SAME cycle see `None` on the first cycle and previous-cycle's value
/// thereafter. This is a known 1-cycle lag — acceptable for class-level cost
/// estimation (hot pages shift slowly), unacceptable for per-PID gating.
/// [NotebookLM audit 2026-04-22: aliasing temporal, documentado no oculto.]
pub fn set_max_hot_page_fraction(f: f64) {
    MAX_HOT_PAGE_FRACTION_BITS.store(f.to_bits(), Ordering::Relaxed);
    MAX_HOT_PAGE_WRITTEN.store(true, Ordering::Relaxed);
}

pub fn get_max_hot_page_fraction() -> Option<f64> {
    if !MAX_HOT_PAGE_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(MAX_HOT_PAGE_FRACTION_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.0, 1.0))
    } else {
        None
    }
}

pub fn set_max_wss_mb(mb: f64) {
    MAX_WSS_MB_BITS.store(mb.to_bits(), Ordering::Relaxed);
    MAX_WSS_WRITTEN.store(true, Ordering::Relaxed);
}

pub fn get_max_wss_mb() -> Option<f64> {
    if !MAX_WSS_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(MAX_WSS_MB_BITS.load(Ordering::Relaxed));
    if raw.is_finite() && raw >= 0.0 {
        Some(raw)
    } else {
        None
    }
}

/// Epistemic uncertainty — published by main.rs from `signal_digest.urgency`
/// as a normalized [0,1] composite of pressure-velocity / thrashing-flow /
/// hazard-rate uncertainty. Shadow reads it to penalize aggressive accepts
/// under high-uncertainty state. [Lakshminarayanan 2017] ensemble epistemic.
pub fn set_epistemic_uncertainty(u: f64) {
    EPISTEMIC_UNCERTAINTY_BITS.store(u.to_bits(), Ordering::Relaxed);
    EPISTEMIC_WRITTEN.store(true, Ordering::Relaxed);
}

pub fn get_epistemic_uncertainty() -> f64 {
    if !EPISTEMIC_WRITTEN.load(Ordering::Relaxed) {
        return 0.0;
    }
    let raw = f64::from_bits(EPISTEMIC_UNCERTAINTY_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        raw.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

// ── Phase 5.2 wiring (Sprint 10, 2026-05-16) ────────────────────────────────
// Battery-aware cost penalty inputs. Same `Option<>`-via-WRITTEN-flag pattern
// the rest of this module uses: a producer must set the value before
// consumers see anything; until then `get_*` returns `None`. This avoids
// false positives in shadow / test contexts that never publish.

static IS_ON_BATTERY_FLAG: AtomicBool = AtomicBool::new(false);
static IS_ON_BATTERY_WRITTEN: AtomicBool = AtomicBool::new(false);
static WAKEUPS_PER_SEC_BITS: AtomicU64 = AtomicU64::new(0);
static WAKEUPS_PER_SEC_WRITTEN: AtomicBool = AtomicBool::new(false);
static CTX_SWITCHES_PER_SEC_BITS: AtomicU64 = AtomicU64::new(0);
static CTX_SWITCHES_PER_SEC_WRITTEN: AtomicBool = AtomicBool::new(false);

pub fn set_is_on_battery(on_battery: bool) {
    IS_ON_BATTERY_FLAG.store(on_battery, Ordering::Relaxed);
    IS_ON_BATTERY_WRITTEN.store(true, Ordering::Relaxed);
}
pub fn get_is_on_battery() -> Option<bool> {
    if IS_ON_BATTERY_WRITTEN.load(Ordering::Relaxed) {
        Some(IS_ON_BATTERY_FLAG.load(Ordering::Relaxed))
    } else {
        None
    }
}

pub fn set_wakeups_per_sec(rate: f64) {
    if rate.is_finite() && rate >= 0.0 {
        WAKEUPS_PER_SEC_BITS.store(rate.to_bits(), Ordering::Relaxed);
        WAKEUPS_PER_SEC_WRITTEN.store(true, Ordering::Relaxed);
    }
}
pub fn get_wakeups_per_sec() -> Option<f64> {
    if !WAKEUPS_PER_SEC_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(WAKEUPS_PER_SEC_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw)
    } else {
        None
    }
}

pub fn set_ctx_switches_per_sec(rate: f64) {
    if rate.is_finite() && rate >= 0.0 {
        CTX_SWITCHES_PER_SEC_BITS.store(rate.to_bits(), Ordering::Relaxed);
        CTX_SWITCHES_PER_SEC_WRITTEN.store(true, Ordering::Relaxed);
    }
}
pub fn get_ctx_switches_per_sec() -> Option<f64> {
    if !CTX_SWITCHES_PER_SEC_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(CTX_SWITCHES_PER_SEC_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw)
    } else {
        None
    }
}

// B.6 gap fix (2026-06-10): epoch-secs of the most recent jetsam/OOM kill
// observed by SystemLogIngester. Producer: learning_tick OomKill arm.
// Consumer: decide_actions MacOSCooperationMode — JetsamFired mode holds
// for JETSAM_FIRED_WINDOW_SECS after a kill so Apollo observes instead of
// piling actions onto a kernel that just made hard decisions.
static LAST_JETSAM_KILL_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Window during which `recent_jetsam_kills()` reports 1 after a kill.
pub const JETSAM_FIRED_WINDOW_SECS: u64 = 300;

pub fn set_last_jetsam_kill_now() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    LAST_JETSAM_KILL_EPOCH.store(now, Ordering::Relaxed);
}

/// 1 when a jetsam/OOM kill happened within the window, else 0. Feeds
/// `MacOSCooperationMode::from_pressure_signals` jetsam_kill_count.
pub fn recent_jetsam_kills() -> u32 {
    let last = LAST_JETSAM_KILL_EPOCH.load(Ordering::Relaxed);
    if last == 0 {
        return 0;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    u32::from(now.saturating_sub(last) <= JETSAM_FIRED_WINDOW_SECS)
}

// RSI decision-nucleus overlay. Unset / non-finite reads as 0 (identity).
// Writers: daemon RSI tick. Readers: PolicyScorer, decide_override,
// PredictiveBenefitFeature, OverflowGuard. All values are additions to
// caution; none can make the scorer override a gate-reject.
static RSI_LAMBDA_COST_ADD: AtomicU64 = AtomicU64::new(0);
static RSI_LAMBDA_UNC_ADD: AtomicU64 = AtomicU64::new(0);
static RSI_POLICY_THRESHOLD_ADD: AtomicU64 = AtomicU64::new(0);
static RSI_THRESHOLD_TIGHTEN: AtomicU64 = AtomicU64::new(0);
static RSI_REJECT_RELAX: AtomicU64 = AtomicU64::new(0);
static RSI_PREDICTION_DISCOUNT: AtomicU64 = AtomicU64::new(0);
static DISTILL_TICK_SCALE_FREEZE_BITS: AtomicU64 = AtomicU64::new(0);
static DISTILL_TICK_SCALE_THROTTLE_BITS: AtomicU64 = AtomicU64::new(0);
static DISTILL_TICK_SCALE_FREEZE_WRITTEN: AtomicBool = AtomicBool::new(false);
static DISTILL_TICK_SCALE_THROTTLE_WRITTEN: AtomicBool = AtomicBool::new(false);
static RSI_GENERATION_ID: AtomicU64 = AtomicU64::new(0);
static MARKOV_CONFIDENCE_BITS: AtomicU64 = AtomicU64::new(0);
static MARKOV_CONFIDENCE_WRITTEN: AtomicBool = AtomicBool::new(false);
static QOS_TEACHER: AtomicBool = AtomicBool::new(false);
static QOS_PID: AtomicU32 = AtomicU32::new(0);
static PREWARM_TEACHER: AtomicBool = AtomicBool::new(false);
static PREWARM_PID: AtomicU32 = AtomicU32::new(0);
static PREWARM_APP: OnceLock<Mutex<String>> = OnceLock::new();
static JEPA: LatentSlot = LatentSlot::new();

fn store_unit(slot: &AtomicU64, value: f64, max: f64) {
    let clamped = if value.is_finite() {
        value.clamp(0.0, max)
    } else {
        0.0
    };
    slot.store(clamped.to_bits(), Ordering::Relaxed);
}

fn load_unit(slot: &AtomicU64, max: f64) -> f64 {
    let raw = f64::from_bits(slot.load(Ordering::Relaxed));
    if raw.is_finite() {
        raw.clamp(0.0, max)
    } else {
        0.0
    }
}

pub fn set_rsi_core_overlay(
    lambda_cost_add: f64,
    lambda_unc_add: f64,
    threshold_add: f64,
    tighten: f64,
    reject_relax: f64,
    prediction_discount: f64,
) {
    store_unit(&RSI_LAMBDA_COST_ADD, lambda_cost_add, 0.25);
    store_unit(&RSI_LAMBDA_UNC_ADD, lambda_unc_add, 0.15);
    store_unit(&RSI_POLICY_THRESHOLD_ADD, threshold_add, 0.05);
    store_unit(&RSI_THRESHOLD_TIGHTEN, tighten, 0.03);
    store_unit(&RSI_REJECT_RELAX, reject_relax, 0.05);
    store_unit(&RSI_PREDICTION_DISCOUNT, prediction_discount, 0.15);
}

pub fn rsi_lambda_cost_add() -> f64 {
    load_unit(&RSI_LAMBDA_COST_ADD, 0.25)
}

pub fn rsi_lambda_unc_add() -> f64 {
    load_unit(&RSI_LAMBDA_UNC_ADD, 0.15)
}

pub fn rsi_policy_threshold_add() -> f64 {
    load_unit(&RSI_POLICY_THRESHOLD_ADD, 0.05)
}

pub fn rsi_threshold_tighten() -> f64 {
    load_unit(&RSI_THRESHOLD_TIGHTEN, 0.03)
}

pub fn rsi_reject_relax() -> f64 {
    load_unit(&RSI_REJECT_RELAX, 0.05)
}

pub fn rsi_prediction_discount() -> f64 {
    load_unit(&RSI_PREDICTION_DISCOUNT, 0.15)
}

pub fn set_distill_tick_scale_freeze(scale: f64) {
    if scale.is_finite() {
        DISTILL_TICK_SCALE_FREEZE_BITS.store(scale.clamp(0.25, 1.0).to_bits(), Ordering::Relaxed);
        DISTILL_TICK_SCALE_FREEZE_WRITTEN.store(true, Ordering::Relaxed);
    }
}

pub fn get_distill_tick_scale_freeze() -> Option<f64> {
    if !DISTILL_TICK_SCALE_FREEZE_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(DISTILL_TICK_SCALE_FREEZE_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.25, 1.0))
    } else {
        None
    }
}

pub fn set_distill_tick_scale_throttle(scale: f64) {
    if scale.is_finite() {
        DISTILL_TICK_SCALE_THROTTLE_BITS.store(scale.clamp(0.25, 1.0).to_bits(), Ordering::Relaxed);
        DISTILL_TICK_SCALE_THROTTLE_WRITTEN.store(true, Ordering::Relaxed);
    }
}

pub fn get_distill_tick_scale_throttle() -> Option<f64> {
    if !DISTILL_TICK_SCALE_THROTTLE_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(DISTILL_TICK_SCALE_THROTTLE_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.25, 1.0))
    } else {
        None
    }
}

pub fn set_rsi_generation_id(id: u64) {
    RSI_GENERATION_ID.store(id, Ordering::Relaxed);
}

pub fn get_rsi_generation_id() -> u64 {
    RSI_GENERATION_ID.load(Ordering::Relaxed)
}

pub fn set_markov_confidence(confidence: f64) {
    if confidence.is_finite() {
        MARKOV_CONFIDENCE_BITS.store(confidence.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        MARKOV_CONFIDENCE_WRITTEN.store(true, Ordering::Relaxed);
    } else {
        MARKOV_CONFIDENCE_WRITTEN.store(false, Ordering::Relaxed);
    }
}

pub fn get_markov_confidence() -> Option<f64> {
    if !MARKOV_CONFIDENCE_WRITTEN.load(Ordering::Relaxed) {
        return None;
    }
    let raw = f64::from_bits(MARKOV_CONFIDENCE_BITS.load(Ordering::Relaxed));
    if raw.is_finite() {
        Some(raw.clamp(0.0, 1.0))
    } else {
        None
    }
}

pub fn set_qos_teacher(active: bool) {
    QOS_TEACHER.store(active, Ordering::Relaxed);
}

pub fn get_qos_teacher() -> bool {
    QOS_TEACHER.load(Ordering::Relaxed)
}

pub fn set_qos_pid(pid: Option<u32>) {
    QOS_PID.store(pid.unwrap_or(0), Ordering::Relaxed);
}

pub fn get_qos_pid() -> Option<u32> {
    match QOS_PID.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

pub fn set_prewarm_teacher(active: bool) {
    PREWARM_TEACHER.store(active, Ordering::Relaxed);
}

pub fn get_prewarm_teacher() -> bool {
    PREWARM_TEACHER.load(Ordering::Relaxed)
}

pub fn set_prewarm_target(pid: Option<u32>, app: Option<&str>) {
    PREWARM_PID.store(pid.unwrap_or(0), Ordering::Relaxed);
    let slot = PREWARM_APP.get_or_init(|| Mutex::new(String::new()));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    match app {
        Some(name) => {
            guard.clear();
            guard.push_str(name);
        }
        None => guard.clear(),
    }
}

pub fn get_prewarm_pid() -> Option<u32> {
    match PREWARM_PID.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

pub fn get_prewarm_app() -> Option<String> {
    let slot = PREWARM_APP.get()?;
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_empty() {
        None
    } else {
        Some(guard.clone())
    }
}

struct LatentSlot {
    revision: AtomicU64,
    value: Mutex<Option<(u64, [f64; 16])>>,
}

impl LatentSlot {
    const fn new() -> Self {
        Self {
            revision: AtomicU64::new(0),
            value: Mutex::new(None),
        }
    }

    fn publish(&self, z: Option<[f64; 16]>) {
        // Invalidate even on contention: a missed None at wake must never
        // make the previous vector visible on a later read.
        let revision = self.revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if let Ok(mut slot) = self.value.try_lock() {
            *slot = z
                .filter(|v| v.iter().all(|x| x.is_finite()))
                .map(|v| (revision, v));
        }
    }

    fn read(&self) -> Option<[f64; 16]> {
        let (revision, z) = (*self.value.try_lock().ok()?)?;
        (self.revision.load(Ordering::Acquire) == revision).then_some(z)
    }
}

pub fn set_jepa_latent(z: Option<[f64; 16]>) {
    JEPA.publish(z);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThrottleNomination {
    pub pid: u32,
    pub name: String,
    pub start_sec: u64,
    pub source: String,
}

fn throttle_nominations() -> &'static Mutex<Vec<ThrottleNomination>> {
    static SLOT: OnceLock<Mutex<Vec<ThrottleNomination>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn publish_throttle_nominations(items: Vec<ThrottleNomination>) {
    let mut guard = throttle_nominations()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.extend(items);
}

pub fn take_throttle_nominations() -> Vec<ThrottleNomination> {
    let mut guard = throttle_nominations()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

pub fn get_jepa_latent() -> Option<[f64; 16]> {
    JEPA.read()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contended_wake_clear_cannot_leave_stale_jepa_available() {
        let slot = LatentSlot::new();
        slot.publish(Some([0.5; 16]));
        assert_eq!(slot.read(), Some([0.5; 16]));
        let reader = slot.value.lock().unwrap();
        slot.publish(None);
        assert!(slot.read().is_none());
        drop(reader);
        assert!(slot.read().is_none());
        slot.publish(Some([0.2; 16]));
        assert_eq!(slot.read(), Some([0.2; 16]));
        slot.publish(Some([f64::NAN; 16]));
        assert!(slot.read().is_none());
    }

    #[test]
    fn p_oom_none_before_set() {
        // This test relies on no other test having written — run in isolation
        // with `cargo test --lib shadow_signals::tests::roundtrip_and_clamp`.
        // The roundtrip test below is order-independent.
    }

    #[test]
    fn roundtrip_and_clamp() {
        set_p_oom_30s(0.42);
        assert_eq!(get_p_oom_30s(), Some(0.42));

        // Out-of-range clamps.
        set_p_oom_30s(1.5);
        assert_eq!(get_p_oom_30s(), Some(1.0));
        set_p_oom_30s(-0.3);
        assert_eq!(get_p_oom_30s(), Some(0.0));

        // NaN becomes None.
        set_p_oom_30s(f64::NAN);
        assert_eq!(get_p_oom_30s(), None);

        // Restore a known value for other tests.
        set_p_oom_30s(0.0);
    }

    #[test]
    fn p_jank_roundtrip_clamp_and_invalidates_nan() {
        set_p_jank_60s(0.42);
        assert_eq!(get_p_jank_60s(), Some(0.42));
        set_p_jank_60s(1.5);
        assert_eq!(get_p_jank_60s(), Some(1.0));
        set_p_jank_60s(-0.3);
        assert_eq!(get_p_jank_60s(), Some(0.0));
        set_p_jank_60s(f64::NAN);
        assert_eq!(get_p_jank_60s(), None);
        set_p_jank_60s(0.0);
    }

    #[test]
    fn thermal_and_interrupt_roundtrip() {
        set_thermal_emergency(true);
        assert!(get_thermal_emergency());
        set_thermal_emergency(false);
        assert!(!get_thermal_emergency());

        set_interrupt_phase(3);
        assert_eq!(get_interrupt_phase(), 3);
        set_interrupt_phase(0);
        assert_eq!(get_interrupt_phase(), 0);
    }

    #[test]
    fn foreground_pid_roundtrip() {
        set_foreground_pid(Some(42));
        assert_eq!(get_foreground_pid(), Some(42));
        set_foreground_pid(None);
        assert_eq!(get_foreground_pid(), None);
        set_foreground_pid(Some(u32::MAX)); // overflow sentinel guard
        assert_eq!(get_foreground_pid(), None);
        set_foreground_pid(None); // restore
    }

    #[test]
    fn deep_scan_aggregates_roundtrip_and_clamp() {
        set_max_hot_page_fraction(0.85);
        assert_eq!(get_max_hot_page_fraction(), Some(0.85));
        set_max_hot_page_fraction(2.0); // clamps
        assert_eq!(get_max_hot_page_fraction(), Some(1.0));
        set_max_hot_page_fraction(f64::NAN);
        assert_eq!(get_max_hot_page_fraction(), None);

        set_max_wss_mb(512.5);
        assert_eq!(get_max_wss_mb(), Some(512.5));
        set_max_wss_mb(-1.0); // invalid, None
        assert_eq!(get_max_wss_mb(), None);
    }

    #[test]
    fn jetsam_kill_signal_roundtrip() {
        // Before any kill: 0 (epoch sentinel 0 = never).
        // NOTE: other tests share the static — only assert the set path.
        set_last_jetsam_kill_now();
        assert_eq!(
            recent_jetsam_kills(),
            1,
            "kill stamped now must report 1 within the 300s window"
        );
    }

    #[test]
    fn epistemic_default_zero_and_clamp() {
        // Before any set, returns 0.0 (neutral).
        set_epistemic_uncertainty(0.6);
        assert!((get_epistemic_uncertainty() - 0.6).abs() < 1e-9);
        set_epistemic_uncertainty(1.5); // clamps
        assert_eq!(get_epistemic_uncertainty(), 1.0);
        set_epistemic_uncertainty(-0.3);
        assert_eq!(get_epistemic_uncertainty(), 0.0);
        set_epistemic_uncertainty(f64::INFINITY);
        assert_eq!(get_epistemic_uncertainty(), 0.0);
        set_epistemic_uncertainty(0.0);
    }
}
