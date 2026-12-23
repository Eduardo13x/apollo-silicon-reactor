use std::{collections::VecDeque, sync::Mutex};

use apollo_engine::engine::context_agent::ForegroundActivation;
use apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::types::NativeFocusMetrics;
use apollo_engine::engine::webflow_types::{
    OpaqueId, ProducerKind, WebFlowEvent, WebFlowPhase, WebFlowSource, WEBFLOW_SCHEMA_VERSION,
};

const INPUT_WAKE_SPACING_NS: u64 = 250_000_000;
const MAX_BROWSER_SESSIONS: usize = 8;
type FocusIdentity = (libc::uid_t, u32, u64, u64);
type WebIdentity = (libc::uid_t, OpaqueId);

fn is_navigation_start(event: &WebFlowEvent) -> bool {
    event.schema_version == WEBFLOW_SCHEMA_VERSION
        && event.producer_kind == ProducerKind::ChromiumExtension
        && event.source == WebFlowSource::ExtensionLifecycle
        && event.phase == WebFlowPhase::Started
}

#[derive(Default)]
struct Inbox {
    detector: Option<std::sync::Weak<apollo_engine::engine::foreground::ForegroundDetector>>,
    latest_ns: u64,
    pending: Option<(libc::uid_t, ForegroundActivation)>,
    focus: Option<(libc::uid_t, ForegroundActivation)>,
    navigation: Option<(libc::uid_t, u64)>,
    last_target: Option<FocusIdentity>,
    web_sequences: VecDeque<(WebIdentity, u64, OpaqueId)>,
    last_input_wake_ns: Option<u64>,
    metrics: NativeFocusMetrics,
}

impl Inbox {
    fn offer(
        &mut self,
        uid: libc::uid_t,
        event: ForegroundActivation,
        now: u64,
        owned: bool,
    ) -> Option<bool> {
        self.metrics.received = self.metrics.received.saturating_add(1);
        if !event.is_fresh(now) {
            self.metrics.stale = self.metrics.stale.saturating_add(1);
            return None;
        }
        if event.event_ns <= self.latest_ns {
            self.metrics.out_of_order = self.metrics.out_of_order.saturating_add(1);
            return None;
        }
        self.latest_ns = event.event_ns;
        if self.pending.is_some() {
            self.metrics.superseded = self.metrics.superseded.saturating_add(1);
        }
        if owned {
            self.metrics.eligible = self.metrics.eligible.saturating_add(1);
        } else {
            self.metrics.no_owned_effect = self.metrics.no_owned_effect.saturating_add(1);
        }
        self.pending = owned.then_some((uid, event));
        let target = (uid, event.pid, event.start_sec, event.start_usec);
        let changed = self.last_target.replace(target) != Some(target);
        // Revoke the previous observation at ingress, including a recycled PID.
        // Only the independent reader can publish the new foreground.
        if changed {
            if let Some(detector) = self.detector.as_ref().and_then(std::sync::Weak::upgrade) {
                detector.invalidate();
            }
        }
        if changed || self.focus.is_some() {
            if let Some((_, replaced)) = self.focus.replace((uid, event)) {
                if replaced.is_fresh(now) {
                    self.metrics.policy_superseded =
                        self.metrics.policy_superseded.saturating_add(1);
                } else {
                    self.metrics.policy_expired = self.metrics.policy_expired.saturating_add(1);
                }
            }
        }
        let interactive_wake = changed && self.allow_input_wake(now);
        if interactive_wake {
            self.metrics.interactive_wakes = self.metrics.interactive_wakes.saturating_add(1);
        }
        Some(owned || interactive_wake)
    }

    fn allow_input_wake(&mut self, now: u64) -> bool {
        if self
            .last_input_wake_ns
            .is_some_and(|last| now.saturating_sub(last) < INPUT_WAKE_SPACING_NS)
        {
            return false;
        }
        self.last_input_wake_ns = Some(now);
        true
    }

    fn offer_navigation(&mut self, uid: libc::uid_t, event: &WebFlowEvent, now: u64) -> bool {
        if !is_navigation_start(event) {
            return false;
        }
        let identity = (uid, event.browser_session_id);
        if let Some(index) = self
            .web_sequences
            .iter()
            .position(|entry| entry.0 == identity)
        {
            let (_, sequence, navigation) = self.web_sequences[index];
            if event.sequence <= sequence || event.navigation_id == navigation {
                return false;
            }
            self.web_sequences.remove(index);
        } else if self.web_sequences.len() == MAX_BROWSER_SESSIONS {
            self.web_sequences.pop_front();
        }
        self.web_sequences
            .push_back((identity, event.sequence, event.navigation_id));
        self.navigation = Some((uid, now));
        if !self.allow_input_wake(now) {
            return false;
        }
        self.metrics.navigation_wakes = self.metrics.navigation_wakes.saturating_add(1);
        true
    }

