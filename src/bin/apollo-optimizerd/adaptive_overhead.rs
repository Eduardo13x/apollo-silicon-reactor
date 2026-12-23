use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverheadLevel {
    Nominal,
    Guarded,
    Constrained,
}

impl OverheadLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Guarded => "guarded",
            Self::Constrained => "constrained",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OverheadInput {
    pub p95_cycle_ms: f64,
    pub reason_avg_ms: f64,
    pub memory_pressure: f64,
    pub pressure_sample_stale: bool,
    pub fluidity_degraded: bool,
    pub realtime_media_active: bool,
    pub media_output_active: bool,
    pub interaction_q: f64,
    pub cpu_max_busy: f64,
    pub gpu_render_load: f64,
    pub hardware_sample_stale: bool,
    pub compositor_cpu_pct: f64,
    pub predicted_fluidity_3s: f64,
    pub swap_delta_bps: f64,
    pub thrashing_score: f64,
    pub refault_delta_per_sec: f64,
    pub vm_page_size_bytes: u64,
    pub stall_fraction: f64,
    pub adaptive_stutter_guarded: bool,
    pub adaptive_stutter_constrained: bool,
    pub holt_winters_avg_ms: f64,
    pub page_reclaim_avg_ms: f64,
}

const SWAP_GROWTH_GUARDED_BPS: f64 = 512.0 * 1024.0;
const SWAP_GROWTH_CONSTRAINED_BPS: f64 = 1024.0 * 1024.0;
const THRASHING_GUARDED: f64 = 1_500.0;
const THRASHING_CONSTRAINED: f64 = 5_000.0;
const REFAULT_GUARDED_BPS: f64 = 384.0 * 1024.0 * 1024.0;
const REFAULT_CONSTRAINED_BPS: f64 = 1.25 * 1024.0 * 1024.0 * 1024.0;
const STALL_FRACTION_GUARDED: f64 = 0.15;
const STALL_FRACTION_CONSTRAINED: f64 = 0.35;
const REALTIME_PRESSURE_CONSTRAINED: f64 = 0.50;
const CPU_BUSY_GUARDED: f64 = 0.80;
const CPU_BUSY_CONSTRAINED: f64 = 0.95;
const COMPOSITOR_CPU_GUARDED_PCT: f64 = 35.0;
const COMPOSITOR_CPU_CONSTRAINED_PCT: f64 = 60.0;
const INTERACTION_ACTIVE_Q: f64 = 0.05;
const PREDICTED_FLUIDITY_GUARDED: f64 = 0.65;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionalSubsystem {
    HoltWinters,
    PageReclaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubsystemBudget {
    pub cadence: u64,
    pub deadline_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverheadBudget {
    pub level: OverheadLevel,
    pub full_refresh_cadence: u64,
    pub optional_reason_budget_ms: u64,
    pub allow_speculation: bool,
    pub sensor_interval_secs: u64,
    pub holt_winters: SubsystemBudget,
    pub page_reclaim: SubsystemBudget,
    /// Why speculation is off. `None` when speculation is allowed.
    /// Recording this does not change the level or the deadlines.
    pub speculation_denial: SpeculationDenial,
}

/// The live predicate that turned speculation off.
///
/// `LevelHold` means the current sample would allow speculation, but the
/// recovery hold has not released the constrained level yet. A denied
/// optional lane does not debit another lane: see `LaneAccount`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeculationDenial {
    #[default]
    None,
    RealtimeMedia,
    AdaptiveStutter,
    MemoryFlow,
    Compute,
    MediaOutputContention,
    LevelConstrained,
    LevelHold,
}

impl SpeculationDenial {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RealtimeMedia => "overhead-budget:realtime-media",
            Self::AdaptiveStutter => "overhead-budget:stutter",
            Self::MemoryFlow => "overhead-budget:memory-flow",
            Self::Compute => "overhead-budget:compute",
            Self::MediaOutputContention => "overhead-budget:media-compositor",
            Self::LevelConstrained => "overhead-budget:level",
            Self::LevelHold => "overhead-budget:hold",
        }
    }
}

/// One optional lane's window. A denial consumes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneAccount {
    pub available_ms: u64,
    pub consumed_ms: u64,
    pub admitted: bool,
}

impl LaneAccount {
    pub const fn holds_invariants(self) -> bool {
        self.consumed_ms <= self.available_ms && (self.admitted || self.consumed_ms == 0)
    }
}

