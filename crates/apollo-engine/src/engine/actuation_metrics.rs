//! Session counters from actuator receipts, independent of cognitive proposals.

use serde::{Deserialize, Serialize};

use super::decision_ledger::{
    ActuatorDecisionOutcome, CycleDecisionEvents, ReceiptAttribution, ReversionReason,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RevertedReasons {
    pub ttl_expired: u64,
    pub justification_expired: u64,
    pub unknown: u64,
}

impl RevertedReasons {
    fn record(&mut self, reason: ReversionReason) {
        let count = match reason {
            ReversionReason::TtlExpired => &mut self.ttl_expired,
            ReversionReason::JustificationExpired => &mut self.justification_expired,
            ReversionReason::Unknown => &mut self.unknown,
        };
        *count = count.saturating_add(1);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppliedFamilies {
    pub boost: u64,
    pub qos: u64,
    pub io: u64,
    pub prewarm: u64,
    pub memory: u64,
    pub sysctl: u64,
    pub restore: u64,
    pub policy: u64,
    pub other: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockedReasons {
    /// Deprecated schema-v3 umbrella counter. On the first schema-v4 receipt,
    /// history moves to `legacy_resource_gate`; current producers use specific
    /// causes such as pressure, thermal, and stale telemetry.
    pub resource_gate: u64,
    #[serde(default)]
    pub legacy_resource_gate: u64,
    pub survival: u64,
    pub cooldown: u64,
    pub duplicate_equivalent: u64,
    pub unsupported_actuator: u64,
    pub already_satisfied: u64,
    pub budget: u64,
    pub thermal: u64,
    pub pressure: u64,
    pub safety: u64,
    pub causal_uncertainty: u64,
    pub insufficient_expected_gain: u64,
    pub policy: u64,
    pub stale_proposal: u64,
    pub materialization_incompatibility: u64,
    pub continuity: u64,
    pub resource_unknown: u64,
    pub other: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockedContexts {
    pub cognitive: u64,
    pub survival: u64,
    pub mechanical: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionFailureReasons {
    pub permission: u64,
    pub unavailable: u64,
    pub stale_precondition: u64,
    pub timeout: u64,
    pub syscall: u64,
    pub execution: u64,
    pub reconciliation: u64,
    pub other: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionFailureRetryability {
    pub retryable: u64,
    pub non_retryable: u64,
    pub unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CognitiveReceiptTotals {
    pub applied: u64,
    pub pending: u64,
    pub blocked: u64,
    pub failed: u64,
    pub no_op: u64,
    pub reverted: u64,
    pub rejected: u64,
    pub vetoed: u64,
    pub expired: u64,
}

impl CognitiveReceiptTotals {
    fn record(&mut self, outcome: ActuatorDecisionOutcome) {
        let counter = match outcome {
            ActuatorDecisionOutcome::Applied => &mut self.applied,
            ActuatorDecisionOutcome::Pending => &mut self.pending,
            ActuatorDecisionOutcome::Blocked => &mut self.blocked,
            ActuatorDecisionOutcome::Failed => &mut self.failed,
            ActuatorDecisionOutcome::NoOp => &mut self.no_op,
            ActuatorDecisionOutcome::Reverted => &mut self.reverted,
            ActuatorDecisionOutcome::Rejected => &mut self.rejected,
            ActuatorDecisionOutcome::Vetoed => &mut self.vetoed,
            ActuatorDecisionOutcome::Expired => &mut self.expired,
        };
        *counter = counter.saturating_add(1);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastExecutionFailure {
    pub target: String,
    pub action_family: String,
    pub actuator: String,
    pub operation: String,
    pub reason: String,
    pub errno: Option<i32>,
    pub error: String,
    pub precondition: String,
    pub gate: String,
    pub rollback_available: bool,
    pub post_observation_available: bool,
    pub retryability: String,
    /// Daemon cycle that recorded this failure. Zero until a failure is recorded.
    pub cycle: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutionFailureReasonClass {
    Permission,
    Unavailable,
    StalePrecondition,
    Timeout,
    Syscall,
    Execution,
    Reconciliation,
    Other,
}

impl ExecutionFailureReasonClass {
    fn classify(detail: &str) -> Self {
        let errno = extract_errno(detail);
        let detail = detail.to_ascii_lowercase();
        if matches!(errno, Some(libc::EPERM | libc::EACCES))
            || super::mach_qos::mach_error_errno(&detail) == libc::EPERM
            || [
                "eperm",
                "eacces",
                "permission",
                "operation not permitted",
                "denied",
                "sip",
                "restricted",
                "permanentlyblocked",
            ]
            .iter()
            .any(|needle| detail.contains(needle))
        {
            Self::Permission
        } else if [
            "unsupported",
            "unavailable",
            "not available",
            "missing capability",
            "no actuator",
        ]
        .iter()
        .any(|needle| detail.contains(needle))
        {
            Self::Unavailable
        } else if matches!(errno, Some(libc::ESRCH))
            || [
                "pid-recycled",
                "identity",
                "precondition",
                "process exited",
                "no such process",
                "no process found",
                "zombie",
                "esrch",
            ]
            .iter()
            .any(|needle| detail.contains(needle))
        {
            Self::StalePrecondition
        } else if detail.contains("timeout") || detail.contains("timed out") {
            Self::Timeout
        } else if detail.contains("reconcil") {
            Self::Reconciliation
        } else if detail.contains("errno")
            || detail.contains("syscall")
            || detail.contains("returned")
            || detail.contains("kernel")
        {
            Self::Syscall
        } else if detail.contains("failed")
            || detail.contains("no fallback")
            || detail.contains("fast-unfreeze receipt")
            || detail.contains("queue rejected")
            || detail.contains("worker unavailable")
        {
            Self::Execution
        } else if errno.is_some() {
            Self::Syscall
        } else {
            Self::Other
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Unavailable => "unavailable",
            Self::StalePrecondition => "stale-precondition",
            Self::Timeout => "timeout",
            Self::Syscall => "syscall",
            Self::Execution => "execution",
            Self::Reconciliation => "reconciliation",
            Self::Other => "other",
        }
    }

    fn record(self, counters: &mut ExecutionFailureReasons) {
        let counter = match self {
            Self::Permission => &mut counters.permission,
            Self::Unavailable => &mut counters.unavailable,
            Self::StalePrecondition => &mut counters.stale_precondition,
            Self::Timeout => &mut counters.timeout,
            Self::Syscall => &mut counters.syscall,
            Self::Execution => &mut counters.execution,
            Self::Reconciliation => &mut counters.reconciliation,
            Self::Other => &mut counters.other,
        };
        *counter = counter.saturating_add(1);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryabilityClass {
    Retryable,
    NonRetryable,
    Unknown,
}

impl RetryabilityClass {
    fn classify(detail: &str) -> Self {
        let errno = extract_errno(detail);
        let lowered = detail.to_ascii_lowercase();
        let reason = ExecutionFailureReasonClass::classify(detail);
        let transient_errno = matches!(errno, Some(libc::EAGAIN | libc::EBUSY | libc::EINTR));
        let transient_text = [
            "eagain",
            "ebusy",
            "eintr",
            "temporar",
            "resource busy",
            "interrupted",
            "timeout",
            "timed out",
            "queue full",
        ]
        .iter()
        .any(|needle| lowered.contains(needle));
        if matches!(
            reason,
            ExecutionFailureReasonClass::Permission
                | ExecutionFailureReasonClass::StalePrecondition
        ) || (reason == ExecutionFailureReasonClass::Unavailable
            && !lowered.contains("worker unavailable")
            && !transient_errno
            && !transient_text)
        {
            return Self::NonRetryable;
        }
        if transient_errno || transient_text || lowered.contains("unavailable") {
            return Self::Retryable;
        }
        // A named failure class is not an unknown retry. Opaque text stays unknown.
        if reason != ExecutionFailureReasonClass::Other {
            return Self::NonRetryable;
        }
        Self::Unknown
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::NonRetryable => "non-retryable",
            Self::Unknown => "unknown",
        }
    }

    fn record(self, counters: &mut ExecutionFailureRetryability) {
        match self {
            Self::Retryable => {
                counters.retryable = counters.retryable.saturating_add(1);
            }
            Self::NonRetryable => {
                counters.non_retryable = counters.non_retryable.saturating_add(1);
            }
            Self::Unknown => {
                counters.unknown = counters.unknown.saturating_add(1);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockReasonClass {
    LegacyResourceGate,
    Survival,
    Cooldown,
    DuplicateEquivalent,
    UnsupportedActuator,
    AlreadySatisfied,
    Budget,
    Thermal,
    Pressure,
    Safety,
    CausalUncertainty,
    InsufficientExpectedGain,
    Policy,
    StaleProposal,
    MaterializationIncompatibility,
    Continuity,
    ResourceUnknown,
    Other,
}

impl BlockReasonClass {
    fn classify(detail: &str) -> Self {
        let detail = detail.to_ascii_lowercase();
        if detail.contains("resource-unknown")
            || detail.contains("pressure-or-stale")
            || detail.contains("sample stale")
        {
            Self::ResourceUnknown
        } else if detail.contains("continuity") {
            Self::Continuity
        } else if detail.contains("survival") {
            Self::Survival
        } else if detail.contains("thermal") {
            Self::Thermal
        } else if detail.contains("cooldown") {
            Self::Cooldown
        } else if detail.contains("duplicate")
            || detail.contains("equivalent")
            || detail.contains("recently-applied")
            || detail.contains("superseded while already queued")
        {
            Self::DuplicateEquivalent
        } else if detail.contains("unsupported")
            || detail.contains("capabilityunavailable")
            || detail.contains("capability-unavailable")
            || detail.contains("no-relief-mechanism")
        {
            Self::UnsupportedActuator
        } else if detail.contains("already-satisfied")
            || detail.contains("no-mutation")
            || detail.contains("already-in-tier")
            || detail.contains("sysctl-noop")
        {
            Self::AlreadySatisfied
        } else if detail.contains("backpressure")
            || detail.contains("did not reach the action queue")
            || detail.contains("budget")
            || detail.contains("minute-cap")
        {
            // Queue capacity is not memory pressure, and a missed queue is not
            // a materialization failure. "backpressure" contains "pressure".
            Self::Budget
        } else if detail.contains("pressure") || detail.contains("cpu-saturated") {
            Self::Pressure
        } else if detail.contains("causal") && detail.contains("uncertain") {
            Self::CausalUncertainty
        } else if detail.contains("expected-gain") || detail.contains("insufficient-gain") {
            Self::InsufficientExpectedGain
        } else if detail.contains("stale")
            || detail.contains("pid-recycled")
            || detail.contains("identity")
            || detail.contains("zombie")
            || detail.contains("precondition")
        {
            Self::StaleProposal
        } else if detail.contains("materializ") {
            Self::MaterializationIncompatibility
        } else if detail.contains("policy")
            || detail.contains("planner-conflict")
            || detail.contains("not-allowlisted")
            || detail.contains("out-of-range")
            || detail.contains("nonnumeric")
            || detail.contains("io-priority-refused")
        {
            Self::Policy
        } else if detail.contains("safety")
            || detail.contains("protected")
            || detail.contains("apple-platform")
            || detail.contains("coalition")
            || detail.contains("wait-graph")
            || detail.contains("waitgraph")
            || detail.contains("forbidden")
            || detail.contains("critical-bg")
            || detail.contains("assertion-active")
        {
            Self::Safety
        } else if detail.contains("resource-gate") || detail.contains("resource gate") {
            // The legacy umbrella is a fallback, never a more specific cause.
            Self::LegacyResourceGate
        } else {
            Self::Other
        }
    }

    fn is_predictably_avoidable(self) -> bool {
        matches!(
            self,
            Self::Cooldown
                | Self::DuplicateEquivalent
                | Self::UnsupportedActuator
                | Self::AlreadySatisfied
                | Self::Budget
                | Self::StaleProposal
                | Self::MaterializationIncompatibility
        )
    }

    fn record(self, counters: &mut BlockedReasons) {
        let counter = match self {
            Self::LegacyResourceGate => &mut counters.legacy_resource_gate,
            Self::Survival => &mut counters.survival,
            Self::Cooldown => &mut counters.cooldown,
            Self::DuplicateEquivalent => &mut counters.duplicate_equivalent,
            Self::UnsupportedActuator => &mut counters.unsupported_actuator,
            Self::AlreadySatisfied => &mut counters.already_satisfied,
            Self::Budget => &mut counters.budget,
            Self::Thermal => &mut counters.thermal,
            Self::Pressure => &mut counters.pressure,
            Self::Safety => &mut counters.safety,
            Self::CausalUncertainty => &mut counters.causal_uncertainty,
            Self::InsufficientExpectedGain => &mut counters.insufficient_expected_gain,
            Self::Policy => &mut counters.policy,
            Self::StaleProposal => &mut counters.stale_proposal,
            Self::MaterializationIncompatibility => &mut counters.materialization_incompatibility,
            Self::Continuity => &mut counters.continuity,
            Self::ResourceUnknown => &mut counters.resource_unknown,
            Self::Other => &mut counters.other,
        };
        *counter = counter.saturating_add(1);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActuationMetrics {
    pub schema_version: u16,
    pub cycle: u64,
    /// Successful host/config mutations, regardless of whether the actuator
    /// describes them as Applied or Reverted (for example SIGCONT restores).
    pub mutations: u64,
    pub mutations_this_cycle: u64,
    pub applied: u64,
    pub applied_this_cycle: u64,
    pub pending: u64,
    pub unchanged: u64,
    pub already_satisfied: u64,
    pub blocked: u64,
    pub rejected: u64,
    pub vetoed: u64,
    pub failed: u64,
    /// Explicit execution failure count. Kept separate from measured negative
    /// effects, which are populated only by TelemetryMedallion windows.
    pub failed_execution: u64,
    /// Execution failures recorded for the cycle currently open in `cycle`.
    /// The accumulated `failed_execution` is not this cycle.
    pub failed_execution_this_cycle: u64,
    pub reverted: u64,
    pub expired: u64,
    pub reverted_by_reason: RevertedReasons,
    pub dropped: u64,
    pub families: AppliedFamilies,
    pub blocked_by_reason: BlockedReasons,
    pub blocked_by_family: AppliedFamilies,
    pub blocked_by_context: BlockedContexts,
    pub failed_by_family: AppliedFamilies,
    pub failed_by_reason: ExecutionFailureReasons,
    pub failed_retryability: ExecutionFailureRetryability,
    /// Receipts that carry a typed Unified decision context. These counters
    /// are distinct from the global actuator totals and never imply an effect
    /// measurement or Gold outcome.
    pub cognitive_receipts: CognitiveReceiptTotals,
    pub last_execution_failure: LastExecutionFailure,
    pub repeated_block: u64,
    pub avoidable_block: u64,
    pub novel_block: u64,
    #[serde(skip)]
    recent_block_signatures: Vec<String>,
    pub last_change: String,
    pub last_skip: String,
}

impl ActuationMetrics {
    /// Share of execution failures whose retryability is still unknown.
    /// Zero when nothing has failed. An execution failure is not an effect.
    pub fn unknown_failure_ratio(&self) -> f64 {
        if self.failed == 0 {
            0.0
        } else {
            self.failed_retryability.unknown as f64 / self.failed as f64
        }
    }

    /// Called exactly once at each daemon ledger-ingestion boundary. One root
    /// action is one receipt; side-channel effects have their own receipts.
    /// Composite audit/experiment endpoints are not additional host mutations.
    pub fn record_cycle(&mut self, cycle: u64, events: &CycleDecisionEvents) {
        self.migrate_legacy_resource_gate();
        if self.cycle != cycle {
            self.cycle = cycle;
            self.mutations_this_cycle = 0;
            self.applied_this_cycle = 0;
            self.failed_execution_this_cycle = 0;
            self.last_skip.clear();
        }
        self.dropped = self.dropped.saturating_add(events.dropped_total());
        for event in events.as_slice() {
            self.record_event(event);
        }
    }

    /// Record actuator receipts produced outside the main cycle-ingestion seam
    /// (startup/CLI recovery). These are real mutations too, but there is no
    /// cycle-local ledger buffer available at those call sites.
    pub fn record_external_events(&mut self, cycle: u64, events: &CycleDecisionEvents) {
        self.migrate_legacy_resource_gate();
        if self.cycle != cycle {
            self.cycle = cycle;
            self.mutations_this_cycle = 0;
            self.applied_this_cycle = 0;
            self.failed_execution_this_cycle = 0;
            self.last_skip.clear();
        }
        self.dropped = self.dropped.saturating_add(events.dropped_total());
        for event in events.as_slice() {
            self.record_event(event);
        }
    }

    fn migrate_legacy_resource_gate(&mut self) {
        const SCHEMA_VERSION: u16 = 5;
        // Missing/future reason fields must not erase unattributed history.
        let attributed = self
            .reverted_by_reason
            .ttl_expired
            .saturating_add(self.reverted_by_reason.justification_expired)
            .saturating_add(self.reverted_by_reason.unknown);
        self.reverted_by_reason.unknown = self
            .reverted_by_reason
            .unknown
            .saturating_add(self.reverted.saturating_sub(attributed));
        if self.schema_version < SCHEMA_VERSION {
            self.blocked_by_reason.legacy_resource_gate = self
                .blocked_by_reason
                .legacy_resource_gate
                .saturating_add(self.blocked_by_reason.resource_gate);
            self.blocked_by_reason.resource_gate = 0;
            self.schema_version = SCHEMA_VERSION;
        }
    }

    fn record_event(&mut self, event: &super::decision_ledger::ActuatorDecisionEvent) {
        let ReceiptAttribution::Local { source } = &event.attribution else {
            return;
        };
        // The ledger rejects a pending receipt that has no correlation id.
        // Counting it as open work would leave the funnel one ahead of the book.
        let reconciled = if event.outcome == ActuatorDecisionOutcome::Pending
            && event.correlation_id.is_none()
        {
            ActuatorDecisionOutcome::Rejected
        } else {
            event.outcome
        };
        if event.proposal.cognitive_context.is_some() {
            self.cognitive_receipts.record(reconciled);
        }
        let key = event.proposal.action_key.as_str();
        if source.is_empty()
            || key.starts_with("coordinated:")
            || key.starts_with("decision_events:")
            || key.starts_with("interaction_qos:foreground")
            || key == "continuity:purge-outcome"
            || (key == "markov_prewarm:predicted_app" && event.proposal.exploration.is_some())
        {
            return;
        }
        let family = key.split(':').next().unwrap_or(key);
        match reconciled {
            ActuatorDecisionOutcome::Applied => {
                self.mutations = self.mutations.saturating_add(1);
                self.mutations_this_cycle = self.mutations_this_cycle.saturating_add(1);
                self.applied = self.applied.saturating_add(1);
                self.applied_this_cycle = self.applied_this_cycle.saturating_add(1);
                self.increment_family(family);
                self.last_change = summary(key, &event.proposal.target);
            }
            ActuatorDecisionOutcome::Pending => {
                self.pending = self.pending.saturating_add(1);
            }
            ActuatorDecisionOutcome::NoOp => {
                self.unchanged = self.unchanged.saturating_add(1);
                if event.detail.starts_with("boost-already-satisfied:") {
                    self.already_satisfied = self.already_satisfied.saturating_add(1);
                    if !self.last_skip.starts_with("Fallo:") {
                        self.last_skip = summary("Prioridad ya aplicada", &event.proposal.target);
                    }
                } else if self.last_skip.is_empty() {
                    self.last_skip = summary(key, &event.detail);
                }
            }
            ActuatorDecisionOutcome::Failed => {
                self.failed = self.failed.saturating_add(1);
                self.failed_execution = self.failed_execution.saturating_add(1);
                self.failed_execution_this_cycle =
                    self.failed_execution_this_cycle.saturating_add(1);
                increment_family_counter(&mut self.failed_by_family, family);
                let failure_reason = ExecutionFailureReasonClass::classify(&event.detail);
                failure_reason.record(&mut self.failed_by_reason);
                let retryability = RetryabilityClass::classify(&event.detail);
                let retryability = if source == "effect-ledger-reconcile" {
                    RetryabilityClass::Retryable
                } else {
                    retryability
                };
                retryability.record(&mut self.failed_retryability);
                let detail = bounded_detail(&event.detail);
                let precondition = match failure_reason {
                    ExecutionFailureReasonClass::StalePrecondition => {
                        "process-identity/precondition".to_string()
                    }
                    ExecutionFailureReasonClass::Unavailable => "capability".to_string(),
                    _ => String::new(),
                };
                self.last_execution_failure = LastExecutionFailure {
                    target: bounded_detail(&event.proposal.target),
                    action_family: bounded_detail(family),
                    actuator: bounded_detail(source),
                    operation: bounded_detail(key),
                    reason: failure_reason.as_str().to_string(),
                    errno: extract_errno(&event.detail).or_else(|| {
                        let errno = super::mach_qos::mach_error_errno(&event.detail);
                        (errno != 0).then_some(errno)
                    }),
                    error: detail,
                    precondition,
                    gate: "execute".to_string(),
                    // A failed execution did not establish a mutation to undo.
                    rollback_available: false,
                    // Post-observation belongs to a successfully opened empirical
                    // window; an execution failure cannot manufacture one.
                    post_observation_available: false,
                    retryability: retryability.as_str().to_string(),
                    cycle: self.cycle,
                };
                self.last_skip = summary("Fallo", &event.detail);
            }
            ActuatorDecisionOutcome::Blocked => {
                self.blocked = self.blocked.saturating_add(1);
                increment_family_counter(&mut self.blocked_by_family, family);
                let reason = BlockReasonClass::classify(&event.detail);
                reason.record(&mut self.blocked_by_reason);
                if event.proposal.cognitive_context.is_some() {
                    self.blocked_by_context.cognitive =
                        self.blocked_by_context.cognitive.saturating_add(1);
                } else if event.proposal.survival_support.is_some() {
                    self.blocked_by_context.survival =
                        self.blocked_by_context.survival.saturating_add(1);
                } else {
                    self.blocked_by_context.mechanical =
                        self.blocked_by_context.mechanical.saturating_add(1);
                }
                let signature = format!(
                    "{}|{}|{}|{:?}",
                    family, event.proposal.action_key, event.proposal.target, reason
                );
                if self.recent_block_signatures.contains(&signature) {
                    self.repeated_block = self.repeated_block.saturating_add(1);
                    if reason.is_predictably_avoidable() {
                        self.avoidable_block = self.avoidable_block.saturating_add(1);
                    }
                } else {
                    self.novel_block = self.novel_block.saturating_add(1);
                    if self.recent_block_signatures.len() >= 64 {
                        self.recent_block_signatures.remove(0);
                    }
                    self.recent_block_signatures.push(signature);
                }
                if self.last_skip.is_empty() {
                    self.last_skip = summary("Bloqueo", &event.detail);
                }
            }
            ActuatorDecisionOutcome::Rejected => {
                self.rejected = self.rejected.saturating_add(1);
                if self.last_skip.is_empty() {
                    self.last_skip = summary("Rechazo", &event.detail);
                }
            }
            ActuatorDecisionOutcome::Vetoed => {
                self.vetoed = self.vetoed.saturating_add(1);
                if self.last_skip.is_empty() {
                    self.last_skip = summary("Veto", &event.detail);
                }
            }
            ActuatorDecisionOutcome::Reverted => {
                self.mutations = self.mutations.saturating_add(1);
                self.mutations_this_cycle = self.mutations_this_cycle.saturating_add(1);
                self.reverted = self.reverted.saturating_add(1);
                self.reverted_by_reason.record(event.reversion_reason);
                self.increment_family(family);
                self.last_change = summary(key, &event.proposal.target);
            }
            ActuatorDecisionOutcome::Expired => {
                self.expired = self.expired.saturating_add(1);
            }
        }
    }

    fn increment_family(&mut self, family: &str) {
        increment_family_counter(&mut self.families, family);
    }
}

fn increment_family_counter(counters: &mut AppliedFamilies, family: &str) {
    let count = match family {
        "boost" => &mut counters.boost,
        "thread_qos" | "interaction_qos" | "chromium_ecore" | "contention" => &mut counters.qos,
        "io_shaping" => &mut counters.io,
        "markov_prewarm" | "temporal_prewarm" => &mut counters.prewarm,
        "freeze" | "throttle" | "memorystatus" | "predictive_purge" | "chromium_purge"
        | "chromium_jetsam" | "continuity" => &mut counters.memory,
        "sysctl" => &mut counters.sysctl,
        "unfreeze" => &mut counters.restore,
        "spotlight"
        | "quarantine"
        | "predictive_threshold"
        | "predictive_profile"
        | "predictive_prethrottle" => &mut counters.policy,
        _ => &mut counters.other,
    };
    *count = count.saturating_add(1);
}

fn summary(label: &str, detail: &str) -> String {
    format!("{label}: {detail}")
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect()
}

fn bounded_detail(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect()
}

fn extract_errno(detail: &str) -> Option<i32> {
    let lower = detail.to_ascii_lowercase();
    for marker in ["errno:", "errno=", "os error "] {
        let Some(index) = lower.find(marker) else {
            continue;
        };
        let rest = detail.get(index + marker.len()..)?.trim_start();
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(errno) = token.parse::<i32>() {
            return Some(errno);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{coordinated_action_event, ActuatorDecisionEvent};

    #[test]
    fn legacy_resource_prefix_preserves_specific_block_causes() {
        for (detail, expected) in [
            ("pressure threshold exceeded", BlockReasonClass::Pressure),
            ("action-queue backpressure", BlockReasonClass::Budget),
            ("overhead-budget", BlockReasonClass::Budget),
            ("resource-unknown", BlockReasonClass::ResourceUnknown),
            ("pressure-or-stale", BlockReasonClass::ResourceUnknown),
            ("continuity-protected", BlockReasonClass::Continuity),
            ("thermal limit", BlockReasonClass::Thermal),
            ("protected process", BlockReasonClass::Safety),
        ] {
            for prefix in ["resource-gate: ", "resource gate: "] {
                let reason = format!("{prefix}{detail}");
                assert_eq!(BlockReasonClass::classify(&reason), expected, "{reason}");
            }
        }
        assert_eq!(
            BlockReasonClass::classify("resource-gate"),
            BlockReasonClass::LegacyResourceGate
        );
    }

    fn event(key: &str, outcome: ActuatorDecisionOutcome) -> ActuatorDecisionEvent {
        ActuatorDecisionEvent::local(key, "test:pid:42", 1, outcome, "test-actuator", "receipt")
    }

    #[test]
    fn all_actuator_families_count_without_composite_or_shadow_inflation() {
        let mut events = CycleDecisionEvents::default();
        for key in [
            "boost:app",
            "thread_qos:app",
            "interaction_qos:nice",
            "io_shaping:release",
            "markov_prewarm:cache",
            "markov_prewarm:predicted_app",
            "memorystatus:priority",
            "sysctl:key",
            "spotlight:enabled",
            "future_actuator:action",
        ] {
            events.push(event(key, ActuatorDecisionOutcome::Applied));
        }
        events.push(event("unfreeze:app", ActuatorDecisionOutcome::Reverted));
        // The full ten-family batch cannot encode its exact physical member
        // set inside the bounded composite receipt. Exercise one legitimate
        // two-family member set instead; the metrics invariant is still that
        // the composite and imported shadow do NOT inflate root mutations.
        let mut measured_pair = CycleDecisionEvents::default();
        measured_pair.push(event("boost:app", ActuatorDecisionOutcome::Applied));
        measured_pair.push(event("thread_qos:app", ActuatorDecisionOutcome::Applied));
        events.push(coordinated_action_event(&measured_pair, 1).expect("bounded exact cohort"));
        events.push(event(
            "interaction_qos:foreground@standard",
            ActuatorDecisionOutcome::Applied,
        ));
        events.push(event(
            "continuity:purge-outcome",
            ActuatorDecisionOutcome::Applied,
        ));
        events.push(ActuatorDecisionEvent::imported(
            "rsi:overlay",
            "candidate",
            1,
            ActuatorDecisionOutcome::Applied,
            "shadow",
        ));
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);
        assert_eq!(metrics.schema_version, 5);
        assert_eq!((metrics.mutations, metrics.mutations_this_cycle), (11, 11));
        assert_eq!((metrics.applied, metrics.applied_this_cycle), (10, 10));
        assert_eq!(metrics.reverted, 1);
        assert_eq!(
            metrics.families,
            AppliedFamilies {
                boost: 1,
                qos: 2,
                io: 1,
                prewarm: 2,
                memory: 1,
                sysctl: 1,
                restore: 1,
                policy: 1,
                other: 1
            }
        );
    }

    #[test]
    fn pending_without_correlation_is_a_rejection_in_the_funnel() {
        let mut open = CycleDecisionEvents::default();
        open.push(
            event(
                "predictive_purge:maintenance",
                ActuatorDecisionOutcome::Pending,
            )
            .with_correlation(41),
        );
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &open);
        assert_eq!((metrics.pending, metrics.rejected), (1, 0));

        let mut unjoined = CycleDecisionEvents::default();
        unjoined.push(event(
            "markov_prewarm:predicted_app",
            ActuatorDecisionOutcome::Pending,
        ));
        metrics.record_cycle(2, &unjoined);
        assert_eq!((metrics.pending, metrics.rejected), (1, 1));
        assert_eq!(metrics.failed, 0);
    }

    #[test]
    fn pending_noop_failure_and_rollback_are_not_applied() {
        let mut events = CycleDecisionEvents::default();
        for outcome in [
            ActuatorDecisionOutcome::Pending,
            ActuatorDecisionOutcome::NoOp,
            ActuatorDecisionOutcome::Failed,
            ActuatorDecisionOutcome::Blocked,
            ActuatorDecisionOutcome::Rejected,
            ActuatorDecisionOutcome::Vetoed,
            ActuatorDecisionOutcome::Expired,
        ] {
            events.push(event("boost:app", outcome));
        }
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);
        assert_eq!(metrics.mutations, 0);
        assert_eq!(
            (
                metrics.applied,
                metrics.pending,
                metrics.unchanged,
                metrics.failed,
                metrics.blocked,
                metrics.rejected,
                metrics.vetoed,
                metrics.reverted,
                metrics.expired
            ),
            (0, 0, 1, 1, 1, 2, 1, 0, 1)
        );
        assert_eq!(metrics.failed_execution, 1);
        assert_eq!(metrics.failed_execution_this_cycle, 1);
        let mut completed = CycleDecisionEvents::default();
        completed.push(event("sysctl:key", ActuatorDecisionOutcome::Applied));
        metrics.record_cycle(2, &completed);
        assert_eq!((metrics.mutations, metrics.mutations_this_cycle), (1, 1));
        assert_eq!(metrics.failed_execution, 1);
        assert_eq!(metrics.failed_execution_this_cycle, 0);
        assert_eq!(metrics.last_execution_failure.cycle, 1);
        assert_eq!(metrics.cycle, 2);
        assert_eq!((metrics.applied, metrics.applied_this_cycle), (1, 1));
        metrics.record_cycle(3, &CycleDecisionEvents::default());
        assert_eq!((metrics.mutations, metrics.mutations_this_cycle), (1, 0));
        assert_eq!((metrics.applied, metrics.applied_this_cycle), (1, 0));
        assert!(metrics.last_skip.is_empty());
    }

    #[test]
    fn decision_buffer_overflow_is_transport_loss_not_execution_failure() {
        let mut events = CycleDecisionEvents::default();
        for _ in 0..=super::super::decision_ledger::MAX_CYCLE_DECISION_EVENTS {
            events.push(event("boost:app", ActuatorDecisionOutcome::NoOp));
        }
        assert!(events.seal_overflow_summary(1));

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert!(metrics.dropped > 0);
        assert_eq!(metrics.failed, 0);
        assert_eq!(metrics.failed_execution, 0);
        assert_eq!(metrics.failed_by_reason, ExecutionFailureReasons::default());
        assert_eq!(
            metrics.failed_retryability,
            ExecutionFailureRetryability::default()
        );
        assert_eq!(
            metrics.last_execution_failure,
            LastExecutionFailure::default()
        );
    }

    #[test]
    fn external_restore_receipts_count_as_mutations_without_resetting_session_totals() {
        let mut metrics = ActuationMetrics::default();
        let mut normal = CycleDecisionEvents::default();
        normal.push(event("boost:app", ActuatorDecisionOutcome::Applied));
        metrics.record_cycle(7, &normal);

        let mut external = CycleDecisionEvents::default();
        external.push(event("unfreeze:ttl", ActuatorDecisionOutcome::Reverted));
        external.push(event("unfreeze:ttl", ActuatorDecisionOutcome::Failed));
        metrics.record_external_events(7, &external);

        assert_eq!((metrics.mutations, metrics.mutations_this_cycle), (2, 2));
        assert_eq!(
            (metrics.applied, metrics.reverted, metrics.failed),
            (1, 1, 1)
        );
        assert_eq!((metrics.families.boost, metrics.families.restore), (1, 1));
    }

    #[test]
    fn external_receipt_before_main_cycle_ingestion_stays_in_cycle_total() {
        let mut metrics = ActuationMetrics::default();
        let mut external = CycleDecisionEvents::default();
        external.push(event(
            "unfreeze:cli_restore",
            ActuatorDecisionOutcome::Reverted,
        ));
        metrics.record_external_events(9, &external);

        let mut normal = CycleDecisionEvents::default();
        normal.push(event("boost:app", ActuatorDecisionOutcome::Applied));
        metrics.record_cycle(9, &normal);

        assert_eq!((metrics.mutations, metrics.mutations_this_cycle), (2, 2));
        assert_eq!((metrics.applied, metrics.applied_this_cycle), (1, 1));
        assert_eq!(metrics.reverted, 1);
    }

    #[test]
    fn failure_remains_the_visible_cycle_reason_when_a_later_noop_is_satisfied() {
        let mut events = CycleDecisionEvents::default();
        events.push(event("thread_qos:app", ActuatorDecisionOutcome::Failed));
        let mut satisfied = event("boost:app", ActuatorDecisionOutcome::NoOp);
        satisfied.detail = "boost-already-satisfied:WindowServer:pid=42:nice=-10".into();
        events.push(satisfied);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert!(metrics.last_skip.starts_with("Fallo:"));
        assert_eq!(metrics.already_satisfied, 1);
    }

    #[test]
    fn execution_failure_taxonomy_keeps_kernel_failure_separate_from_effect_learning() {
        let mut events = CycleDecisionEvents::default();
        let mut failed = event("thread_qos:app", ActuatorDecisionOutcome::Failed);
        failed.detail = format!(
            "task_policy_set failed: OsError {{ errno: {}, context: test }}",
            libc::EPERM
        );
        events.push(failed);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 1);
        assert_eq!(metrics.failed_execution, 1);
        assert_eq!(metrics.failed_by_family.qos, 1);
        assert_eq!(metrics.failed_by_reason.permission, 1);
        assert_eq!(metrics.failed_retryability.non_retryable, 1);
        assert_eq!(metrics.last_execution_failure.action_family, "thread_qos");
        assert_eq!(metrics.last_execution_failure.actuator, "test-actuator");
        assert_eq!(metrics.last_execution_failure.operation, "thread_qos:app");
        assert_eq!(metrics.last_execution_failure.reason, "permission");
        assert_eq!(metrics.last_execution_failure.errno, Some(libc::EPERM));
        assert_eq!(metrics.last_execution_failure.retryability, "non-retryable");
        assert!(!metrics.last_execution_failure.rollback_available);
        assert!(!metrics.last_execution_failure.post_observation_available);
        assert_eq!(metrics.applied, 0);
        assert!(metrics.unknown_failure_ratio() < 0.01);
    }

    #[test]
    fn known_host_failures_are_not_unknown_and_do_not_become_effects() {
        let mut events = CycleDecisionEvents::default();
        for detail in [
            "jetsam restore failed",
            "task QoS failed",
            "SIGSTOP failed",
            "nice failed",
            "inactive limit clear failed",
            "no fallback applied",
        ] {
            let mut failed = event("boost:app", ActuatorDecisionOutcome::Failed);
            failed.detail = detail.into();
            events.push(failed);
        }
        let mut opaque = event("boost:app", ActuatorDecisionOutcome::Failed);
        opaque.detail = "??".into();
        events.push(opaque);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 7);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.execution, 6);
        assert_eq!(metrics.failed_by_reason.other, 1);
        assert_eq!(metrics.failed_retryability.non_retryable, 6);
        assert_eq!(metrics.failed_retryability.unknown, 1);
        assert!((metrics.unknown_failure_ratio() - 1.0 / 7.0).abs() < 1.0e-9);
        assert_eq!(metrics.last_execution_failure.reason, "other");
        assert_eq!(metrics.last_execution_failure.error, "??");
        assert_eq!(metrics.last_execution_failure.actuator, "test-actuator");
        assert_eq!(metrics.last_execution_failure.operation, "boost:app");
        assert_eq!(metrics.last_execution_failure.gate, "execute");
        assert!(!metrics.last_execution_failure.post_observation_available);
    }

    #[test]
    fn named_failure_classes_are_not_unknown_retries() {
        let mut events = CycleDecisionEvents::default();
        for detail in [
            "permission denied",
            "purge queue rejected: full",
            "actuator not available",
        ] {
            let mut failed = event("boost:app", ActuatorDecisionOutcome::Failed);
            failed.detail = detail.into();
            events.push(failed);
        }
        let mut opaque = event("boost:app", ActuatorDecisionOutcome::Failed);
        opaque.detail = "??".into();
        events.push(opaque);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 4);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.permission, 1);
        assert_eq!(metrics.failed_by_reason.execution, 1);
        assert_eq!(metrics.failed_by_reason.unavailable, 1);
        assert_eq!(metrics.failed_by_reason.other, 1);
        assert_eq!(metrics.failed_retryability.non_retryable, 3);
        assert_eq!(metrics.failed_retryability.unknown, 1);
        assert_eq!(metrics.unknown_failure_ratio(), 0.25);
        assert_eq!(metrics.last_execution_failure.error, "??");
        assert!(!metrics.last_execution_failure.post_observation_available);
    }

    #[test]
    fn permanent_capability_and_permission_errors_are_not_retryable() {
        for detail in [
            "capability unavailable",
            "worker unavailable: permission denied",
            "errno=1: operation not permitted",
        ] {
            assert_eq!(
                RetryabilityClass::classify(detail),
                RetryabilityClass::NonRetryable,
                "{detail}"
            );
        }
        for detail in [
            format!("errno={}: resource temporarily unavailable", libc::EAGAIN),
            format!("errno={}: resource busy", libc::EBUSY),
            "resource temporarily unavailable".to_string(),
        ] {
            assert_eq!(
                RetryabilityClass::classify(&detail),
                RetryabilityClass::Retryable,
                "{detail}"
            );
        }
    }

    #[test]
    fn rust_os_error_numbers_are_classified_and_opaque_text_stays_unknown() {
        let esrch = format!("(os error {})", libc::ESRCH);
        assert_eq!(
            ExecutionFailureReasonClass::classify(&esrch),
            ExecutionFailureReasonClass::StalePrecondition
        );
        assert_eq!(
            RetryabilityClass::classify(&esrch),
            RetryabilityClass::NonRetryable
        );
        let again = format!("(os error {})", libc::EAGAIN);
        assert_eq!(
            RetryabilityClass::classify(&again),
            RetryabilityClass::Retryable
        );
        let enoent = format!("(os error {})", libc::ENOENT);
        assert_eq!(
            ExecutionFailureReasonClass::classify(&enoent),
            ExecutionFailureReasonClass::Syscall
        );
        assert_eq!(
            RetryabilityClass::classify(&enoent),
            RetryabilityClass::NonRetryable
        );
        assert_eq!(
            RetryabilityClass::classify("??"),
            RetryabilityClass::Unknown
        );
        assert_eq!(
            ExecutionFailureReasonClass::classify("??"),
            ExecutionFailureReasonClass::Other
        );
    }

    #[test]
    fn named_mach_and_signal_failures_are_not_unknown() {
        assert_eq!(
            ExecutionFailureReasonClass::classify("task_for_pid failed: kern_return=5"),
            ExecutionFailureReasonClass::Permission
        );
        assert_ne!(
            ExecutionFailureReasonClass::classify("task_policy_set failed: kern_return=5"),
            ExecutionFailureReasonClass::Permission
        );
        for detail in [
            "task_for_pid failed: kern_return=5",
            "Mach tier apply failed",
            "task QoS apply failed",
            "renderer SIGSTOP failed",
            "renderer SIGCONT failed",
            "bounded exploration lease release failed",
        ] {
            assert_ne!(
                ExecutionFailureReasonClass::classify(detail),
                ExecutionFailureReasonClass::Other,
                "{detail}"
            );
            assert_ne!(
                RetryabilityClass::classify(detail),
                RetryabilityClass::Unknown,
                "{detail}"
            );
        }
        assert_eq!(
            BlockReasonClass::classify("protected process"),
            BlockReasonClass::Safety
        );
    }

    #[test]
    fn reversion_reasons_migrate_once_and_only_count_eligible_reverts() {
        let mut metrics = ActuationMetrics {
            schema_version: 4,
            reverted: 7,
            ..ActuationMetrics::default()
        };
        let mut events = CycleDecisionEvents::default();
        for (outcome, reason) in [
            (
                ActuatorDecisionOutcome::Reverted,
                ReversionReason::TtlExpired,
            ),
            (
                ActuatorDecisionOutcome::Reverted,
                ReversionReason::JustificationExpired,
            ),
            (ActuatorDecisionOutcome::NoOp, ReversionReason::TtlExpired),
            (ActuatorDecisionOutcome::Failed, ReversionReason::TtlExpired),
            (
                ActuatorDecisionOutcome::Blocked,
                ReversionReason::TtlExpired,
            ),
        ] {
            let mut receipt = event("boost:effect_reconcile", outcome);
            receipt.reversion_reason = reason;
            events.push(receipt);
        }
        let mut imported = ActuatorDecisionEvent::imported(
            "boost:effect_reconcile",
            "pid:42",
            1,
            ActuatorDecisionOutcome::Reverted,
            "legacy",
        );
        imported.reversion_reason = ReversionReason::TtlExpired;
        events.push(imported);
        metrics.record_cycle(1, &events);
        assert_eq!(metrics.reverted, 9);
        assert_eq!(
            metrics.reverted_by_reason,
            RevertedReasons {
                ttl_expired: 1,
                justification_expired: 1,
                unknown: 7
            }
        );
        let state = serde_json::to_value(&metrics).unwrap();
        let mut restored: ActuationMetrics = serde_json::from_value(state).unwrap();
        restored.record_external_events(2, &CycleDecisionEvents::default());
        assert_eq!(restored.reverted_by_reason, metrics.reverted_by_reason);
        assert_eq!(
            serde_json::from_str::<ReversionReason>("\"future-reason\"").unwrap(),
            ReversionReason::Unknown
        );
    }

    #[test]
    fn missing_or_future_reversion_buckets_keep_unattributed_totals() {
        for version in [5, 6] {
            let mut metrics: ActuationMetrics = serde_json::from_value(serde_json::json!({
                "schema_version": version, "reverted": 7,
                "reverted_by_reason": { "future-bucket": 3 }
            }))
            .unwrap();
            metrics.record_cycle(1, &CycleDecisionEvents::default());
            assert_eq!(metrics.reverted_by_reason.unknown, 7);
            metrics.record_cycle(2, &CycleDecisionEvents::default());
            assert_eq!(metrics.reverted_by_reason.unknown, 7);
        }
    }

    #[test]
    fn permanently_blocked_qos_receipt_is_permission_and_keeps_the_raw_text() {
        let detail = crate::engine::mach_qos::MachQoSDiagnostics {
            terminal: crate::engine::mach_qos::MachQoSTerminal::PermanentlyBlocked,
            ..crate::engine::mach_qos::MachQoSDiagnostics::default()
        }
        .compact();
        let mut failed = event("thread_qos:app", ActuatorDecisionOutcome::Failed);
        failed.detail = detail.clone();
        let mut events = CycleDecisionEvents::default();
        events.push(failed);
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 1);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.permission, 1);
        assert_eq!(metrics.failed_by_reason.other, 0);
        assert_eq!(metrics.failed_retryability.unknown, 0);
        assert_eq!(metrics.unknown_failure_ratio(), 0.0);
        assert_eq!(metrics.last_execution_failure.reason, "permission");
        assert_eq!(metrics.last_execution_failure.error, detail);
        assert_eq!(metrics.last_execution_failure.actuator, "test-actuator");
        assert_eq!(metrics.last_execution_failure.gate, "execute");
        assert!(!metrics.last_execution_failure.post_observation_available);
        assert!(!metrics.last_execution_failure.rollback_available);
    }

    #[test]
    fn process_missing_and_unfreeze_receipt_are_not_unknown() {
        let mut events = CycleDecisionEvents::default();
        for detail in [
            "no process found matching 'mds'",
            "missing fast-unfreeze receipt for pid 42",
            "setpriority(42, 10) skipped: zombie",
        ] {
            let mut failed = event("freeze:app", ActuatorDecisionOutcome::Failed);
            failed.detail = detail.into();
            events.push(failed);
        }
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 3);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.stale_precondition, 2);
        assert_eq!(metrics.failed_by_reason.execution, 1);
        assert_eq!(metrics.failed_retryability.unknown, 0);
        assert_eq!(metrics.unknown_failure_ratio(), 0.0);
        assert_eq!(
            metrics.last_execution_failure.error,
            "setpriority(42, 10) skipped: zombie"
        );
        let mut io = event("io:release", ActuatorDecisionOutcome::Failed);
        io.detail = "interactive I/O release execution failed: set_io_tier rejected".into();
        let mut exploration = event("markov_prewarm:cache", ActuatorDecisionOutcome::Failed);
        exploration.detail = "bounded cache-only exploration release failed".into();
        let mut classified = ActuationMetrics::default();
        let mut extra = CycleDecisionEvents::default();
        extra.push(io);
        extra.push(exploration);
        classified.record_cycle(2, &extra);
        assert_eq!(classified.failed_by_reason.execution, 2);
        assert_eq!(classified.failed_retryability.unknown, 0);
        assert_eq!(classified.unknown_failure_ratio(), 0.0);
        assert_eq!(classified.applied, 0);
        assert!(!classified.last_execution_failure.post_observation_available);
        assert!(!metrics.last_execution_failure.post_observation_available);
    }

    #[test]
    fn known_execution_failures_are_not_left_unknown_and_do_not_apply() {
        let mut events = CycleDecisionEvents::default();
        let mut jetsam = event("markov_prewarm:jetsam", ActuatorDecisionOutcome::Failed);
        jetsam.detail = "jetsam apply failed: host rejected the band".into();
        events.push(jetsam);
        let mut reconcile = event("boost:app", ActuatorDecisionOutcome::Failed);
        reconcile.detail = "expired effect reconciliation: nice".into();
        events.push(reconcile);
        let mut worker = event("continuity:purge", ActuatorDecisionOutcome::Failed);
        worker.detail =
            "emergency purge queue rejected: asynchronous command worker unavailable".into();
        events.push(worker);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 3);
        assert_eq!(metrics.failed_execution, 3);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.execution, 1);
        assert_eq!(metrics.failed_by_reason.reconciliation, 1);
        assert_eq!(metrics.failed_by_reason.unavailable, 1);
        assert_eq!(metrics.failed_retryability.unknown, 0);
        assert_eq!(metrics.failed_retryability.non_retryable, 2);
        assert_eq!(metrics.failed_retryability.retryable, 1);
        assert!(!metrics.last_execution_failure.post_observation_available);
    }

    #[test]
    fn resource_labels_do_not_collapse_continuity_or_a_missing_bridge() {
        let mut events = CycleDecisionEvents::default();
        let mut pressure = event("markov_prewarm:cache", ActuatorDecisionOutcome::Blocked);
        pressure.detail = "resource-pressure".into();
        events.push(pressure);
        let mut stale = event("markov_prewarm:cache", ActuatorDecisionOutcome::Blocked);
        stale.detail = "resource-unknown".into();
        events.push(stale);
        let mut continuity = event("markov_prewarm:cache", ActuatorDecisionOutcome::Blocked);
        continuity.detail = "continuity".into();
        events.push(continuity);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, 3);
        assert_eq!(metrics.blocked_by_reason.pressure, 1);
        assert_eq!(metrics.blocked_by_reason.resource_unknown, 1);
        assert_eq!(metrics.blocked_by_reason.continuity, 1);
        assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
        assert_eq!(metrics.applied, 0);
    }

    #[test]
    fn broker_skip_strings_keep_a_named_block_and_do_not_apply() {
        let cases = [
            ("boost-forbidden:Editor", "safety"),
            ("freeze-forbidden:Editor", "safety"),
            ("critical-bg:Editor", "safety"),
            ("assertion-active:Editor", "safety"),
            ("cpu-saturated:Editor", "pressure"),
            ("zombie:Editor", "stale"),
            (
                "sysctl-precondition-changed:vm.compressor expected=1",
                "stale",
            ),
            ("sysctl-capability-unavailable:vm.compressor", "unsupported"),
            ("no-relief-mechanism:pid=7", "unsupported"),
            ("throttle-already-in-tier:Editor", "satisfied"),
            ("sysctl-noop:vm.compressor=500", "satisfied"),
            ("sysctl-not-allowlisted:vm.compressor", "policy"),
            ("sysctl-out-of-range:vm.compressor=9", "policy"),
            ("sysctl-nonnumeric:vm.compressor=fast", "policy"),
            ("throttle-io-priority-refused:Editor", "policy"),
            ("planner-conflict", "policy"),
        ];
        let mut events = CycleDecisionEvents::default();
        for (detail, _) in cases {
            let mut blocked = event("boost:Editor", ActuatorDecisionOutcome::Blocked);
            blocked.detail = detail.into();
            events.push(blocked);
        }
        let mut opaque = event("boost:Editor", ActuatorDecisionOutcome::Blocked);
        opaque.detail = "??".into();
        events.push(opaque);
        let mut unread = event("sysctl:vm.compressor", ActuatorDecisionOutcome::Blocked);
        unread.detail = "sysctl-read-failed:vm.compressor".into();
        events.push(unread);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, cases.len() as u64 + 2);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed, 0);
        assert_eq!(metrics.blocked_by_reason.safety, 4);
        assert_eq!(metrics.blocked_by_reason.pressure, 1);
        assert_eq!(metrics.blocked_by_reason.stale_proposal, 2);
        assert_eq!(metrics.blocked_by_reason.unsupported_actuator, 2);
        assert_eq!(metrics.blocked_by_reason.already_satisfied, 2);
        assert_eq!(metrics.blocked_by_reason.policy, 5);
        assert_eq!(metrics.blocked_by_reason.other, 2);
        assert_eq!(metrics.unknown_failure_ratio(), 0.0);
    }

    #[test]
    fn planner_conflict_is_policy_not_a_missing_bridge() {
        let mut events = CycleDecisionEvents::default();
        for _ in 0..2 {
            let mut blocked = event("boost:Editor", ActuatorDecisionOutcome::Blocked);
            blocked.detail = "planner-conflict".into();
            events.push(blocked);
        }

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, 2);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.blocked_by_reason.policy, 2);
        assert_eq!(metrics.blocked_by_reason.materialization_incompatibility, 0);
        assert_eq!(metrics.avoidable_block, 0);
    }

    #[test]
    fn post_admission_stops_are_not_materialization_or_memory_pressure() {
        let cases = [
            (
                "admitted unified action did not reach the action queue",
                "budget",
            ),
            (
                "admitted unified action was dropped by action-queue backpressure",
                "budget",
            ),
            ("admitted unified action did not reach dispatch", "other"),
            (
                "materialization-incompatibility:deep-scan-downgrade",
                "materialization",
            ),
            ("cpu-saturated:Editor", "pressure"),
            (
                "admitted unified action was superseded while already queued",
                "duplicate",
            ),
        ];
        let mut events = CycleDecisionEvents::default();
        for (detail, _) in cases {
            let mut blocked = event("boost:Editor", ActuatorDecisionOutcome::Blocked);
            blocked.detail = detail.into();
            events.push(blocked);
        }

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked_by_reason.budget, 2);
        assert_eq!(metrics.blocked_by_reason.duplicate_equivalent, 1);
        assert_eq!(metrics.blocked_by_reason.other, 1);
        assert_eq!(metrics.blocked_by_reason.materialization_incompatibility, 1);
        assert_eq!(metrics.blocked_by_reason.pressure, 1);
        assert_eq!(metrics.applied, 0);
    }

    #[test]
    fn admission_unattributed_is_not_a_queue_miss() {
        use crate::engine::cognitive_model::{
            classify_post_admission_stop, ADMISSION_UNATTRIBUTED,
        };

        assert!(classify_post_admission_stop(ADMISSION_UNATTRIBUTED).is_none());
        let mut events = CycleDecisionEvents::default();
        let mut blocked = event("boost:Editor", ActuatorDecisionOutcome::Blocked);
        blocked.detail = ADMISSION_UNATTRIBUTED.into();
        events.push(blocked);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, 1);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.blocked_by_reason.other, 1);
        assert_eq!(metrics.blocked_by_reason.budget, 0);
        assert_eq!(metrics.blocked_by_reason.materialization_incompatibility, 0);
        assert_eq!(metrics.avoidable_block, 0);
    }

    #[test]
    fn uncertain_sysctl_is_reconciliation_not_an_apply() {
        let mut events = CycleDecisionEvents::default();
        let mut failed = event("sysctl:vm.compressor", ActuatorDecisionOutcome::Failed);
        failed.detail = "sysctl reconciliation: state uncertain after failed compensation: vm.compressor_eval_period_in_msecs=500 observed=201".into();
        events.push(failed);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 1);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.reconciliation, 1);
        assert_eq!(metrics.failed_by_reason.other, 0);
    }

    #[test]
    fn a_sysctl_write_refusal_keeps_permission_errno() {
        let mut events = CycleDecisionEvents::default();
        let mut failed = event("sysctl:vm.compressor", ActuatorDecisionOutcome::Failed);
        failed.detail =
            "sysctl write failed: vm.compressor_eval_period_in_msecs=500: errno=1".into();
        events.push(failed);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.failed, 1);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed_by_reason.permission, 1);
        assert_eq!(metrics.failed_by_reason.other, 0);
        assert_eq!(metrics.last_execution_failure.errno, Some(libc::EPERM));
    }

    #[test]
    fn a_protected_effect_undo_is_a_safety_block() {
        let mut events = CycleDecisionEvents::default();
        let mut blocked = event(
            "interaction_qos:effect_reconcile",
            ActuatorDecisionOutcome::Blocked,
        );
        blocked.detail =
            "protected process: expired effect reconciliation: MachTier { pid: 7 }".into();
        events.push(blocked);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, 1);
        assert_eq!(metrics.failed, 0);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.blocked_by_reason.safety, 1);
        assert_eq!(metrics.blocked_by_reason.other, 0);
        assert_eq!(metrics.failed_by_reason.reconciliation, 0);
    }

    #[test]
    fn host_ux_regression_is_a_policy_block() {
        let mut events = CycleDecisionEvents::default();
        let mut blocked = event("throttle:Helper", ActuatorDecisionOutcome::Blocked);
        blocked.detail = "policy:host-ux-regression".into();
        events.push(blocked);
        let mut flat = event("throttle:Mail", ActuatorDecisionOutcome::Blocked);
        flat.detail = "policy:experience-no-relief".into();
        events.push(flat);

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);

        assert_eq!(metrics.blocked, 2);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.blocked_by_reason.policy, 2);
        assert_eq!(metrics.blocked_by_reason.other, 0);
        assert_eq!(metrics.blocked_by_reason.pressure, 0);
        assert_eq!(metrics.blocked_by_reason.budget, 0);
    }
}
