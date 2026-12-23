//! Bounded native per-process follow-through for already executed boosts.
//!
//! A local applied receipt and an exact pre-dispatch PID birth are mandatory.
//! These measurements describe a process, not causal benefit or UI latency.
//! There is no new actuator and no process census or background worker.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::decision_ledger::{
    DecisionId, ExecutionDisposition, NativeProcessResponse, ReceiptAttribution,
    ResolvedDecisionEpisode,
};
use apollo_engine::engine::proc_taskinfo::{get_task_info, TaskInfo};
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::telemetry_medallion::actuator_action_key;
use apollo_engine::engine::types::RootAction;

const MAX_ISSUES_PER_CYCLE: usize = 4;
const MAX_PENDING: usize = 32;
const OBSERVE_AFTER: Duration = Duration::from_secs(5);
const MAX_AGE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerScope {
    pub daemon_epoch: u64,
    pub capability_revision: u64,
    pub workload_id: u64,
}

impl OwnerScope {
    pub fn valid(self) -> bool {
        self.daemon_epoch != 0 && self.capability_revision != 0 && self.workload_id != 0
    }
}

#[derive(Clone, Copy, Debug)]
struct ProcessSample {
    user_ns: u64,
    system_ns: u64,
    resident_bytes: u64,
}

impl ProcessSample {
    fn from_task(info: TaskInfo) -> Option<Self> {
        Some(Self {
            user_ns: info.total_user_ns,
            system_ns: info.total_system_ns,
            resident_bytes: info.resident_size,
        })
    }
}

#[derive(Clone, Debug)]
pub struct PreSample {
    action_key: String,
    target: String,
    pid: u32,
    name: String,
    start_sec: u64,
    start_usec: u64,
    cycle: u64,
    scope: OwnerScope,
    measured_at: Instant,
    sample: ProcessSample,
}

#[derive(Clone, Debug)]
struct Pending {
    decision_id: DecisionId,
    pre: PreSample,
    confirmed_at: Instant,
}

#[derive(Default)]
pub struct NativeProcessResponseTracker {
    pending: VecDeque<Pending>,
    pub measured_total: u64,
    pub censored_total: u64,
}

fn read_process_sample(
    pid: u32,
    name: &str,
    start_sec: u64,
    start_usec: u64,
) -> Option<ProcessSample> {
    if !ProcessIdentity::verify(pid, Some(name), start_sec, start_usec) {
        return None;
    }
    let sample = ProcessSample::from_task(get_task_info(pid)?)?;
    // Recheck after the Mach call; no sample may cross an observed PID recycle.
    ProcessIdentity::verify(pid, Some(name), start_sec, start_usec).then_some(sample)
}

impl NativeProcessResponseTracker {
    pub fn capture_pre(
        actions: &[RootAction],
        scope: Option<OwnerScope>,
        cycle: u64,
        dry_run: bool,
    ) -> Vec<PreSample> {
        Self::capture_pre_with(actions, scope, cycle, dry_run, read_process_sample)
    }

    fn capture_pre_with(
        actions: &[RootAction],
        scope: Option<OwnerScope>,
        cycle: u64,
        dry_run: bool,
        mut probe: impl FnMut(u32, &str, u64, u64) -> Option<ProcessSample>,
    ) -> Vec<PreSample> {
        let Some(scope) = scope.filter(|scope| scope.valid() && cycle > 0 && !dry_run) else {
            return Vec::new();
        };
        let mut captured = Vec::with_capacity(MAX_ISSUES_PER_CYCLE);
        let mut attempted = 0usize;
        let mut identities = Vec::with_capacity(MAX_ISSUES_PER_CYCLE);
        for action in actions {
            let RootAction::BoostProcess {
                pid,
                name,
                start_sec,
                start_usec,
                decision_reason: DecisionReason::CausalInference,
                ..
            } = action
            else {
                continue;
            };
            if *pid == 0 || *start_sec == 0 {
                continue;
            }
            let identity = (*pid, *start_sec, *start_usec);
            if identities.contains(&identity) {
                continue;
            }
            if attempted == MAX_ISSUES_PER_CYCLE {
                break;
            }
            attempted += 1;
            identities.push(identity);
            let Some(action_key) = actuator_action_key(action) else {
                continue;
            };
            let Some(sample) = probe(*pid, name, *start_sec, *start_usec) else {
                continue;
            };
            captured.push(PreSample {
                action_key,
                target: format!("{name}:pid:{pid}"),
                pid: *pid,
                name: name.clone(),
                start_sec: *start_sec,
                start_usec: *start_usec,
                cycle,
                scope,
                measured_at: Instant::now(),
                sample,
            });
        }
        captured
    }