impl OverheadBudget {
    fn for_level(level: OverheadLevel, input: OverheadInput) -> Self {
        let mut budget = match level {
            OverheadLevel::Nominal => Self {
                level,
                full_refresh_cadence: 30,
                optional_reason_budget_ms: 150,
                allow_speculation: true,
                sensor_interval_secs: 3,
                holt_winters: SubsystemBudget {
                    cadence: 1,
                    deadline_ms: 150,
                },
                page_reclaim: SubsystemBudget {
                    cadence: 10,
                    deadline_ms: 170,
                },
                speculation_denial: SpeculationDenial::None,
            },
            OverheadLevel::Guarded => Self {
                level,
                full_refresh_cadence: 60,
                optional_reason_budget_ms: 100,
                allow_speculation: true,
                sensor_interval_secs: 6,
                holt_winters: SubsystemBudget {
                    cadence: 2,
                    deadline_ms: 100,
                },
                page_reclaim: SubsystemBudget {
                    cadence: 20,
                    deadline_ms: 115,
                },
                speculation_denial: SpeculationDenial::None,
            },
            OverheadLevel::Constrained => Self {
                level,
                full_refresh_cadence: 120,
                optional_reason_budget_ms: 60,
                allow_speculation: false,
                sensor_interval_secs: 9,
                holt_winters: SubsystemBudget {
                    cadence: 4,
                    deadline_ms: 60,
                },
                page_reclaim: SubsystemBudget {
                    cadence: 30,
                    deadline_ms: 75,
                },
                speculation_denial: SpeculationDenial::None,
            },
        };
        // A lane that exceeds its own expected cost pays a lower cadence even
        // when the aggregate daemon remains healthy. This prevents one noisy
        // optional subsystem from consuming every other lane's budget.
        if input.holt_winters_avg_ms > 5.0 {
            budget.holt_winters.cadence = budget.holt_winters.cadence.saturating_mul(2);
        }
        if input.page_reclaim_avg_ms > 5.0 {
            budget.page_reclaim.cadence = budget.page_reclaim.cadence.saturating_mul(2);
        }
        // Preserve foreground latency before aggregate p95 reports the loss.
        // Audio output by itself is intentionally neutral: it only contributes
        // when the compositor or compute lanes also show contention.
        if should_shed_speculation(input) {
            budget.allow_speculation = false;
        }
        budget.speculation_denial = if budget.allow_speculation {
            SpeculationDenial::None
        } else {
            live_speculation_denial(input).unwrap_or(
                if requested_level(input) < OverheadLevel::Constrained {
                    SpeculationDenial::LevelHold
                } else {
                    SpeculationDenial::LevelConstrained
                },
            )
        };
        budget
    }

    pub fn admits(self, subsystem: OptionalSubsystem, cycle: u64, elapsed_ms: u128) -> bool {
        let lane = match subsystem {
            OptionalSubsystem::HoltWinters => self.holt_winters,
            OptionalSubsystem::PageReclaim => self.page_reclaim,
        };
        cycle.is_multiple_of(lane.cadence.max(1)) && elapsed_ms <= lane.deadline_ms as u128
    }

    /// Account one lane without debiting it when the gate denies the cycle.
    pub fn account(
        self,
        subsystem: OptionalSubsystem,
        cycle: u64,
        elapsed_ms: u128,
    ) -> LaneAccount {
        let lane = match subsystem {
            OptionalSubsystem::HoltWinters => self.holt_winters,
            OptionalSubsystem::PageReclaim => self.page_reclaim,
        };
        let admitted = self.admits(subsystem, cycle, elapsed_ms);
        let consumed_ms = if admitted {
            u64::try_from(elapsed_ms)
                .unwrap_or(u64::MAX)
                .min(lane.deadline_ms)
        } else {
            0
        };
        LaneAccount {
            available_ms: lane.deadline_ms,
            consumed_ms,
            admitted,
        }
    }
}

/// Additional veto for two optional submissions only. Costs refer to the
/// submitting thread, not elapsed time on an accelerator.
#[derive(Default)]
pub(super) struct OptionalLanes {
    costs: [Option<(Instant, u64)>; 2],
    wake_sample: Option<Instant>,
    last_protected_sample: Option<Instant>,
    resumed_one: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct LaneVeto {
    pub fabric: bool,
    pub imagination: bool,
    pub reason: &'static str,
}

impl OptionalLanes {
    pub fn waiting_after_protection(
        &mut self,
        protected: bool,
        sampled: Instant,
        valid: bool,
    ) -> bool {
        if protected {
            self.last_protected_sample = Some(
                self.last_protected_sample
                    .map_or(sampled, |s| s.max(sampled)),
            );
            return false; // The protection itself supplies the reason.
        }
        if self
            .last_protected_sample
            .is_some_and(|s| !valid || sampled <= s)
        {
            return true;
        }
        self.last_protected_sample = None;
        false
    }