    fn owns_live_input(&self, now: u64) -> bool {
        [self.pending, self.focus]
            .into_iter()
            .flatten()
            .any(|(_, event)| event.is_fresh(now))
            || self.navigation.is_some_and(|(_, at)| {
                now.checked_sub(at)
                    .is_some_and(|age| age <= ForegroundActivation::MAX_AGE_NS)
            })
    }

    fn qualify_policy_input(
        &mut self,
        (uid, event): (libc::uid_t, ForegroundActivation),
        now: u64,
        console: Option<libc::uid_t>,
    ) -> Option<(libc::uid_t, ForegroundActivation)> {
        if now == 0 || console != Some(uid) {
            self.metrics.policy_unmatched = self.metrics.policy_unmatched.saturating_add(1);
        } else if !event.is_fresh(now) {
            self.metrics.policy_expired = self.metrics.policy_expired.saturating_add(1);
        } else {
            return Some((uid, event));
        }
        None
    }

    fn observe_policy(&mut self, event: ForegroundActivation, now: u64, identity: FocusIdentity) {
        let (_, pid, start_sec, start_usec) = identity;
        if now != 0 && !event.is_fresh(now) {
            self.metrics.policy_expired = self.metrics.policy_expired.saturating_add(1);
        } else if self.latest_ns != event.event_ns {
            self.metrics.policy_superseded = self.metrics.policy_superseded.saturating_add(1);
        } else if now == 0
            || self.last_target != Some(identity)
            || (pid, start_sec, start_usec) != (event.pid, event.start_sec, event.start_usec)
        {
            self.metrics.policy_unmatched = self.metrics.policy_unmatched.saturating_add(1);
        } else {
            self.metrics.policy_samples = self.metrics.policy_samples.saturating_add(1);
            self.metrics.last_activation_to_policy_us = Some((now - event.event_ns) / 1_000);
        }
    }
}

static INBOX: Mutex<Inbox> = Mutex::new(Inbox {
    detector: None,
    latest_ns: 0,
    pending: None,
    focus: None,
    navigation: None,
    last_target: None,
    web_sequences: VecDeque::new(),
    last_input_wake_ns: None,
    metrics: NativeFocusMetrics::EMPTY,
});

pub(super) fn bind_detector(
    detector: &std::sync::Arc<apollo_engine::engine::foreground::ForegroundDetector>,
) {
    INBOX.lock_recover().detector = Some(std::sync::Arc::downgrade(detector));
}

pub(super) fn offer(state: &SharedState, uid: libc::uid_t, event: ForegroundActivation) -> bool {
    let now = shared_host_monotonic_ns().unwrap_or(0);
    let owned = event.is_fresh(now)
        && super::daemon_resource_interrupt_tick::owns_focus_migration(
            state,
            event.pid,
            (event.start_sec, event.start_usec),
        );
    let (lock, ready) = &*state.cycle_condvar;
    let mut wake = lock.lock_recover();
    match INBOX.lock_recover().offer(uid, event, now, owned) {
        Some(should_wake) => {
            if should_wake {
                *wake = true;
                ready.notify_one();
            }
            true
        }
        None => false,
    }
}

pub(super) fn notify_navigation(state: &SharedState, uid: libc::uid_t, event: &WebFlowEvent) {
    if !is_navigation_start(event) {
        return;
    }
    let Some(now) = shared_host_monotonic_ns() else {
        return;
    };
    let (lock, ready) = &*state.cycle_condvar;
    let mut wake = lock.lock_recover();
    if INBOX.lock_recover().offer_navigation(uid, event, now) {
        *wake = true;
        ready.notify_one();
    }
}

pub(super) fn pending() -> bool {
    shared_host_monotonic_ns().is_some_and(|now| INBOX.lock_recover().owns_live_input(now))
}

/// A hint can only revoke a cached observation. The event still has to pass
/// the normal console, identity and freshness checks in take_for_cycle.
pub(super) fn pending_focus_pid() -> Option<u32> {
    INBOX
        .lock_recover()
        .focus
        .map(|(_, activation)| activation.pid)
}