    /// No unconfirmed or blocked offer can open a measured process window.
    pub fn open_confirmed(
        &mut self,
        pre_samples: Vec<PreSample>,
        outcomes: &[ResolvedDecisionEpisode],
        scope: Option<OwnerScope>,
    ) {
        let Some(scope) = scope.filter(|scope| scope.valid()) else {
            return;
        };
        for pre in pre_samples {
            if pre.scope != scope {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            }
            let Some(episode) = outcomes.iter().find(|episode| {
                episode.envelope.proposed_cycle == pre.cycle
                    && episode.envelope.action_key == pre.action_key
                    && episode.envelope.target == pre.target
                    && episode
                        .envelope
                        .native_host_prediction
                        .is_some_and(|host| {
                            host.daemon_epoch == scope.daemon_epoch
                                && host.capability_revision == scope.capability_revision
                                && host.workload_id == scope.workload_id
                        })
                    && matches!(
                        episode.envelope.unified_intent.as_ref(),
                        Some(apollo_engine::engine::cognitive_contract::UnifiedIntent::ProcessBoost(intent))
                            if intent.target.pid == pre.pid
                                && intent.target.start_sec == pre.start_sec
                                && intent.target.start_usec == pre.start_usec
                                && intent.rationale.decision_reason == DecisionReason::CausalInference
                    )
                    && episode.envelope.lifecycle
                        == apollo_engine::engine::decision_ledger::DecisionLifecycle::Applied
                    && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                        receipt.disposition == ExecutionDisposition::Applied
                            && matches!(
                                receipt.attribution.as_ref(),
                                Some(ReceiptAttribution::Local { source })
                                    if source == "actuation-broker"
                            )
                    })
            }) else {
                continue;
            };
            if self
                .pending
                .iter()
                .any(|pending| pending.decision_id == episode.id)
            {
                continue;
            }
            if self.pending.len() == MAX_PENDING {
                self.pending.pop_front();
                self.censored_total = self.censored_total.saturating_add(1);
            }
            self.pending.push_back(Pending {
                decision_id: episode.id,
                pre,
                confirmed_at: Instant::now(),
            });
        }
    }

    pub fn reset(&mut self) {
        self.censored_total = self
            .censored_total
            .saturating_add(self.pending.len() as u64);
        self.pending.clear();
    }

    /// A missing/changed owner cancels pending work even if no new boost was
    /// issued. Never carry observational authority over a wake or workload.
    pub fn observe(
        &mut self,
        scope: Option<OwnerScope>,
        cycle: u64,
        now: Instant,
    ) -> Vec<(DecisionId, NativeProcessResponse)> {
        self.observe_with(scope, cycle, now, |pre| {
            read_process_sample(pre.pid, &pre.name, pre.start_sec, pre.start_usec)
                .map(|sample| (sample, Instant::now()))
        })
    }

    fn observe_with(
        &mut self,
        scope: Option<OwnerScope>,
        cycle: u64,
        now: Instant,
        mut probe: impl FnMut(&PreSample) -> Option<(ProcessSample, Instant)>,
    ) -> Vec<(DecisionId, NativeProcessResponse)> {
        let Some(scope) = scope.filter(|scope| scope.valid()) else {
            self.reset();
            return Vec::new();
        };
        let mut results = Vec::with_capacity(MAX_ISSUES_PER_CYCLE);
        let mut attempts = 0usize;
        let length = self.pending.len();
        for _ in 0..length {
            let Some(pending) = self.pending.pop_front() else {
                break;
            };
            let Some(age) = now.checked_duration_since(pending.pre.measured_at) else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            let Some(confirmed_age) = now.checked_duration_since(pending.confirmed_at) else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            if pending.pre.scope != scope || age > MAX_AGE || cycle < pending.pre.cycle {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            }
            // An applied receipt enters this queue later *in its own cycle*.
            // It is pending, not censored, until a genuinely future sample.
            if cycle == pending.pre.cycle
                || age < OBSERVE_AFTER
                || confirmed_age < OBSERVE_AFTER
                || attempts >= MAX_ISSUES_PER_CYCLE
            {
                self.pending.push_back(pending);
                continue;
            }
            attempts += 1;
            let Some((after, sampled_at)) = probe(&pending.pre) else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            let Some(actual_age) = sampled_at.checked_duration_since(pending.pre.measured_at)
            else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            let Some(actual_confirmed_age) =
                sampled_at.checked_duration_since(pending.confirmed_at)
            else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            if !(OBSERVE_AFTER..=MAX_AGE).contains(&actual_age)
                || !(OBSERVE_AFTER..=MAX_AGE).contains(&actual_confirmed_age)
            {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            }
            let Some(cpu_time_delta_ns) = after
                .user_ns
                .checked_sub(pending.pre.sample.user_ns)
                .and_then(|user| {
                    after
                        .system_ns
                        .checked_sub(pending.pre.sample.system_ns)
                        .and_then(|system| user.checked_add(system))
                })
            else {
                self.censored_total = self.censored_total.saturating_add(1);
                continue;
            };
            let response = NativeProcessResponse {
                daemon_epoch: scope.daemon_epoch,
                capability_revision: scope.capability_revision,
                workload_id: scope.workload_id,
                source_cycle: pending.pre.cycle,
                observed_cycle: cycle,
                pid: pending.pre.pid,
                start_sec: pending.pre.start_sec,
                start_usec: pending.pre.start_usec,
                elapsed_ms: actual_age.as_millis().min(u128::from(u32::MAX)) as u32,
                cpu_time_delta_ns,
                rss_before_bytes: pending.pre.sample.resident_bytes,
                rss_after_bytes: after.resident_bytes,
            };
            if let Some(response) = response.bounded() {
                results.push((pending.decision_id, response));
            } else {
                self.censored_total = self.censored_total.saturating_add(1);
            }
        }
        results
    }

    /// Count only ledger-accepted results as measured. Evicted/incorrect
    /// DecisionIds are censored, even if the Mach sample itself was valid.
    pub fn acknowledge_response(&mut self, accepted: bool) {
        if accepted {
            self.measured_total = self.measured_total.saturating_add(1);
        } else {
            self.censored_total = self.censored_total.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::decision_ledger::{
        ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger, NativeHostPrediction,
    };

    fn scope() -> OwnerScope {
        OwnerScope {
            daemon_epoch: 82,
            capability_revision: 7,
            workload_id: 44,
        }
    }

    fn sample(now: Instant) -> PreSample {
        PreSample {
            action_key: "boost:Editor".into(),
            target: "Editor:pid:123".into(),
            pid: 123,
            name: "Editor".into(),
            start_sec: 55,
            start_usec: 0,
            cycle: 10,
            scope: scope(),
            measured_at: now,
            sample: ProcessSample {
                user_ns: 1_000_000_000,
                system_ns: 1_000_000_000,
                resident_bytes: 700_000_000,
            },
        }
    }

    fn applied_event(outcome: ActuatorDecisionOutcome) -> ResolvedDecisionEpisode {
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        let action = RootAction::BoostProcess {
            pid: 123,
            name: "Editor".into(),
            reason: "native-response".into(),
            decision_reason: DecisionReason::CausalInference,
            start_sec: 55,
            start_usec: 0,
        };
        let mut event =
            apollo_engine::engine::execute_actions::decision_event_for_root_action_from(
                &action,
                outcome,
                "actuation-broker",
                "kernel response".to_string(),
            )
            .with_native_host_prediction(NativeHostPrediction {
                daemon_epoch: 82,
                capability_revision: 7,
                workload_id: 44,
                source_cycle: 10,
                observed_cpu_fraction: 0.72,
                ..NativeHostPrediction::default()
            });
        event.set_cycle(10);
        events.push(event);
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    #[test]
    fn only_applied_receipt_owns_process_follow_through() {
        let at = Instant::now();
        let mut tracker = NativeProcessResponseTracker::default();
        for outcome in [
            ActuatorDecisionOutcome::Blocked,
            ActuatorDecisionOutcome::NoOp,
            ActuatorDecisionOutcome::Failed,
        ] {
            tracker.open_confirmed(vec![sample(at)], &[applied_event(outcome)], Some(scope()));
        }
        assert_eq!(tracker.pending.len(), 0);
        tracker.open_confirmed(
            vec![sample(at)],
            &[applied_event(ActuatorDecisionOutcome::Applied)],
            Some(scope()),
        );
        assert_eq!(tracker.pending.len(), 1);
        // Duplicate replay has no second measurement authority.
        tracker.open_confirmed(
            vec![sample(at)],
            &[applied_event(ActuatorDecisionOutcome::Applied)],
            Some(scope()),
        );
        assert_eq!(tracker.pending.len(), 1);
    }

    #[test]
    fn native_response_requires_elapsed_window_and_exact_owner() {
        let at = Instant::now();
        let mut tracker = NativeProcessResponseTracker::default();
        tracker.pending.push_back(Pending {
            decision_id: DecisionId(91),
            pre: sample(at),
            confirmed_at: at,
        });
        let post = ProcessSample {
            user_ns: 3_000_000_000,
            system_ns: 1_000_000_000,
            resident_bytes: 740_000_000,
        };
        assert!(tracker
            .observe_with(Some(scope()), 11, at + Duration::from_secs(4), |_| {
                Some((post, at + Duration::from_secs(4)))
            })
            .is_empty());
        assert_eq!(tracker.pending.len(), 1);
        assert!(tracker
            .observe_with(Some(scope()), 10, at + Duration::from_millis(100), |_| {
                panic!("same-cycle cannot observe post-action sample")
            })
            .is_empty());
        assert_eq!(tracker.pending.len(), 1);
        let measured = tracker.observe_with(Some(scope()), 12, at + Duration::from_secs(5), |_| {
            Some((post, at + Duration::from_secs(5)))
        });
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0].0, DecisionId(91));
        assert_eq!(measured[0].1.cpu_time_delta_ns, 2_000_000_000);
        assert_eq!(measured[0].1.rss_after_bytes, 740_000_000);
        assert_eq!(tracker.pending.len(), 0);
        assert_eq!(tracker.measured_total, 0);
        tracker.acknowledge_response(true);
        assert_eq!(tracker.measured_total, 1);
        assert!(tracker
            .observe_with(Some(scope()), 13, at + Duration::from_secs(6), |_| {
                Some((post, at + Duration::from_secs(6)))
            })
            .is_empty());
    }

    #[test]
    fn reset_scope_stale_missing_and_counter_reset_censor_without_forging_zero() {
        let at = Instant::now();
        for (owner, clock, measured) in [
            (None, at + Duration::from_secs(5), Some(3_000_000_000)),
            (
                Some(OwnerScope {
                    capability_revision: 8,
                    ..scope()
                }),
                at + Duration::from_secs(5),
                Some(3_000_000_000),
            ),
            (
                Some(scope()),
                at + Duration::from_secs(11),
                Some(3_000_000_000),
            ),
            (Some(scope()), at + Duration::from_secs(5), None),
            (
                Some(scope()),
                at + Duration::from_secs(5),
                Some(500_000_000),
            ),
        ] {
            let mut tracker = NativeProcessResponseTracker::default();
            tracker.pending.push_back(Pending {
                decision_id: DecisionId(92),
                pre: sample(at),
                confirmed_at: at,
            });
            let got = tracker.observe_with(owner, 12, clock, |_| {
                measured.map(|user_ns| {
                    (
                        ProcessSample {
                            user_ns,
                            system_ns: 1_000_000_000,
                            resident_bytes: 700_000_000,
                        },
                        clock,
                    )
                })
            });
            assert!(got.is_empty());
            assert_eq!(tracker.pending.len(), 0);
            assert_eq!(tracker.censored_total, 1);
        }
    }

    #[test]
    fn actual_applied_horizon_and_separate_cpu_counters_are_required() {
        let at = Instant::now();
        let mut tracker = NativeProcessResponseTracker::default();
        tracker.pending.push_back(Pending {
            decision_id: DecisionId(93),
            pre: sample(at),
            confirmed_at: at + Duration::from_secs(2),
        });
        let good = ProcessSample {
            user_ns: 3_000_000_000,
            system_ns: 1_000_000_000,
            resident_bytes: 710_000_000,
        };
        assert!(tracker
            .observe_with(Some(scope()), 12, at + Duration::from_secs(5), |_| {
                panic!("must not sample before 5 seconds after actual applied confirmation")
            })
            .is_empty());
        assert_eq!(tracker.pending.len(), 1);
        let wrong = ProcessSample {
            user_ns: 3_000_000_000,
            system_ns: 900_000_000,
            resident_bytes: 710_000_000,
        };
        assert!(tracker
            .observe_with(Some(scope()), 13, at + Duration::from_secs(7), |_| {
                Some((wrong, at + Duration::from_secs(7)))
            })
            .is_empty());
        assert_eq!(tracker.censored_total, 1);
        tracker.pending.push_back(Pending {
            decision_id: DecisionId(94),
            pre: sample(at),
            confirmed_at: at + Duration::from_secs(2),
        });
        let measured = tracker.observe_with(Some(scope()), 13, at + Duration::from_secs(7), |_| {
            Some((good, at + Duration::from_secs(7)))
        });
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0].1.elapsed_ms, 7_000);
    }

    #[test]
    fn failing_native_probes_are_bounded_per_cycle() {
        let at = Instant::now();
        let mut tracker = NativeProcessResponseTracker::default();
        for id in 1..=8 {
            tracker.pending.push_back(Pending {
                decision_id: DecisionId(id),
                pre: sample(at),
                confirmed_at: at,
            });
        }
        let mut attempts = 0;
        assert!(tracker
            .observe_with(Some(scope()), 11, at + Duration::from_secs(5), |_| {
                attempts += 1;
                None
            })
            .is_empty());
        assert_eq!(attempts, MAX_ISSUES_PER_CYCLE);
        assert_eq!(tracker.censored_total, 4);
        assert_eq!(tracker.pending.len(), 4);
        tracker.acknowledge_response(false);
        assert_eq!(tracker.censored_total, 5);
        assert_eq!(tracker.measured_total, 0);
    }

    #[test]
    fn failed_pre_samples_and_repeated_pids_do_not_exhaust_the_host() {
        let mut actions = Vec::new();
        for pid in [100, 100, 101, 102, 103, 104, 105] {
            actions.push(RootAction::BoostProcess {
                pid,
                name: format!("App{pid}"),
                reason: "optional".into(),
                decision_reason: DecisionReason::CausalInference,
                start_sec: 55,
                start_usec: 0,
            });
        }
        let mut attempts = 0;
        let captured = NativeProcessResponseTracker::capture_pre_with(
            &actions,
            Some(scope()),
            10,
            false,
            |_, _, _, _| {
                attempts += 1;
                None
            },
        );
        assert!(captured.is_empty());
        assert_eq!(attempts, MAX_ISSUES_PER_CYCLE);
    }

    /// A single in-process contract trace joins the existing prediction gate,
    /// local broker-shaped terminal receipts, DecisionIds, and response
    /// tracking. Applied is *simulated*: no kernel mutations are made here.
    /// Native kernel sampling is verified separately below; real broker
    /// syscalls and TTL restore remain supervised field acceptance criteria.
    #[test]
    fn isolated_predictive_gate_receipt_response_trace_never_promotes_blocked() {
        use crate::daemon_dispatch_tick::{native_boost_should_defer, NativeBoostContext};
        use apollo_engine::engine::decision_ledger::DecisionLifecycle;
        use apollo_engine::engine::execute_actions::decision_event_for_root_action_from;

        let action = RootAction::BoostProcess {
            pid: 123,
            name: "Editor".into(),
            reason: "isolated predictor".into(),
            decision_reason: DecisionReason::CausalInference,
            start_sec: 55,
            start_usec: 0,
        };
        let host = NativeHostPrediction {
            daemon_epoch: scope().daemon_epoch,
            capability_revision: scope().capability_revision,
            workload_id: scope().workload_id,
            source_cycle: 10,
            observed_cpu_fraction: 0.70,
            selected_cpu_forecast_5s: Some(0.94),
            ..NativeHostPrediction::default()
        };
        let safe = NativeBoostContext {
            runtime_safe: true,
            pressure: 0.30,
            ..NativeBoostContext::default()
        };
        let mut ledger = DecisionLedger::new();
        let mut tracker = NativeProcessResponseTracker::default();
        let mut events = CycleDecisionEvents::default();
        assert!(native_boost_should_defer(&action, host, safe));
        let mut blocked = decision_event_for_root_action_from(
            &action,
            ActuatorDecisionOutcome::Blocked,
            "native-predictive-gate",
            "calibrated-cpu-headroom:discretionary-boost-withheld".into(),
        )
        .with_native_host_prediction(host);
        blocked.set_cycle(10);
        events.push(blocked);
        let blocked_episodes = ledger.ingest_cycle_events(&mut events);
        assert_eq!(blocked_episodes.len(), 1);
        assert_eq!(
            blocked_episodes[0].envelope.lifecycle,
            DecisionLifecycle::Blocked
        );
        tracker.open_confirmed(
            vec![sample(Instant::now())],
            &blocked_episodes,
            Some(scope()),
        );
        assert_eq!(
            tracker.pending.len(),
            0,
            "withheld action cannot open measurement"
        );
        assert!(blocked_episodes[0]
            .envelope
            .native_process_response
            .is_none());

        // Only an action that passes the gate may reach an actual broker.
        // This fixture fabricates its receipt without any privileged syscall.
        let permissible = NativeHostPrediction {
            observed_cpu_fraction: 0.40,
            selected_cpu_forecast_5s: Some(0.55),
            ..host
        };
        assert!(!native_boost_should_defer(&action, permissible, safe));
        let origin = Instant::now() - Duration::from_secs(6);
        let mut pre = sample(origin);
        pre.action_key = actuator_action_key(&action).expect("typed action key");
        pre.target = "Editor:pid:123".to_string();
        let mut applied = decision_event_for_root_action_from(
            &action,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "isolated simulated broker receipt, not executed in macOS".into(),
        )
        .with_native_host_prediction(permissible);
        applied.set_cycle(10);
        let mut accepted = CycleDecisionEvents::default();
        accepted.push(applied);
        let applied_episodes = ledger.ingest_cycle_events(&mut accepted);
        assert_eq!(applied_episodes.len(), 1);
        let applied_id = applied_episodes[0].id;
        assert_ne!(applied_id, blocked_episodes[0].id);
        tracker.open_confirmed(vec![pre], &applied_episodes, Some(scope()));
        assert_eq!(tracker.pending.len(), 1);

        // Deterministic five-second virtual horizon: measure the original
        // identity using injected counters. No fabricated *native* evidence.
        tracker.pending.front_mut().unwrap().confirmed_at = origin;
        let before_due =
            tracker.observe_with(Some(scope()), 11, origin + Duration::from_secs(4), |_| {
                panic!("a premature sample must not be acquired")
            });
        assert!(before_due.is_empty());
        let outcomes =
            tracker.observe_with(Some(scope()), 11, origin + Duration::from_secs(6), |_| {
                Some((
                    ProcessSample {
                        user_ns: 1_600_000_000,
                        system_ns: 1_100_000_000,
                        resident_bytes: 705_000_000,
                    },
                    origin + Duration::from_secs(6),
                ))
            });
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].0, applied_id);
        assert_eq!(outcomes[0].1.cpu_time_delta_ns, 700_000_000);
        assert_eq!(outcomes[0].1.elapsed_ms, 6_000);
        let attached = ledger.attach_native_process_response(outcomes[0].0, outcomes[0].1);
        tracker.acknowledge_response(attached);
        assert!(attached);
        assert_eq!(tracker.measured_total, 1);
        assert_eq!(tracker.pending.len(), 0);
        let applied_row = ledger
            .recent()
            .iter()
            .find(|row| row.id == applied_id)
            .unwrap();
        assert_eq!(
            applied_row.envelope.native_process_response,
            Some(outcomes[0].1)
        );
        assert!(
            applied_row.envelope.observed_outcome.is_none(),
            "CPU/RSS changes must not silently grant causal outcome or Gold"
        );
        let blocked_row = ledger
            .recent()
            .iter()
            .find(|row| row.id == blocked_episodes[0].id)
            .unwrap();
        assert!(blocked_row.envelope.native_process_response.is_none());
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored.recent().iter().any(|row| row.id == applied_id
            && row.envelope.native_process_response == Some(outcomes[0].1)));

        // A mismatched workload invalidates existing observational authority.
        tracker.open_confirmed(vec![sample(origin)], &applied_episodes, Some(scope()));
        tracker.observe_with(
            Some(OwnerScope {
                workload_id: 999,
                ..scope()
            }),
            11,
            origin + Duration::from_secs(6),
            |_| panic!("changed workload must censor"),
        );
        assert!(tracker.pending.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_native_kernel_self_process_probe_rejects_wrong_birth() {
        let pid = std::process::id();
        let identity = ProcessIdentity::from_pid(pid).expect("local process birth via libproc");
        let before =
            read_process_sample(pid, &identity.name, identity.start_sec, identity.start_usec)
                .expect("complete native Mach task info");
        let after =
            read_process_sample(pid, &identity.name, identity.start_sec, identity.start_usec)
                .expect("same PID and birth on second kernel read");
        assert!(after.user_ns >= before.user_ns);
        assert!(after.system_ns >= before.system_ns);
        assert!(before.resident_bytes > 0);
        assert!(read_process_sample(
            pid,
            &identity.name,
            identity.start_sec.saturating_sub(1),
            identity.start_usec,
        )
        .is_none());
        assert!(read_process_sample(
            pid,
            "deliberately-not-this-binary",
            identity.start_sec,
            identity.start_usec,
        )
        .is_none());
    }
}