    pub fn record(&mut self, imagination: bool, at: Instant, micros: u64) {
        self.costs[usize::from(imagination)] = Some((at, micros));
    }

    pub fn wake(&mut self, at: Instant) {
        self.costs = [None; 2];
        self.wake_sample = Some(at);
        self.resumed_one = false;
    }

    pub fn decide(
        &mut self,
        now: Instant,
        sample: Instant,
        healthy: bool,
        contended: bool,
    ) -> LaneVeto {
        if let Some(last) = self.wake_sample {
            if !healthy || contended {
                self.resumed_one = false;
                self.wake_sample = Some(last.max(sample));
            } else if sample > last {
                self.wake_sample = if self.resumed_one { None } else { Some(sample) };
                self.resumed_one = true;
            }
            if self.wake_sample.is_some() {
                return LaneVeto {
                    fabric: !self.resumed_one,
                    imagination: true,
                    reason: "wake-recovery",
                };
            }
        }
        let costs = self.costs.map(|v| {
            v.filter(|(at, _)| now.saturating_duration_since(*at) < Duration::from_secs(10))
                .map_or(0, |(_, us)| us)
        });
        let defer = contended && costs[0].max(costs[1]) >= 1_000;
        LaneVeto {
            fabric: defer && costs[0] >= costs[1],
            imagination: defer && costs[1] > costs[0],
            reason: if defer {
                "recent-dispatch-cost"
            } else {
                "none"
            },
        }
    }
}

#[cfg(test)]
mod optional_lane_tests {
    use super::*;

    #[test]
    fn leaving_protection_requires_a_distinct_valid_pressure_publication() {
        let mut lanes = OptionalLanes::default();
        let a = Instant::now();
        let b = a + Duration::from_millis(1);
        assert!(!lanes.waiting_after_protection(true, a, true));
        assert!(lanes.waiting_after_protection(false, a, true));
        assert!(lanes.waiting_after_protection(false, b, false));
        assert!(!lanes.waiting_after_protection(false, b, true));
        assert!(!lanes.waiting_after_protection(false, b, true));
    }

    #[test]
    fn only_costliest_recent_lane_yields_and_never_persists_blame() {
        let t = Instant::now();
        let mut lanes = OptionalLanes::default();
        for (fabric, gpu, expected) in [
            (0, 0, (false, false)),
            (999, 999, (false, false)),
            (1000, 1000, (true, false)),
            (1010, 4500, (false, true)),
        ] {
            lanes.record(false, t, fabric);
            lanes.record(true, t, gpu);
            let d = lanes.decide(t, t, true, true);
            assert_eq!((d.fabric, d.imagination), expected);
        }
        assert_eq!(lanes.decide(t, t, true, false).reason, "none");
        assert_eq!(
            lanes
                .decide(t + Duration::from_secs(10), t, true, true)
                .reason,
            "none"
        );
    }