pub(super) fn take_for_cycle() -> Option<(libc::uid_t, ForegroundActivation)> {
    let (focus, navigation) = {
        let mut inbox = INBOX.lock_recover();
        (inbox.focus.take(), inbox.navigation.take())
    };
    if focus.is_none() && navigation.is_none() {
        return None;
    }
    let now = shared_host_monotonic_ns().unwrap_or(0);
    let console = super::socket_handler::active_console_uid();
    let mut inbox = INBOX.lock_recover();
    if let Some(age) = navigation
        .filter(|(uid, _)| Some(*uid) == console)
        .and_then(|(_, at)| now.checked_sub(at))
        .filter(|&age| age <= ForegroundActivation::MAX_AGE_NS)
    {
        inbox.metrics.last_navigation_ingress_to_cycle_us = Some(age / 1_000);
    }
    focus.and_then(|activation| inbox.qualify_policy_input(activation, now, console))
}

pub(super) fn record_policy_arrival(
    (uid, event): (libc::uid_t, ForegroundActivation),
    foreground_pid: Option<u32>,
) {
    let now = shared_host_monotonic_ns().unwrap_or(0);
    let (sec, usec) = if event.is_fresh(now)
        && foreground_pid == Some(event.pid)
        && super::socket_handler::active_console_uid() == Some(uid)
    {
        apollo_engine::engine::daemon_helpers::pid_start_time(event.pid)
    } else {
        (0, 0)
    };
    INBOX
        .lock_recover()
        .observe_policy(event, now, (uid, event.pid, sec, usec));
}

pub(super) fn discard_input() {
    let mut inbox = INBOX.lock_recover();
    inbox.focus = None;
    inbox.navigation = None;
    inbox.last_target = None;
    inbox.metrics.last_activation_to_policy_us = None;
    inbox.metrics.last_navigation_ingress_to_cycle_us = None;
}

pub(super) fn discard_pending() {
    let mut inbox = INBOX.lock_recover();
    if inbox.pending.take().is_some() {
        inbox.metrics.cancelled = inbox.metrics.cancelled.saturating_add(1);
    }
}

pub(super) fn still_current(event: ForegroundActivation) -> bool {
    INBOX.lock_recover().latest_ns == event.event_ns
}

pub(super) fn take() -> Option<ForegroundActivation> {
    let (uid, event) = INBOX.lock_recover().pending.take()?;
    if !shared_host_monotonic_ns().is_some_and(|now| event.is_fresh(now)) {
        record(|m| &mut m.stale);
        return None;
    }
    if super::socket_handler::active_console_uid() != Some(uid) {
        record(|m| &mut m.cancelled);
        return None;
    }
    Some(event)
}

pub(super) fn record(field: impl FnOnce(&mut NativeFocusMetrics) -> &mut u64) {
    let mut inbox = INBOX.lock_recover();
    let slot = field(&mut inbox.metrics);
    *slot = slot.saturating_add(1);
}

