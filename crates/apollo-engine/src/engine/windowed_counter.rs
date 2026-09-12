//! Counters that can answer "lately", not only "ever".
//!
//! Every funnel counter in Apollo is a lifetime total, which cannot separate
//! "this stopped working an hour ago" from "this has always been rare". The
//! throttle investigation needed exactly that distinction and had to get it by
//! grouping the journal by day after the fact; the Lab's `would 2756 / open 0`
//! needed it and never got it at all.
//!
//! One minute per bucket, 120 buckets, so a 2h horizon costs 960 bytes and a
//! record is an array increment. Storing a timestamp per event was the
//! alternative and it does not survive 2,189 boosts in half an hour.

use serde::{Deserialize, Serialize};

/// Two hours at one bucket per minute — the longest horizon asked for.
const BUCKETS: usize = 120;

/// A bounded multi-horizon count.
///
/// `session` is since this process started. `lifetime` survives restores, so a
/// machine observed for weeks does not come back looking new.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowedCounter {
    #[serde(skip, default = "empty_buckets")]
    buckets: [u64; BUCKETS],
    #[serde(skip)]
    head: usize,
    /// Whole minutes since some fixed origin for whatever clock the caller
    /// uses. Only differences matter, so any monotonic source works.
    #[serde(skip)]
    head_minute: u64,
    #[serde(skip)]
    session: u64,
    #[serde(default)]
    lifetime: u64,
}

fn empty_buckets() -> [u64; BUCKETS] {
    [0; BUCKETS]
}

impl Default for WindowedCounter {
    fn default() -> Self {
        Self {
            buckets: empty_buckets(),
            head: 0,
            head_minute: 0,
            session: 0,
            lifetime: 0,
        }
    }
}

/// What a counter looked like at one instant, ready to publish.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowedSnapshot {
    pub last_5m: u64,
    pub last_30m: u64,
    pub last_2h: u64,
    pub session: u64,
    pub lifetime: u64,
}

impl WindowedCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Restore a lifetime total without inventing recent history.
    ///
    /// The windows stay empty on purpose: nothing is known about *when* those
    /// events happened, and spreading them across buckets would manufacture a
    /// rate that was never observed.
    pub fn with_lifetime(lifetime: u64) -> Self {
        Self {
            lifetime,
            ..Self::default()
        }
    }

    /// Record `count` events at `minute`.
    ///
    /// `minute` must not go backwards; a clock that does is treated as "no
    /// time passed" rather than rewinding the ring, because a rewind would
    /// double-count into buckets that were already summed.
    pub fn record(&mut self, minute: u64, count: u64) {
        self.advance_to(minute);
        self.buckets[self.head] = self.buckets[self.head].saturating_add(count);
        self.session = self.session.saturating_add(count);
        self.lifetime = self.lifetime.saturating_add(count);
    }

    /// Move the ring forward, clearing the minutes that were skipped.
    ///
    /// A gap longer than the ring clears it entirely instead of looping: the
    /// daemon can be asleep for hours, and walking a million buckets to reach
    /// the same empty state is work for nothing.
    pub fn advance_to(&mut self, minute: u64) {
        let elapsed = minute.saturating_sub(self.head_minute);
        if elapsed == 0 {
            return;
        }
        if elapsed as usize >= BUCKETS {
            self.buckets = empty_buckets();
            self.head = 0;
        } else {
            for _ in 0..elapsed {
                self.head = (self.head + 1) % BUCKETS;
                self.buckets[self.head] = 0;
            }
        }
        self.head_minute = minute;
    }

    /// Events in the last `minutes`, including the current partial minute.
    pub fn in_last(&self, minutes: usize) -> u64 {
        let span = minutes.min(BUCKETS);
        (0..span)
            .map(|back| self.buckets[(self.head + BUCKETS - back) % BUCKETS])
            .fold(0u64, |total, value| total.saturating_add(value))
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn lifetime(&self) -> u64 {
        self.lifetime
    }

    pub fn snapshot(&self) -> WindowedSnapshot {
        WindowedSnapshot {
            last_5m: self.in_last(5),
            last_30m: self.in_last(30),
            last_2h: self.in_last(BUCKETS),
            session: self.session,
            lifetime: self.lifetime,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_and_lifetime_are_different_questions() {
        let mut counter = WindowedCounter::new();
        counter.record(0, 100);
        // An hour later, nothing more happens.
        counter.advance_to(60);

        let snap = counter.snapshot();
        assert_eq!(snap.last_5m, 0, "nothing in the last five minutes");
        assert_eq!(snap.last_30m, 0, "nothing in the last half hour either");
        assert_eq!(snap.last_2h, 100, "but it did happen, within two hours");
        assert_eq!(snap.lifetime, 100);
    }

    #[test]
    fn a_stopped_counter_is_visible_as_stopped() {
        // The distinction the throttle investigation needed: a lifetime total
        // of 1,535 cannot say whether the last attempt was a minute ago or a
        // week ago, and that was the whole question.
        let mut counter = WindowedCounter::new();
        for minute in 0..10 {
            counter.record(minute, 10);
        }
        assert_eq!(counter.in_last(5), 50);
        counter.advance_to(200);
        assert_eq!(counter.in_last(5), 0, "it stopped, and that is now visible");
        assert_eq!(counter.lifetime(), 100, "without losing that it happened");
    }

    #[test]
    fn a_long_gap_clears_rather_than_walks() {
        let mut counter = WindowedCounter::new();
        counter.record(0, 7);
        counter.advance_to(u64::MAX / 2);
        assert_eq!(counter.in_last(BUCKETS), 0);
        assert_eq!(counter.lifetime(), 7);
    }

    #[test]
    fn a_clock_that_goes_backwards_does_not_rewind_the_ring() {
        let mut counter = WindowedCounter::new();
        counter.record(50, 3);
        counter.record(10, 4); // backwards
        assert_eq!(
            counter.in_last(1),
            7,
            "both land in the current bucket rather than reopening a summed one"
        );
        assert_eq!(counter.lifetime(), 7);
    }

    #[test]
    fn a_restored_lifetime_does_not_invent_a_recent_rate() {
        let counter = WindowedCounter::with_lifetime(5_000);
        let snap = counter.snapshot();
        assert_eq!(snap.lifetime, 5_000);
        assert_eq!(snap.last_5m, 0);
        assert_eq!(snap.session, 0, "this process has seen none of them");
    }

    #[test]
    fn windows_are_nested_by_construction() {
        let mut counter = WindowedCounter::new();
        for minute in 0..90 {
            counter.record(minute, 1);
        }
        let snap = counter.snapshot();
        assert!(snap.last_5m <= snap.last_30m);
        assert!(snap.last_30m <= snap.last_2h);
        assert!(snap.last_2h <= snap.session);
        assert!(snap.session <= snap.lifetime);
    }
}