    #[test]
    fn wake_needs_distinct_healthy_samples_and_resets_after_interrupt() {
        let t = Instant::now();
        let mut lanes = OptionalLanes::default();
        lanes.wake(t);
        for (ms, healthy, expected) in [
            (0, true, (true, true)),
            (1, true, (false, true)),
            (1, true, (false, true)),
            (2, false, (true, true)),
            (2, true, (true, true)),
            (3, true, (false, true)),
            (4, true, (false, false)),
        ] {
            let sample = t + Duration::from_millis(ms);
            let d = lanes.decide(sample, sample, healthy, false);
            assert_eq!((d.fabric, d.imagination), expected);
        }
        lanes.wake(t);
        assert!(lanes.decide(t, t, true, true).fabric);
    }
}

#[derive(Debug, Default)]
pub struct AdaptiveOverheadGovernor {
    hard: LevelHold,
    adaptive: LevelHold,
}

#[derive(Debug)]
struct LevelHold {
    level: OverheadLevel,
    recovery_streak: u32,
    /// Time observed while the live request was below the held level.
    /// A later sample at the held level does not erase this. Only a
    /// sustained return of `recovery_cycles` does.
    recovery_elapsed: Duration,
    reentry_streak: u32,
    last_at: Option<Instant>,
}

impl Default for LevelHold {
    fn default() -> Self {
        Self {
            level: OverheadLevel::Nominal,
            recovery_streak: 0,
            recovery_elapsed: Duration::ZERO,
            reentry_streak: 0,
            last_at: None,
        }
    }
}

impl LevelHold {
    fn observe(
        &mut self,
        requested: OverheadLevel,
        now: Instant,
        recovery_cycles: u32,
        recovery_max: Duration,
    ) {
        let since_last = self
            .last_at
            .map(|then| now.saturating_duration_since(then))
            .unwrap_or(Duration::ZERO);
        self.last_at = Some(now);

        if requested > self.level {
            self.level = requested;
            self.clear_recovery();
        } else if requested < self.level {
            // The first improving sample opens the window. The gap before
            // it is not healthy time.
            let credit = if self.recovery_streak == 0 && self.recovery_elapsed == Duration::ZERO {
                Duration::ZERO
            } else {
                since_last
            };
            self.reentry_streak = 0;
            self.recovery_streak = self.recovery_streak.saturating_add(1);
            self.recovery_elapsed = self.recovery_elapsed.saturating_add(credit);
            if self.recovery_streak >= recovery_cycles || self.recovery_elapsed >= recovery_max {
                self.level = match self.level {
                    OverheadLevel::Constrained => OverheadLevel::Guarded,
                    OverheadLevel::Guarded | OverheadLevel::Nominal => OverheadLevel::Nominal,
                };
                self.clear_recovery();
            }
        } else if self.recovery_elapsed > Duration::ZERO || self.recovery_streak > 0 {
            // Back at the held level. Pause the improving streak. One spike
            // keeps the healthy time already banked. The same number of
            // consecutive samples that would have released the hold is what
            // cancels that bank, so a real return of the constraint stays.
            self.recovery_streak = 0;
            self.reentry_streak = self.reentry_streak.saturating_add(1);
            if self.reentry_streak >= recovery_cycles {
                self.recovery_elapsed = Duration::ZERO;
                self.reentry_streak = 0;
            }
        }
    }

    fn clear_recovery(&mut self) {
        self.recovery_streak = 0;
        self.recovery_elapsed = Duration::ZERO;
        self.reentry_streak = 0;
    }
}

impl AdaptiveOverheadGovernor {
    const HARD_RECOVERY_CYCLES: u32 = 120;
    const ADAPTIVE_RECOVERY_CYCLES: u32 = 15;
    const HARD_RECOVERY_MAX: Duration = Duration::from_secs(240);
    const ADAPTIVE_RECOVERY_MAX: Duration = Duration::from_secs(30);

    pub fn observe(&mut self, input: OverheadInput) -> OverheadBudget {
        self.observe_at(input, Instant::now())
    }

