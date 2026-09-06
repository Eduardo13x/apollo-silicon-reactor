//! Which of two unrelated things made the machine feel slow.
//!
//! The memory campaign treated microstutter as one phenomenon. Measured over
//! 2 594 samples of captured load (`~/.apollo-audit`, 2026-08-23 and 09-03),
//! it is two, and they share almost no signal. Comparing the worst decile of
//! `fluidity_score` against the best, in each capture:
//!
//! ```text
//! emulator + compile          emulator alone
//!   refault/s        x103       refault/s        x0.5   <- falls during it
//!   thrashing        x571       thrashing        x0.1
//!   vm_saturation    x128       vm_saturation    flat 0
//!   stall_fraction   flat 0     stall_fraction   flat 0
//!   windowserver     x4.9       windowserver     x6.5
//! ```
//!
//! Under the emulator alone the memory signals move *against* the stutter, so
//! memory does not explain it; `stall_fraction` is flat in both, so it is not
//! run-queue starvation either. What rises in every episode is WindowServer.
//!
//! Pooling the two costs the learner twice: a model averaging both populations
//! sees a weaker effect than either, and exploration spends budget on memory
//! actions during episodes where the memory signals are already at zero.
//!
//! This classifier is **observational**. It labels; it decides nothing.

use serde::{Deserialize, Serialize};

/// `vm_work_saturation` at or above this attributes the episode to memory.
///
/// Derived, not chosen. In the memory-bound capture the degraded samples run
/// p25 = 0.142, p50 = 0.463, p75 = 1.000. In the compositor-bound capture the
/// same quantiles are 0.000 through 0.000, and in the long mixed capture
/// p75 = 0.001. Any cut in (0.001, 0.142) separates them; 0.10 sits inside
/// that gap with room on both sides.
pub const MEMORY_SATURATION_CUT: f64 = 0.10;

/// WindowServer CPU at or above this makes the compositor the named suspect.
///
/// Deliberately the same 20% that `decide_actions` already uses to boost the
/// compositor to P-cores, so the label and the action agree on when the
/// compositor is busy rather than disagreeing by a few points.
pub const COMPOSITOR_CPU_CUT: f64 = 20.0;

/// What a fluidity degradation is attributable to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StutterClass {
    /// Fluidity is fine. Nothing to attribute.
    Nominal,
    /// Memory is doing work the machine cannot absorb: refaults, compressor
    /// churn, VM saturation. The memory actuators are the applicable ones.
    MemoryBound,
    /// Memory is quiet and the compositor is not. No memory action can help
    /// here — the signals it would target are already at zero.
    CompositorBound,
    /// Degraded, and neither explanation fits. Kept distinct from `Nominal`
    /// so it cannot be mistaken for health, and from the other two so it
    /// cannot inflate their evidence.
    Unattributed,
}

impl StutterClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::MemoryBound => "memory-bound",
            Self::CompositorBound => "compositor-bound",
            Self::Unattributed => "unattributed",
        }
    }

    /// Whether an actuator that frees or moves memory can plausibly help.
    /// False for `CompositorBound` by construction: the memory signals are
    /// already at zero, so there is nothing for such an action to reclaim.
    pub const fn memory_action_applicable(self) -> bool {
        matches!(self, Self::MemoryBound)
    }
}

/// Label one sample. `fluidity_degraded` is the caller's own degradation
/// verdict — this function does not second-guess it, so a change in how
/// degradation is defined moves the labels with it instead of silently
/// disagreeing.
pub fn classify(
    fluidity_degraded: bool,
    vm_work_saturation: f64,
    windowserver_cpu_pct: f64,
) -> StutterClass {
    if !fluidity_degraded {
        return StutterClass::Nominal;
    }
    if vm_work_saturation.is_finite() && vm_work_saturation >= MEMORY_SATURATION_CUT {
        return StutterClass::MemoryBound;
    }
    if windowserver_cpu_pct.is_finite() && windowserver_cpu_pct >= COMPOSITOR_CPU_CUT {
        return StutterClass::CompositorBound;
    }
    StutterClass::Unattributed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_is_never_attributed() {
        assert_eq!(classify(false, 1.0, 99.0), StutterClass::Nominal);
        assert_eq!(classify(false, 0.0, 0.0), StutterClass::Nominal);
    }

    /// The quantiles the cut was derived from, as fixtures: the memory capture's
    /// degraded p25/p50/p75 must land on memory, and the compositor capture's
    /// must not.
    #[test]
    fn the_measured_quantiles_land_on_the_class_they_came_from() {
        for saturation in [0.142, 0.463, 1.000] {
            assert_eq!(
                classify(true, saturation, 36.1),
                StutterClass::MemoryBound,
                "vm_work_saturation {saturation} is a memory-capture quantile"
            );
        }
        for saturation in [0.000, 0.000, 0.001] {
            assert_eq!(
                classify(true, saturation, 37.2),
                StutterClass::CompositorBound,
                "the compositor capture is flat at zero saturation"
            );
        }
    }

    /// The result that makes the split worth having: under the emulator alone,
    /// 147 degraded samples produced zero memory attributions. A cut that
    /// leaked memory labels there would put the learner back where it started.
    #[test]
    fn a_quiet_memory_subsystem_is_never_called_memory_bound() {
        assert_eq!(
            classify(true, 0.0, 37.2),
            StutterClass::CompositorBound,
            "memory signals at zero cannot be the memory class"
        );
        assert_eq!(
            classify(true, MEMORY_SATURATION_CUT - 0.001, 37.2),
            StutterClass::CompositorBound
        );
        assert_eq!(
            classify(true, MEMORY_SATURATION_CUT, 37.2),
            StutterClass::MemoryBound
        );
    }

    /// Degraded with neither explanation stays its own answer. Folding it into
    /// either class would hand that class evidence it did not earn.
    #[test]
    fn an_unexplained_stutter_says_so() {
        assert_eq!(classify(true, 0.0, 3.0), StutterClass::Unattributed);
        assert!(!StutterClass::Unattributed.memory_action_applicable());
        assert!(!StutterClass::CompositorBound.memory_action_applicable());
        assert!(StutterClass::MemoryBound.memory_action_applicable());
    }

    #[test]
    fn a_broken_sensor_does_not_manufacture_a_class() {
        assert_eq!(
            classify(true, f64::NAN, f64::NAN),
            StutterClass::Unattributed
        );
        assert_eq!(
            classify(true, f64::NAN, 37.0),
            StutterClass::CompositorBound
        );
    }
}