pub(super) fn status() -> NativeFocusMetrics {
    INBOX.lock_recover().metrics
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_ns: u64) -> ForegroundActivation {
        ForegroundActivation {
            pid: 80,
            start_sec: 1,
            start_usec: 10,
            event_ns,
        }
    }

    #[test]
    fn a_fresh_focus_without_owned_effect_still_wakes_the_cycle() {
        let mut inbox = Inbox::default();
        assert_eq!(inbox.offer(501, event(100), 105, false), Some(true));
        assert!(inbox.pending.is_none(), "focus must not invent a restore");
        assert!(inbox.owns_live_input(105));
        assert!(!inbox.owns_live_input(101 + ForegroundActivation::MAX_AGE_NS));
        assert_eq!(inbox.metrics.interactive_wakes, 1);
        assert_eq!(inbox.offer(501, event(200), 205, false), Some(false));
        assert_eq!(inbox.offer(501, event(199), 205, true), None);
        let next = ForegroundActivation {
            pid: 90,
            ..event(300)
        };
        assert_eq!(inbox.offer(501, next, 305, false), Some(false));
        assert_eq!(inbox.focus.map(|(_, focus)| focus), Some(next));
        assert!(inbox.pending.is_none());
    }

    #[test]
    fn only_distinct_v2_navigation_starts_wake_and_share_the_focus_rate_limit() {
        let mut inbox = Inbox::default();
        let mut nav = WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: OpaqueId::new([1; 16]).unwrap(),
            tab_session_id: OpaqueId::new([2; 16]).unwrap(),
            navigation_id: OpaqueId::new([3; 16]).unwrap(),
            sequence: 1,
            phase: WebFlowPhase::Vitals,
            source: WebFlowSource::ExtensionLifecycle,
            site_bucket: None,
            metrics: Default::default(),
            transport: Default::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: None,
            bridge_version: None,
            feature_capabilities: Default::default(),
        };
        assert!(!inbox.offer_navigation(501, &nav, 100));
        assert!(inbox.navigation.is_none());
        nav.phase = WebFlowPhase::Started;
        assert!(inbox.offer_navigation(501, &nav, 100));
        assert!(!inbox.offer_navigation(501, &nav, 100 + INPUT_WAKE_SPACING_NS));
        assert_eq!(inbox.offer(501, event(101), 102, false), Some(false));
        nav.sequence = 2;
        nav.navigation_id = OpaqueId::new([4; 16]).unwrap();
        assert!(!inbox.offer_navigation(501, &nav, 105));
        assert_eq!(inbox.navigation, Some((501, 105)));
        nav.sequence = 3;
        nav.navigation_id = OpaqueId::new([5; 16]).unwrap();
        assert!(inbox.offer_navigation(501, &nav, 100 + INPUT_WAKE_SPACING_NS));
        nav.sequence = 1;
        assert!(!inbox.offer_navigation(501, &nav, 100 + 2 * INPUT_WAKE_SPACING_NS));
        assert_eq!(inbox.metrics.navigation_wakes, 2);
    }

    #[test]
    fn policy_latency_needs_the_current_focus_exact_birth_and_console() {
        let mut inbox = Inbox::default();
        let focus = event(10_000_000);
        inbox.offer(501, focus, 10_001_000, false);
        inbox.observe_policy(focus, 20_000_000, (501, focus.pid, 99, focus.start_usec));
        inbox.observe_policy(
            focus,
            20_000_000,
            (502, focus.pid, focus.start_sec, focus.start_usec),
        );
        assert_eq!(inbox.metrics.last_activation_to_policy_us, None);
        let owner = (501, focus.pid, focus.start_sec, focus.start_usec);
        inbox.observe_policy(
            focus,
            focus.event_ns + ForegroundActivation::MAX_AGE_NS + 1,
            owner,
        );
        assert_eq!(inbox.metrics.policy_samples, 0);
        assert_eq!(inbox.metrics.policy_expired, 1);
        assert_eq!(inbox.metrics.policy_unmatched, 2);
        inbox.observe_policy(focus, 20_000_000, owner);
        assert_eq!(inbox.metrics.last_activation_to_policy_us, Some(10_000));
        inbox.offer(501, event(21_000_000), 21_000_000, false);
        inbox.observe_policy(focus, 22_000_000, owner);
        assert_eq!(inbox.metrics.policy_samples, 1);
        assert!(inbox.metrics.policy_superseded > 0);
    }

    #[test]
    fn expired_queued_focus_is_counted_without_becoming_a_policy_sample() {
        let mut inbox = Inbox::default();
        let activation = event(100);
        inbox.offer(501, activation, 100, false);
        let queued = inbox.focus.take().unwrap();
        assert_eq!(
            inbox.qualify_policy_input(queued, 101 + ForegroundActivation::MAX_AGE_NS, Some(501)),
            None
        );
        assert_eq!(inbox.metrics.policy_expired, 1);
        assert_eq!(inbox.metrics.policy_samples, 0);
    }

    #[test]
    fn inbox_keeps_only_latest_and_unowned_focus_clears_pending_restore() {
        let mut inbox = Inbox::default();
        assert_eq!(inbox.offer(501, event(40), 45, true), Some(true));
        assert_eq!(inbox.offer(501, event(38), 45, false), None);
        assert_eq!(inbox.pending, Some((501, event(40))));
        assert_eq!(inbox.offer(501, event(43), 45, false), Some(false));
        assert_eq!(inbox.pending, None);
        assert_eq!(inbox.metrics.received, 3);
        assert_eq!(inbox.metrics.eligible, 1);
        assert_eq!(inbox.metrics.no_owned_effect, 1);
        assert_eq!(inbox.metrics.superseded, 1);
        assert_eq!(inbox.metrics.out_of_order, 1);
        assert_eq!(inbox.offer(501, event(43), 45, true), None);
        assert_eq!(inbox.offer(501, event(48), 45, true), None);
        assert_eq!(
            inbox.offer(
                501,
                event(46),
                46 + ForegroundActivation::MAX_AGE_NS + 1,
                true
            ),
            None
        );
    }
}