    fn observe_at(&mut self, input: OverheadInput, now: Instant) -> OverheadBudget {
        let requested = requested_level(input);
        let fixed_input = if input.pressure_sample_stale {
            OverheadInput {
                memory_pressure: 0.0,
                pressure_sample_stale: false,
                cpu_max_busy: 0.0,
                swap_delta_bps: 0.0,
                thrashing_score: 0.0,
                refault_delta_per_sec: 0.0,
                stall_fraction: 0.0,
                adaptive_stutter_guarded: false,
                adaptive_stutter_constrained: false,
                ..input
            }
        } else {
            OverheadInput {
                adaptive_stutter_guarded: false,
                adaptive_stutter_constrained: false,
                ..input
            }
        };
        let fixed_requested = requested_level(fixed_input);
        let adaptive_requested = if requested > fixed_requested {
            requested
        } else {
            OverheadLevel::Nominal
        };

        self.hard.observe(
            fixed_requested,
            now,
            Self::HARD_RECOVERY_CYCLES,
            Self::HARD_RECOVERY_MAX,
        );
        self.adaptive.observe(
            adaptive_requested,
            now,
            Self::ADAPTIVE_RECOVERY_CYCLES,
            Self::ADAPTIVE_RECOVERY_MAX,
        );

        OverheadBudget::for_level(self.hard.level.max(self.adaptive.level), input)
    }
}

fn requested_level(input: OverheadInput) -> OverheadLevel {
    let memory_flow_guarded = memory_flow_guarded(input);
    let memory_flow_constrained = memory_flow_constrained(input);
    let compute_guarded = compute_guarded(input);
    let compute_constrained = compute_constrained(input);
    let interactive_visual_contention = input.interaction_q >= INTERACTION_ACTIVE_Q
        && input.compositor_cpu_pct >= COMPOSITOR_CPU_GUARDED_PCT;
    let realtime_memory_contention = !input.pressure_sample_stale
        && input.realtime_media_active
        && (input.memory_pressure >= REALTIME_PRESSURE_CONSTRAINED || memory_flow_guarded);

    if input.p95_cycle_ms >= 120.0
        || input.reason_avg_ms >= 100.0
        || (!input.pressure_sample_stale && input.memory_pressure >= 0.80)
        || input.adaptive_stutter_constrained
        || memory_flow_constrained
        || compute_constrained
        || interactive_visual_contention
        || realtime_memory_contention
    {
        OverheadLevel::Constrained
    } else if input.p95_cycle_ms >= 60.0
        || input.reason_avg_ms >= 50.0
        || input.pressure_sample_stale
        || input.memory_pressure >= 0.65
        || input.fluidity_degraded
        || input.adaptive_stutter_guarded
        || input.realtime_media_active
        || memory_flow_guarded
        || compute_guarded
    {
        OverheadLevel::Guarded
    } else {
        OverheadLevel::Nominal
    }
}

fn memory_flow_guarded(input: OverheadInput) -> bool {
    !input.pressure_sample_stale
        && (input.swap_delta_bps > SWAP_GROWTH_GUARDED_BPS
            || input.thrashing_score > THRASHING_GUARDED
            || refault_bytes_per_sec(input) > REFAULT_GUARDED_BPS
            || input.stall_fraction >= STALL_FRACTION_GUARDED)
}

fn memory_flow_constrained(input: OverheadInput) -> bool {
    !input.pressure_sample_stale
        && (input.swap_delta_bps > SWAP_GROWTH_CONSTRAINED_BPS
            || input.thrashing_score > THRASHING_CONSTRAINED
            || refault_bytes_per_sec(input) > REFAULT_CONSTRAINED_BPS
            || input.stall_fraction >= STALL_FRACTION_CONSTRAINED)
}

fn refault_bytes_per_sec(input: OverheadInput) -> f64 {
    if !input.refault_delta_per_sec.is_finite() || input.refault_delta_per_sec <= 0.0 {
        return 0.0;
    }
    let page_size = input.vm_page_size_bytes.clamp(4 * 1024, 64 * 1024) as f64;
    input.refault_delta_per_sec * page_size
}

fn predicted_fluidity_guarded(input: OverheadInput) -> bool {
    input.predicted_fluidity_3s > 0.0 && input.predicted_fluidity_3s < PREDICTED_FLUIDITY_GUARDED
}

fn compute_guarded(input: OverheadInput) -> bool {
    (!input.pressure_sample_stale && input.cpu_max_busy >= CPU_BUSY_GUARDED)
        || input.compositor_cpu_pct >= COMPOSITOR_CPU_GUARDED_PCT
        || predicted_fluidity_guarded(input)
}

fn compute_constrained(input: OverheadInput) -> bool {
    (!input.pressure_sample_stale && input.cpu_max_busy >= CPU_BUSY_CONSTRAINED)
        || input.compositor_cpu_pct >= COMPOSITOR_CPU_CONSTRAINED_PCT
}

fn should_shed_speculation(input: OverheadInput) -> bool {
    live_speculation_denial(input).is_some()
}

fn live_speculation_denial(input: OverheadInput) -> Option<SpeculationDenial> {
    if input.realtime_media_active {
        Some(SpeculationDenial::RealtimeMedia)
    } else if input.adaptive_stutter_guarded || input.adaptive_stutter_constrained {
        Some(SpeculationDenial::AdaptiveStutter)
    } else if memory_flow_guarded(input) {
        Some(SpeculationDenial::MemoryFlow)
    } else if compute_guarded(input) {
        Some(SpeculationDenial::Compute)
    } else if input.media_output_active && input.compositor_cpu_pct >= COMPOSITOR_CPU_GUARDED_PCT {
        Some(SpeculationDenial::MediaOutputContention)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m4_steady_state_keeps_full_capability_budget() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 37.0,
            reason_avg_ms: 12.0,
            memory_pressure: 0.39,
            fluidity_degraded: false,
            ..OverheadInput::default()
        });
        assert_eq!(budget.level, OverheadLevel::Nominal);
        assert_eq!(budget.full_refresh_cadence, 30);
        assert!(budget.allow_speculation);
        assert_eq!(budget.speculation_denial, SpeculationDenial::None);
        assert_eq!(budget.sensor_interval_secs, 3);
    }

    #[test]
    fn overload_sheds_optional_work_immediately_and_recovers_slowly() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let overloaded = governor.observe(OverheadInput {
            p95_cycle_ms: 140.0,
            ..OverheadInput::default()
        });
        assert_eq!(overloaded.level, OverheadLevel::Constrained);
        assert!(!overloaded.allow_speculation);
        assert_eq!(
            overloaded.speculation_denial,
            SpeculationDenial::LevelConstrained
        );
        assert_eq!(overloaded.full_refresh_cadence, 120);

        let healthy = OverheadInput {
            p95_cycle_ms: 20.0,
            ..OverheadInput::default()
        };
        let held = governor.observe(healthy);
        assert_eq!(held.level, OverheadLevel::Constrained);
        assert_eq!(held.speculation_denial, SpeculationDenial::LevelHold);
        for _ in 0..(AdaptiveOverheadGovernor::HARD_RECOVERY_CYCLES - 2) {
            assert_eq!(governor.observe(healthy).level, OverheadLevel::Constrained);
        }
        assert_eq!(governor.observe(healthy).level, OverheadLevel::Guarded);
    }

    #[test]
    fn expensive_optional_lane_pays_lower_cadence_independently() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            holt_winters_avg_ms: 8.0,
            page_reclaim_avg_ms: 1.0,
            ..OverheadInput::default()
        });
        assert_eq!(budget.holt_winters.cadence, 2);
        assert_eq!(budget.page_reclaim.cadence, 10);
        assert!(!budget.admits(OptionalSubsystem::HoltWinters, 1, 10));
        assert!(budget.admits(OptionalSubsystem::PageReclaim, 10, 10));
    }

    #[test]
    fn realtime_call_sheds_speculation_before_fluidity_degrades() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 35.0,
            reason_avg_ms: 12.0,
            memory_pressure: 0.35,
            realtime_media_active: true,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
        assert_eq!(budget.speculation_denial, SpeculationDenial::RealtimeMedia);
        assert_eq!(budget.full_refresh_cadence, 60);
    }

    #[test]
    fn a_denied_lane_consumes_none_of_its_window() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            holt_winters_avg_ms: 8.0,
            ..OverheadInput::default()
        });
        let denied = budget.account(OptionalSubsystem::HoltWinters, 1, 10);
        let other = budget.account(OptionalSubsystem::PageReclaim, 10, 10);
        assert!(!denied.admitted);
        assert_eq!(denied.consumed_ms, 0);
        assert!(denied.holds_invariants());
        assert!(other.admitted);
        assert_eq!(other.consumed_ms, 10);
        assert!(other.consumed_ms <= other.available_ms);
        assert!(other.holds_invariants());
    }

    #[test]
    fn audio_output_alone_does_not_deny_speculation() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 35.0,
            memory_pressure: 0.35,
            media_output_active: true,
            compositor_cpu_pct: 10.0,
            ..OverheadInput::default()
        });
        assert!(budget.allow_speculation);
        assert_eq!(budget.speculation_denial, SpeculationDenial::None);
    }

    #[test]
    fn swap_growth_constrains_overhead_while_level_pressure_lags() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 35.0,
            reason_avg_ms: 12.0,
            memory_pressure: 0.45,
            swap_delta_bps: 1_048_577.0,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Constrained);
        assert!(!budget.allow_speculation);
        assert_eq!(budget.full_refresh_cadence, 120);
    }

    #[test]
    fn call_plus_early_memory_flow_constrains_before_stutter() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 35.0,
            reason_avg_ms: 12.0,
            memory_pressure: 0.50,
            realtime_media_active: true,
            swap_delta_bps: 600_000.0,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Constrained);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn thrashing_constrains_overhead_while_level_pressure_lags() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            p95_cycle_ms: 35.0,
            reason_avg_ms: 12.0,
            memory_pressure: 0.45,
            thrashing_score: 5_001.0,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Constrained);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn refault_bandwidth_guards_before_level_pressure_rises() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            memory_pressure: 0.35,
            refault_delta_per_sec: 30_000.0,
            vm_page_size_bytes: 16 * 1024,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn refault_storm_constrains_on_any_page_size() {
        let mut apple_silicon = AdaptiveOverheadGovernor::default();
        let apple_budget = apple_silicon.observe(OverheadInput {
            refault_delta_per_sec: 100_000.0,
            vm_page_size_bytes: 16 * 1024,
            ..OverheadInput::default()
        });
        let mut intel = AdaptiveOverheadGovernor::default();
        let intel_budget = intel.observe(OverheadInput {
            refault_delta_per_sec: 400_000.0,
            vm_page_size_bytes: 4 * 1024,
            ..OverheadInput::default()
        });

        assert_eq!(apple_budget.level, OverheadLevel::Constrained);
        assert_eq!(intel_budget.level, OverheadLevel::Constrained);
        assert!(!apple_budget.allow_speculation);
        assert!(!intel_budget.allow_speculation);
    }

    #[test]
    fn scheduler_stalls_shed_optional_work() {
        let mut guarded = AdaptiveOverheadGovernor::default();
        assert_eq!(
            guarded
                .observe(OverheadInput {
                    stall_fraction: 0.20,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Guarded
        );

        let mut constrained = AdaptiveOverheadGovernor::default();
        let budget = constrained.observe(OverheadInput {
            stall_fraction: 0.40,
            ..OverheadInput::default()
        });
        assert_eq!(budget.level, OverheadLevel::Constrained);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn quiet_memory_flow_remains_nominal() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            refault_delta_per_sec: 2_000.0,
            vm_page_size_bytes: 16 * 1024,
            stall_fraction: 0.02,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Nominal);
        assert!(budget.allow_speculation);
    }

    #[test]
    fn stale_pressure_sample_guards_without_replaying_a_cached_storm() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            pressure_sample_stale: true,
            memory_pressure: 0.95,
            swap_delta_bps: 8.0 * 1024.0 * 1024.0,
            thrashing_score: 20_000.0,
            refault_delta_per_sec: 100_000.0,
            vm_page_size_bytes: 16 * 1024,
            cpu_max_busy: 1.0,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        for _ in 0..14 {
            assert_eq!(
                governor.observe(OverheadInput::default()).level,
                OverheadLevel::Guarded
            );
        }
        assert_eq!(
            governor.observe(OverheadInput::default()).level,
            OverheadLevel::Nominal
        );
    }

    #[test]
    fn adaptive_stutter_warning_can_guard_before_a_hard_limit() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            adaptive_stutter_guarded: true,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn adaptive_stutter_emergency_can_constrain_before_a_hard_limit() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            adaptive_stutter_constrained: true,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Constrained);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn adaptive_only_protection_recovers_faster_than_a_hard_overload() {
        let mut governor = AdaptiveOverheadGovernor::default();
        assert_eq!(
            governor
                .observe(OverheadInput {
                    adaptive_stutter_constrained: true,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Constrained
        );

        for _ in 0..14 {
            assert_eq!(
                governor.observe(OverheadInput::default()).level,
                OverheadLevel::Constrained
            );
        }
        assert_eq!(
            governor.observe(OverheadInput::default()).level,
            OverheadLevel::Guarded
        );
    }

    #[test]
    fn adaptive_signal_never_shortens_an_existing_hard_hold() {
        let mut governor = AdaptiveOverheadGovernor::default();
        assert_eq!(
            governor
                .observe(OverheadInput {
                    p95_cycle_ms: 140.0,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Constrained
        );
        assert_eq!(
            governor
                .observe(OverheadInput {
                    adaptive_stutter_constrained: true,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Constrained
        );

        for _ in 0..15 {
            assert_eq!(
                governor.observe(OverheadInput::default()).level,
                OverheadLevel::Constrained
            );
        }
    }

    #[test]
    fn adaptive_escalation_preserves_a_lower_hard_hold() {
        let mut governor = AdaptiveOverheadGovernor::default();
        assert_eq!(
            governor
                .observe(OverheadInput {
                    p95_cycle_ms: 70.0,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Guarded
        );
        assert_eq!(
            governor
                .observe(OverheadInput {
                    adaptive_stutter_constrained: true,
                    ..OverheadInput::default()
                })
                .level,
            OverheadLevel::Constrained
        );

        for _ in 0..14 {
            assert_eq!(
                governor.observe(OverheadInput::default()).level,
                OverheadLevel::Constrained
            );
        }
        assert_eq!(
            governor.observe(OverheadInput::default()).level,
            OverheadLevel::Guarded
        );
    }

    #[test]
    fn adaptive_recovery_has_a_wall_clock_bound_at_slow_cadence() {
        let started = std::time::Instant::now();
        let mut governor = AdaptiveOverheadGovernor::default();
        assert_eq!(
            governor
                .observe_at(
                    OverheadInput {
                        adaptive_stutter_constrained: true,
                        ..OverheadInput::default()
                    },
                    started,
                )
                .level,
            OverheadLevel::Constrained
        );
        governor.observe_at(OverheadInput::default(), started);
        assert_eq!(
            governor
                .observe_at(
                    OverheadInput::default(),
                    started + std::time::Duration::from_secs(30),
                )
                .level,
            OverheadLevel::Guarded
        );
        governor.observe_at(
            OverheadInput::default(),
            started + std::time::Duration::from_secs(30),
        );
        assert_eq!(
            governor
                .observe_at(
                    OverheadInput::default(),
                    started + std::time::Duration::from_secs(60),
                )
                .level,
            OverheadLevel::Nominal
        );
    }

    #[test]
    fn one_constrained_spike_does_not_erase_banked_healthy_time() {
        let started = Instant::now();
        let mut governor = AdaptiveOverheadGovernor::default();
        let constrained = OverheadInput {
            p95_cycle_ms: 140.0,
            ..OverheadInput::default()
        };
        let healthy = OverheadInput {
            p95_cycle_ms: 20.0,
            ..OverheadInput::default()
        };
        assert_eq!(
            governor.observe_at(constrained, started).level,
            OverheadLevel::Constrained
        );
        governor.observe_at(healthy, started);
        assert_eq!(
            governor
                .observe_at(healthy, started + Duration::from_secs(200))
                .level,
            OverheadLevel::Constrained
        );
        assert_eq!(
            governor
                .observe_at(constrained, started + Duration::from_secs(201))
                .level,
            OverheadLevel::Constrained
        );
        assert_eq!(
            governor
                .observe_at(healthy, started + Duration::from_secs(241))
                .level,
            OverheadLevel::Guarded
        );
    }

    #[test]
    fn sustained_constraint_clears_banked_recovery_and_keeps_the_hold() {
        let started = Instant::now();
        let mut governor = AdaptiveOverheadGovernor::default();
        let constrained = OverheadInput {
            p95_cycle_ms: 140.0,
            ..OverheadInput::default()
        };
        let healthy = OverheadInput {
            p95_cycle_ms: 20.0,
            ..OverheadInput::default()
        };
        governor.observe_at(constrained, started);
        governor.observe_at(healthy, started);
        assert_eq!(
            governor
                .observe_at(healthy, started + Duration::from_secs(200))
                .level,
            OverheadLevel::Constrained
        );
        for step in 0..AdaptiveOverheadGovernor::HARD_RECOVERY_CYCLES {
            assert_eq!(
                governor
                    .observe_at(
                        constrained,
                        started + Duration::from_secs(201 + u64::from(step)),
                    )
                    .level,
                OverheadLevel::Constrained
            );
        }
        assert_eq!(
            governor
                .observe_at(
                    healthy,
                    started
                        + Duration::from_secs(
                            201 + u64::from(AdaptiveOverheadGovernor::HARD_RECOVERY_CYCLES) + 240
                        ),
                )
                .level,
            OverheadLevel::Constrained
        );
    }

    #[test]
    fn uncalibrated_gpu_power_alone_never_hard_guards() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            gpu_render_load: 0.90,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Nominal);
        assert!(budget.allow_speculation);
    }

    #[test]
    fn interaction_does_not_turn_uncalibrated_gpu_power_into_a_hard_limit() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            gpu_render_load: 0.90,
            interaction_q: 0.40,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Nominal);
        assert!(budget.allow_speculation);
    }

    #[test]
    fn saturated_cpu_core_sheds_optional_work() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            cpu_max_busy: 0.82,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn media_plus_compositor_load_is_latency_sensitive() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            media_output_active: true,
            compositor_cpu_pct: 36.0,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn predicted_jank_sheds_work_before_measured_p95_regresses() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            predicted_fluidity_3s: 0.55,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Guarded);
        assert!(!budget.allow_speculation);
    }

    #[test]
    fn light_audio_without_visual_or_compute_load_stays_nominal() {
        let mut governor = AdaptiveOverheadGovernor::default();
        let budget = governor.observe(OverheadInput {
            media_output_active: true,
            gpu_render_load: 0.05,
            compositor_cpu_pct: 5.0,
            cpu_max_busy: 0.20,
            predicted_fluidity_3s: 0.95,
            ..OverheadInput::default()
        });

        assert_eq!(budget.level, OverheadLevel::Nominal);
        assert!(budget.allow_speculation);
    }
}
