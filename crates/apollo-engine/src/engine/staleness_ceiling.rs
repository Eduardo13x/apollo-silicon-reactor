//! A deadline for work that may be deferred but must not be abandoned.
//!
//! The continuity budget answers one question — *is it a good moment to do
//! optional work?* — and Apollo was using it to answer a second one it never
//! asked: *is it acceptable to never record this?* Those come apart. A write
//! can be postponed; it cannot be postponed forever.
//!
//! Two places had already learned this the hard way:
//!
//! - `runtime_metrics.json` stopped being written for 28 minutes because the
//!   budget was `Protected`. The file did not vanish, it went stale in
//!   silence, and every reader — dashboard, `apollo-optimizerctl`, the deploy
//!   gate's post-deploy check — took old numbers for current ones.
//! - `learned_state.json` is still only written on a clean shutdown while the
//!   budget withholds persistence. Observed 2026-09-06: eleven boosts
//!   enrolled in memory, the daemon was killed, and the file came back
//!   byte-identical. Not a prediction about what a crash would cost — a
//!   measurement of what one did.
//!
//! So the budget sets the *cadence* and this type sets the *ceiling*. No
//! combination of flags can make a write never happen, and the contract test
//! says so in those words.
//!
//! Cheap enough for the hot path: one relaxed atomic load per check, no lock,
//! usable from a `static`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Monotonic milliseconds since first use, shared by every ceiling so they
/// agree on "now" without each keeping its own epoch.
fn epoch_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// How long a durable write may be deferred, in each of the two regimes.
#[derive(Debug)]
pub struct StalenessCeiling {
    nominal_ms: u64,
    constrained_ms: u64,
    /// Milliseconds since `epoch_ms`, or `0` for "never written". The sentinel
    /// makes the first check due, so a freshly started daemon publishes
    /// immediately instead of one interval later — which is exactly when
    /// somebody is watching.
    last_write_ms: AtomicU64,
}

impl StalenessCeiling {
    /// `constrained` must not be shorter than `nominal`; pressure widens the
    /// gap, it never tightens it.
    pub const fn new(nominal_ms: u64, constrained_ms: u64) -> Self {
        assert!(
            constrained_ms >= nominal_ms,
            "the constrained ceiling widens the gap; it cannot tighten it"
        );
        Self {
            nominal_ms,
            constrained_ms,
            last_write_ms: AtomicU64::new(0),
        }
    }

    /// Whether enough time has passed to write again.
    ///
    /// `unconstrained` is the budget's answer about optional work: `true` runs
    /// at the nominal cadence, `false` at the wider one. Neither can return
    /// `false` forever.
    pub fn due(&self, unconstrained: bool) -> bool {
        let last = self.last_write_ms.load(Ordering::Relaxed);
        if last == 0 {
            return true;
        }
        let gap = if unconstrained {
            self.nominal_ms
        } else {
            self.constrained_ms
        };
        epoch_ms().saturating_sub(last) >= gap
    }

    /// Call after the write actually lands. A write that failed should not
    /// reset the clock — the data is still stale.
    pub fn record(&self) {
        // 0 is the "never written" sentinel, so never store it.
        self.last_write_ms
            .store(epoch_ms().max(1), Ordering::Relaxed);
    }

    /// Longest a write can be withheld under any budget. For documentation
    /// and for the callers that publish their own ceiling as a metric.
    pub const fn worst_case_staleness_ms(&self) -> u64 {
        self.constrained_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_ceiling_is_due_immediately() {
        let c = StalenessCeiling::new(7_500, 30_000);
        assert!(c.due(true));
        assert!(
            c.due(false),
            "a daemon that never wrote is stale by definition"
        );
    }

    #[test]
    fn recording_a_write_starts_the_clock() {
        let c = StalenessCeiling::new(60_000, 120_000);
        c.record();
        assert!(!c.due(true));
        assert!(!c.due(false));
    }

    /// The property the whole type exists for: no budget answer suppresses a
    /// write indefinitely. This is the assertion that would have failed while
    /// `runtime_metrics.json` sat unwritten for 28 minutes.
    #[test]
    fn no_budget_answer_can_withhold_a_write_forever() {
        let c = StalenessCeiling::new(0, 0);
        c.record();
        for unconstrained in [true, false] {
            assert!(
                c.due(unconstrained),
                "with the gap elapsed, the write is due whatever the budget says"
            );
        }
    }

    #[test]
    fn pressure_widens_the_gap_and_never_narrows_it() {
        let c = StalenessCeiling::new(0, u64::MAX);
        c.record();
        assert!(c.due(true), "nominal gap of zero is always due");
        assert!(
            !c.due(false),
            "the constrained gap is the wider one, so it is not due yet"
        );
        assert_eq!(c.worst_case_staleness_ms(), u64::MAX);
    }
}
