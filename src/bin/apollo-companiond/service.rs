use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use apollo_engine::engine::behavior_evaluation::{
    ProspectiveAttemptIdentity, TrialContract, TrialLedger, TrialOutcome,
};
use apollo_engine::engine::personal_behavior::{
    BehaviorCorrection, BehaviorExample, BehaviorModel, WorkContext, WorkStrategy, WorkTask,
};
use apollo_engine::engine::personal_routines::{
    replay_synthetic_fixture, RoutineDraft, SyntheticFixture, MAX_ROUTINE_STEPS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(target_os = "macos")]
use super::console::{self, ConsoleLifecycleMonitor};
#[cfg(target_os = "macos")]
use super::signature::{self, PinnedDeveloperId, SignatureResult};
use super::{
    machine,
    store::{is_indeterminate_commit, BehaviorDiskStore},
};

const SCHEMA_VERSION: u16 = 1;
const MAX_REQUEST_BYTES: usize = 65_536;
const MAX_REPLY_BYTES: usize = 32_768;
const MAX_GRANTED_SOURCES: usize = 8;
const SOCKET_FILE: &str = "companion-v1.sock";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUEST_IDS: usize = 256;
const MAX_ACTIVE_CLIENTS: usize = 16;
const MAX_ROUTINE_PREVIEWS: usize = 16;
const ROUTINE_PREVIEW_TTL: Duration = Duration::from_secs(60);
const MAX_OPERATION_RECEIPTS: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandEnvelope {
    schema_version: u16,
    request_id: u64,
    session: u64,
    command: SessionCommand,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum SessionCommand {
    Hello {},
    SystemStatus {},
    MachineCoverage {},
    MachineEvidence {},
    SourceAuthorityStatus {
        source_id: String,
        source_revision: u64,
    },
    GrantSource {
        source_id: String,
        source_revision: u64,
        learn: bool,
        recommend: bool,
    },
    GrantSimulation {
        source_id: String,
        source_revision: u64,
    },
    RevokeSimulation {
        source_id: String,
    },
    RevokeSource {
        source_id: String,
    },
    Demonstrate {
        example: BehaviorExample,
    },
    Advise {
        task: WorkTask,
        context: WorkContext,
    },
    Correct {
        correction: BehaviorCorrection,
    },
    ClearCorrection {
        source_id: String,
        source_revision: u64,
        task: WorkTask,
        context: WorkContext,
        strategy: WorkStrategy,
    },
    ForgetSource {
        source_id: String,
    },
    ForgetAll {},
    PreviewGoal {
        task: WorkTask,
        context: WorkContext,
    },
    PreviewRoutine {
        task: WorkTask,
        context: WorkContext,
    },
    RehearseRoutine {
        task: WorkTask,
        context: WorkContext,
        draft_id: Option<u64>,
    },
    ReplaySyntheticRoutine {
        draft_id: u64,
        task: WorkTask,
        context: WorkContext,
        fixture: SyntheticFixture,
        budget_steps: u8,
        cancel_before_step: Option<u8>,
    },
    RegisterTrial {
        contract: TrialContract,
    },
    RecordOutcome {
        outcome: TrialOutcome,
    },
    EvaluateOutcome {
        trial_id: u64,
    },
    StartProspectiveTask {
        trial_id: u64,
        source_id: String,
        source_revision: u64,
    },
    RecoverProspectiveTask {
        trial_id: u64,
        source_id: String,
        source_revision: u64,
    },
    FinishProspectiveTask {
        attempt_id: u64,
        trial_id: u64,
        issued_at_ns: u64,
        source_id: String,
        source_revision: u64,
        reported_value: Option<f64>,
    },
    EvaluateProspectiveTask {
        trial_id: u64,
    },
    OperationAudit {},
    Health {},
}

impl SessionCommand {
    fn operation_name(&self) -> &'static str {
        match self {
            Self::Hello {} => "hello",
            Self::SystemStatus {} => "system-status",
            Self::MachineCoverage {} => "machine-coverage",
            Self::MachineEvidence {} => "machine-evidence",
            Self::SourceAuthorityStatus { .. } => "source-authority-status",
            Self::GrantSource { .. } => "grant-source",
            Self::GrantSimulation { .. } => "grant-simulation",
            Self::RevokeSimulation { .. } => "revoke-simulation",
            Self::RevokeSource { .. } => "revoke-source",
            Self::Demonstrate { .. } => "demonstrate",
            Self::Advise { .. } => "advise",
            Self::Correct { .. } => "correct",
            Self::ClearCorrection { .. } => "clear-correction",
            Self::ForgetSource { .. } => "forget-source",
            Self::ForgetAll {} => "forget-all",
            Self::PreviewGoal { .. } => "preview-goal",
            Self::PreviewRoutine { .. } => "preview-routine",
            Self::RehearseRoutine { .. } => "rehearse-routine",
            Self::ReplaySyntheticRoutine { .. } => "replay-synthetic-routine",
            Self::RegisterTrial { .. } => "register-trial",
            Self::RecordOutcome { .. } => "record-outcome",
            Self::EvaluateOutcome { .. } => "evaluate-outcome",
            Self::StartProspectiveTask { .. } => "start-prospective-task",
            Self::RecoverProspectiveTask { .. } => "recover-prospective-task",
            Self::FinishProspectiveTask { .. } => "finish-prospective-task",
            Self::EvaluateProspectiveTask { .. } => "evaluate-prospective-task",
            Self::OperationAudit {} => "operation-audit",
            Self::Health {} => "health",
        }
    }

    fn destructive(&self) -> bool {
        matches!(self, Self::ForgetSource { .. } | Self::ForgetAll {})
    }

    fn records_persistent_user_state(&self) -> bool {
        matches!(
            self,
            Self::GrantSource { .. }
                | Self::Demonstrate { .. }
                | Self::Correct { .. }
                | Self::ClearCorrection { .. }
                | Self::ForgetSource { .. }
                | Self::ForgetAll {}
                | Self::RegisterTrial { .. }
                | Self::RecordOutcome { .. }
                | Self::StartProspectiveTask { .. }
                | Self::FinishProspectiveTask { .. }
                | Self::RevokeSource { .. }
        )
    }

    fn effect_class(&self) -> &'static str {
        match self {
            Self::GrantSimulation { .. } | Self::RevokeSimulation { .. } => "volatile-grant-only",
            Self::RevokeSource { .. } => "volatile-revoke-with-durable-task-censorship",
            Self::ReplaySyntheticRoutine { .. } => "fictional-shadow-only",
            command if command.destructive() => "user-declared-private-deletion",
            command if command.records_persistent_user_state() => "user-declared-private-write",
            _ => "read-only",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
struct OperationReceipt {
    broker_instance_id: u64,
    sequence: u64,
    request_id: u64,
    operation: &'static str,
    decision: &'static str,
    effect: &'static str,
    durable_commit: &'static str,
    verified_user_presence: bool,
    real_action_receipt: bool,
    causal_proof: bool,
}

#[derive(Serialize)]
struct SessionReply {
    schema_version: u16,
    request_id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_receipt: Option<OperationReceipt>,
}

impl SessionReply {
    fn ok(request_id: u64, result: Value) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            request_id,
            ok: true,
            result: Some(result),
            error: None,
            operation_receipt: None,
        }
    }
    fn error(request_id: u64, error: &'static str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            request_id,
            ok: false,
            result: None,
            error: Some(error),
            operation_receipt: None,
        }
    }

    fn with_operation_receipt(mut self, receipt: OperationReceipt) -> Self {
        self.operation_receipt = Some(receipt);
        self
    }
}

pub struct BrokerState {
    model: BehaviorModel,
    store: BehaviorDiskStore,
    /// Trial outcomes share a single durable private snapshot with the model;
    /// consent grants are process-local and never included in either store.
    trials: TrialLedger,
    routine_previews: VecDeque<RoutinePreview>,
    /// Only a fictitious replay is allowed. Never serialized as a durable grant.
    simulation_grants: HashMap<String, u64>,
    behavior_epoch: u64,
    broker_instance_id: u64,
    operation_sequence: u64,
    operation_receipts: VecDeque<OperationReceipt>,
    /// Public GUI-console change notifications, polled on request only.
    /// Failure to register/poll => deny, never infer an unlocked screen.
    #[cfg(target_os = "macos")]
    console_monitor: Option<ConsoleLifecycleMonitor>,
    seen_request_ids: VecDeque<u64>,
    persistence_uncertain: bool,
}

struct RoutinePreview {
    id: u64,
    epoch: u64,
    created: Instant,
    draft: RoutineDraft,
    /// Complete provenance of every source affecting the draft, including
    /// corrections with no event IDs. None means no authenticated lineage.
    required_simulation_scopes: Option<Vec<(String, u64)>>,
}

impl BrokerState {
    fn new(store: BehaviorDiskStore) -> io::Result<Self> {
        let (model, trials) = store.load_joint()?;
        Ok(Self {
            model,
            store,
            trials,
            routine_previews: VecDeque::new(),
            simulation_grants: HashMap::new(),
            behavior_epoch: 0,
            broker_instance_id: random_nonce()?,
            operation_sequence: 0,
            operation_receipts: VecDeque::new(),
            #[cfg(target_os = "macos")]
            console_monitor: ConsoleLifecycleMonitor::new(),
            seen_request_ids: VecDeque::new(),
            persistence_uncertain: false,
        })
    }

    fn reserve_request(&mut self, request_id: u64) -> bool {
        if request_id == 0 || self.seen_request_ids.contains(&request_id) {
            return false;
        }
        if self.seen_request_ids.len() == MAX_REQUEST_IDS {
            self.seen_request_ids.pop_front();
        }
        self.seen_request_ids.push_back(request_id);
        true
    }

    fn save_model<F>(&mut self, operation: F) -> Result<Value, &'static str>
    where
        F: FnOnce(&mut BehaviorModel) -> Result<Value, &'static str>,
    {
        self.save_pair(true, |model, _| operation(model))
    }

    fn save_pair<F>(
        &mut self,
        invalidate_previews: bool,
        operation: F,
    ) -> Result<Value, &'static str>
    where
        F: FnOnce(&mut BehaviorModel, &mut TrialLedger) -> Result<Value, &'static str>,
    {
        let previous_model = self.model.clone();
        let previous_trials = self.trials.clone();
        let result = operation(&mut self.model, &mut self.trials);
        match result {
            Ok(value) => match self.store.save_joint(&self.model, &self.trials) {
                Err(error) => self.failed_save(previous_model, previous_trials, error),
                Ok(()) => {
                    if invalidate_previews {
                        self.invalidate_routine_previews();
                    }
                    Ok(value)
                }
            },
            Err(error) => {
                self.model = previous_model;
                self.trials = previous_trials;
                Err(error)
            }
        }
    }

    fn failed_save(
        &mut self,
        previous_model: BehaviorModel,
        previous_trials: TrialLedger,
        error: io::Error,
    ) -> Result<Value, &'static str> {
        if is_indeterminate_commit(&error) {
            // The new file may already be durable. NEVER retry from the old
            // snapshot: doing so could resurrect a successfully renamed
            // forget-source/all. A validated broker restart is required.
            self.persistence_uncertain = true;
            self.model.suspend_all();
            self.simulation_grants.clear();
            self.trials.forget_all();
            self.invalidate_routine_previews();
            Err("state-commit-indeterminate")
        } else {
            self.model = previous_model;
            self.trials = previous_trials;
            Err("state-save-failed")
        }
    }

    fn invalidate_routine_previews(&mut self) {
        self.routine_previews.clear();
        self.behavior_epoch = self.behavior_epoch.wrapping_add(1);
    }

    fn retire_console_session(&mut self) {
        // Keep durable behavior/outcome data unchanged. The next eligible
        // session must explicitly regrant before any disclosure or Shadow.
        self.model.suspend_all();
        if self.trials.censor_open_on_grant_loss(None) > 0
            && self.store.save_joint(&self.model, &self.trials).is_err()
        {
            // Under no circumstances can this instance finish a task from
            // a retired console; even after failed durable commit, any cold
            // restore will censor an open legacy attempt.
            self.persistence_uncertain = true;
            self.trials.forget_all();
        }
        self.simulation_grants.clear();
        self.invalidate_routine_previews();
        // Even source-free decision metadata cannot cross a session change.
        self.operation_receipts.clear();
    }

    fn record_operation(
        &mut self,
        request_id: u64,
        operation: &'static str,
        effect_class: &'static str,
        persistent: bool,
        is_forget_all: bool,
        result: &Result<Value, &'static str>,
    ) -> OperationReceipt {
        self.operation_sequence = self.operation_sequence.wrapping_add(1);
        let committed = if result.as_ref().err() == Some(&"state-commit-indeterminate") {
            "unknown"
        } else if result.is_err() {
            "not-committed"
        } else if persistent {
            "committed"
        } else {
            "not-applicable"
        };
        let receipt = OperationReceipt {
            broker_instance_id: self.broker_instance_id,
            sequence: self.operation_sequence,
            request_id,
            operation,
            decision: if result.is_ok() {
                "accepted"
            } else {
                "rejected"
            },
            effect: if result.is_ok() {
                effect_class
            } else {
                "none-confirmed"
            },
            durable_commit: committed,
            verified_user_presence: false,
            real_action_receipt: false,
            causal_proof: false,
        };
        // ForgetAll must not leave earlier personal operation metadata visible
        // after deletion. The final forget receipt is volatile and content-free.
        if result.is_ok() && is_forget_all {
            self.operation_receipts.clear();
        }
        if self.operation_receipts.len() == MAX_OPERATION_RECEIPTS {
            self.operation_receipts.pop_front();
        }
        self.operation_receipts.push_back(receipt.clone());
        receipt
    }

    fn operation_audit(&self) -> Value {
        let recent: Vec<_> = self
            .operation_receipts
            .iter()
            .rev()
            .take(32)
            .cloned()
            .collect();
        json!({
            "kind": "operation-audit",
            "broker_instance_id": self.broker_instance_id,
            "volatile": true,
            "entries": recent,
            "entry_order": "newest-first",
            "tamper_evident": false,
            "durable": false,
            "core_decision_id": false,
            "user_presence_verified": false,
            "observed_effect_verified": false
        })
    }

    /// Only the exact *current* process-local source/revision grants. Never
    /// infer authority from a registered durable source, stored example, or
    /// earlier operation receipt; never return its identity or real revision.
    /// The broker's owner lock must be held by the caller.
    fn source_authority_status(&self, source_id: &str, source_revision: u64) -> Value {
        let learn = self.model.permits_learning(source_id, source_revision);
        let recommend = self.model.permits_recommending(source_id, source_revision);
        let simulate =
            recommend && self.simulation_grants.get(source_id).copied() == Some(source_revision);
        json!({
            "type":"source-authority-status",
            "broker_instance_id":self.broker_instance_id,
            "authority_epoch":self.behavior_epoch,
            "learn":learn,
            "recommend":recommend,
            "simulate":simulate,
            "execute":false,
            "volatile":true,
            "os_user_presence_verified":false
        })
    }

    fn preview_routine(
        &mut self,
        task: WorkTask,
        context: WorkContext,
    ) -> Result<Value, &'static str> {
        let advice = self.model.advise(task, context);
        let required_simulation_scopes = self.model.declared_advice_scopes(&advice);
        let draft = RoutineDraft::from_advice(advice);
        if !draft.available() {
            return Ok(routine_response(&draft, false, None, false));
        }
        let id = (0..8)
            .filter_map(|_| random_nonce().ok())
            .find(|id| {
                !self
                    .routine_previews
                    .iter()
                    .any(|preview| preview.id == *id)
            })
            .ok_or("routine-preview-unavailable")?;
        self.routine_previews.retain(|preview| {
            preview.epoch == self.behavior_epoch && preview.created.elapsed() < ROUTINE_PREVIEW_TTL
        });
        if self.routine_previews.len() == MAX_ROUTINE_PREVIEWS {
            self.routine_previews.pop_front();
        }
        let mut result = routine_response(&draft, false, Some(id), false);
        if let Some(fields) = result.as_object_mut() {
            fields.insert(
                "simulation_permission".into(),
                json!(
                    if required_simulation_scopes.as_ref().is_some_and(|scopes| {
                        scopes.iter().all(|(source, revision)| {
                            self.simulation_grants.get(source) == Some(revision)
                                && self.model.permits_recommending(source, *revision)
                        })
                    }) {
                        "granted-for-current-lineage"
                    } else {
                        "not-granted-or-lineage-unavailable"
                    }
                ),
            );
        }
        self.routine_previews.push_back(RoutinePreview {
            id,
            epoch: self.behavior_epoch,
            created: Instant::now(),
            draft,
            required_simulation_scopes,
        });
        Ok(result)
    }

    fn rehearse_routine(
        &self,
        task: WorkTask,
        context: WorkContext,
        draft_id: Option<u64>,
    ) -> Result<Value, &'static str> {
        if let Some(id) = draft_id {
            let preview = self.exact_current_preview(id, task, context)?;
            return Ok(routine_response(&preview.draft, true, Some(id), true));
        }
        // Legacy caller: a fresh unbound structural rehearsal, not a receipt
        // associated with a prior preview or proof of an external simulation.
        let draft = RoutineDraft::from_advice(self.model.advise(task, context));
        Ok(routine_response(&draft, true, None, false))
    }

    fn exact_current_preview(
        &self,
        id: u64,
        task: WorkTask,
        context: WorkContext,
    ) -> Result<&RoutinePreview, &'static str> {
        if id == 0 {
            return Err("stale-routine-preview");
        }
        let preview = self
            .routine_previews
            .iter()
            .find(|preview| preview.id == id)
            .ok_or("stale-routine-preview")?;
        if preview.epoch != self.behavior_epoch
            || preview.created.elapsed() >= ROUTINE_PREVIEW_TTL
            || preview.draft.task != task
            || preview.draft.context != context
        {
            return Err("stale-routine-preview");
        }
        Ok(preview)
    }

    fn replay_synthetic_routine(
        &self,
        id: u64,
        task: WorkTask,
        context: WorkContext,
        fixture: SyntheticFixture,
        budget_steps: u8,
        cancel_before_step: Option<u8>,
    ) -> Result<Value, &'static str> {
        // Validate fixture bounds without exposing any preview contents. A
        // stale token never authorizes a replay, let alone real execution.
        let preview = self.exact_current_preview(id, task, context)?;
        let scopes = preview
            .required_simulation_scopes
            .as_ref()
            .filter(|scopes| !scopes.is_empty())
            .ok_or("simulation-lineage-unavailable")?;
        if !scopes.iter().all(|(source, revision)| {
            self.model.permits_recommending(source, *revision)
                && self.simulation_grants.get(source) == Some(revision)
        }) {
            return Err("source-simulation-grant-required");
        }
        let result =
            replay_synthetic_fixture(&preview.draft, fixture, budget_steps, cancel_before_step)
                .map_err(|_| "invalid-synthetic-fixture")?;
        let mut value = serde_json::to_value(&result).map_err(|_| "invalid-synthetic-fixture")?;
        let fields = value.as_object_mut().ok_or("invalid-synthetic-fixture")?;
        fields.extend([
            ("kind".to_owned(), json!("synthetic-routine-replay")),
            ("draft_id".to_owned(), json!(id)),
            (
                "draft_revision".to_owned(),
                json!(preview.draft.schema_version),
            ),
            ("task".to_owned(), json!(task)),
            ("context".to_owned(), json!(context)),
            ("preview_binding".to_owned(), json!("explicit")),
            ("simulated".to_owned(), json!(true)),
            (
                "simulation_mode".to_owned(),
                json!("synthetic-fixture-only"),
            ),
            ("personal_capture_active".to_owned(), json!(false)),
            ("live_machine_data_used".to_owned(), json!(false)),
            ("action_authority".to_owned(), json!(false)),
        ]);
        Ok(value)
    }

    fn dispatch(&mut self, command: SessionCommand) -> Result<Value, &'static str> {
        if self.persistence_uncertain {
            return Err("state-store-unavailable");
        }
        match command {
            SessionCommand::Hello {} => Err("unexpected-hello"),
            SessionCommand::SystemStatus {} => Ok(machine::technical_view()),
            SessionCommand::MachineCoverage {} => Ok(machine::coverage_view()),
            SessionCommand::MachineEvidence {} => Ok(machine::evidence_view()),
            SessionCommand::OperationAudit {} => Ok(self.operation_audit()),
            SessionCommand::SourceAuthorityStatus {
                source_id,
                source_revision,
            } => Ok(self.source_authority_status(&source_id, source_revision)),
            SessionCommand::Health {} => {
                let (visible_trials, visible_outcomes) =
                    self.trials.recommend_visible_counts(&self.model);
                Ok(json!({
                "kind": "broker-health",
                "status": "ready",
                "schema_version": SCHEMA_VERSION,
                "live_grants": self.model.live_grants(),
                "live_simulation_grants": self.simulation_grants.len(),
                "stored_examples": self.model.recommend_visible_event_count(),
                "stored_examples_visibility": "current-recommend-grants-only",
                "recommend_visible_trials": visible_trials,
                "recommend_visible_outcomes": visible_outcomes,
                "personal_capture_active": false,
                "system_actuation_enabled": false,
                "console_session": "primary-eligible-at-dispatch-not-unlock-proof",
                "screen_unlock_verified": false,
                "user_presence_verified": false,
                "trial_outcomes_persisted": true,
                "authority": "user-read-and-advice"
                }))
            }
            SessionCommand::GrantSource {
                source_id,
                source_revision,
                learn,
                recommend,
            } => {
                if !learn && !recommend {
                    return Err("empty-grant");
                }
                if self.model.live_grants() >= MAX_GRANTED_SOURCES {
                    return Err("grant-limit");
                }
                let simulation_scope = source_id.clone();
                let saved = self.save_pair(true, |model, trials| {
                    model
                        .authorize_source(&source_id, source_revision, learn, recommend)
                        .map_err(|_| "source-grant-rejected")?;
                    // A grant is an ephemeral incarnation, even if source
                    // and revision are numerically unchanged. Do not let a
                    // new Learn authorization finish the prior grant's task.
                    let censored = trials.censor_open_on_grant_loss(Some(&source_id));
                    Ok(json!({
                        "kind":"source-grant",
                        "source_id": source_id,
                        "source_revision":source_revision,
                        "learn":learn,
                        "recommend":recommend,
                        "censored_previous_grant_attempts":censored,
                        "expires_on_process_exit":true,
                        "collect_behavior":false,
                        "execute_routine":false
                    }))
                });
                if saved.is_ok() {
                    // Regranting Learn/Recommend never silently retains the
                    // independent Simulate permission or an old preview.
                    self.simulation_grants.remove(&simulation_scope);
                }
                saved
            }
            SessionCommand::GrantSimulation {
                source_id,
                source_revision,
            } => {
                if !self.model.permits_recommending(&source_id, source_revision) {
                    return Err("source-recommend-grant-required");
                }
                if !self.simulation_grants.contains_key(&source_id)
                    && self.simulation_grants.len() >= MAX_GRANTED_SOURCES
                {
                    return Err("grant-limit");
                }
                self.simulation_grants
                    .insert(source_id.clone(), source_revision);
                self.invalidate_routine_previews();
                Ok(json!({
                    "kind":"simulation-grant",
                    "source_id":source_id,
                    "source_revision":source_revision,
                    "simulate_fiction_only":true,
                    "expires_on_process_exit":true,
                    "persisted":false,
                    "real_environment_access":false,
                    "execute_routine":false,
                    "verified_user_presence":false
                }))
            }
            SessionCommand::RevokeSimulation { source_id } => {
                let changed = self.simulation_grants.remove(&source_id).is_some();
                self.invalidate_routine_previews();
                Ok(json!({
                    "kind":"simulation-revoked",
                    "revoked":changed,
                    "recommend_grant_unchanged":true,
                    "real_action_receipt":false
                }))
            }
            SessionCommand::RevokeSource { source_id } => {
                let changed = self.model.revoke_source(&source_id);
                self.simulation_grants.remove(&source_id);
                self.invalidate_routine_previews();
                let censored = self.trials.censor_open_on_grant_loss(Some(&source_id));
                // Revocation always happens in RAM before any fallible disk
                // operation. Persist task cancellation as one joint commit,
                // without restoring the former grant if a write fails.
                if self.store.save_joint(&self.model, &self.trials).is_err() {
                    self.persistence_uncertain = true;
                    self.model.suspend_all();
                    self.simulation_grants.clear();
                    self.trials.forget_all();
                    return Err("state-save-failed");
                }
                Ok(json!({"kind":"source-revoked","revoked":changed,
                    "censored_open_attempts":censored, "retained_until_forget":true,
                    "task_censorship_persisted":true}))
            }
            SessionCommand::Demonstrate { example } => self.save_model(|model| {
                model.learn(example).map_err(|_| "demonstration-rejected")?;
                Ok(json!({
                    "kind":"demonstration-recorded",
                    "event_count":model.event_count(),
                    "provenance":"user-supplied-typed-example",
                    "independent_observation_verified":false
                }))
            }),
            SessionCommand::Advise { task, context } => Ok(
                json!({"kind":"behavior-advice","advice":self.model.advise(task,context),
                          "effect_estimate":"not-measured","action_authority":false}),
            ),
            SessionCommand::Correct { correction } => self.save_model(|model| {
                model
                    .correct(correction)
                    .map_err(|_| "correction-rejected")?;
                Ok(json!({"kind":"preference-corrected","correction_precedence":"explicit"}))
            }),
            SessionCommand::ClearCorrection {
                source_id,
                source_revision,
                task,
                context,
                strategy,
            } => self.save_model(|model| {
                let cleared = model
                    .clear_correction(&source_id, source_revision, task, context, strategy)
                    .map_err(|_| "correction-rejected")?;
                Ok(json!({"kind":"correction-cleared","cleared":cleared}))
            }),
            SessionCommand::ForgetSource { source_id } => {
                let scope = source_id.clone();
                let result = self.save_pair(true, |model, trials| {
                    let forgotten = model.forget_source(&source_id);
                    trials.forget_source(&source_id);
                    Ok(json!({"kind":"source-forgotten", "forgotten":forgotten}))
                });
                if result.is_ok() {
                    self.simulation_grants.remove(&scope);
                }
                result
            }
            SessionCommand::ForgetAll {} => {
                let result = self.save_pair(true, |model, trials| {
                    model.forget_all();
                    trials.forget_all();
                    Ok(json!({"kind":"memory-forgotten","forgotten":true}))
                });
                if result.is_ok() {
                    self.simulation_grants.clear();
                }
                result
            }
            SessionCommand::PreviewGoal { task, context } => Ok(json!({
                "kind":"goal-preview",
                "task":task,
                "context":context,
                "typed_goal":"investigate-approved-context",
                "estimated_outcome":"unavailable",
                "baseline":"no-action",
                "resource_budget":{"cpu_ms":50,"max_steps":2},
                "action_available":false,
                "confirmation_supported":false,
                "requires_explicit_evidence":true
            })),
            SessionCommand::PreviewRoutine { task, context } => self.preview_routine(task, context),
            SessionCommand::RehearseRoutine {
                task,
                context,
                draft_id,
            } => self.rehearse_routine(task, context, draft_id),
            SessionCommand::ReplaySyntheticRoutine {
                draft_id,
                task,
                context,
                fixture,
                budget_steps,
                cancel_before_step,
            } => self.replay_synthetic_routine(
                draft_id,
                task,
                context,
                fixture,
                budget_steps,
                cancel_before_step,
            ),
            SessionCommand::RegisterTrial { contract } => {
                if !self
                    .model
                    .permits_learning(&contract.source_id, contract.source_revision)
                {
                    return Err("source-learn-grant-required");
                }
                self.save_pair(false, |_, trials| {
                    trials.register(contract).map_err(|_| "trial-rejected")?;
                    Ok(json!({"kind":"trial-registered","persistent":true,
                        "measurement_source":"user-reported","causal_promotion":false}))
                })
            }
            SessionCommand::RecordOutcome { outcome } => {
                if !self
                    .model
                    .permits_learning(&outcome.source_id, outcome.source_revision)
                {
                    return Err("source-learn-grant-required");
                }
                self.save_pair(false, |_, trials| {
                    trials.record(outcome).map_err(|_| "outcome-rejected")?;
                    Ok(
                        json!({"kind":"outcome-recorded","observed_effect_verified":false,
                        "source":"explicit-user-report","persisted":true}),
                    )
                })
            }
            SessionCommand::EvaluateOutcome { trial_id } => {
                let (source_id, source_revision) = self
                    .trials
                    .trial_scope(trial_id)
                    .ok_or("trial-unavailable")?;
                if !self.model.permits_recommending(source_id, source_revision) {
                    return Err("source-recommend-grant-required");
                }
                Ok(json!({
                    "kind":"trial-evaluation",
                    "evaluation":self.trials.evaluate(trial_id),
                    "causal_proof":false,
                    "system_core_authority":false
                }))
            }
            SessionCommand::StartProspectiveTask {
                trial_id,
                source_id,
                source_revision,
            } => {
                if !self.model.permits_learning(&source_id, source_revision) {
                    return Err("source-learn-grant-required");
                }
                let at = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                    .ok_or("host-clock-unavailable")?;
                self.save_pair(false, |_, trials| {
                    let attempt = trials
                        .start_prospective_task(trial_id, &source_id, source_revision, at)
                        .map_err(|_| "task-start-rejected")?;
                    let (task, context, metric) = trials
                        .prospective_trial_contract_scope(trial_id, &source_id, source_revision)
                        .ok_or("trial-unavailable")?;
                    Ok(json!({
                        "kind":"prospective-task-started", "attempt": attempt,
                        "task":task, "context":context, "metric":metric,
                        "persistent":true, "original_clock":"broker-monotonic",
                        "identity":"user-initiated-receipt-not-independent-task",
                        "no_action_effect_verified":false, "action_authorized":false
                    }))
                })
            }
            SessionCommand::RecoverProspectiveTask {
                trial_id,
                source_id,
                source_revision,
            } => {
                if !self.model.permits_learning(&source_id, source_revision) {
                    return Err("source-learn-grant-required");
                }
                let attempt = self
                    .trials
                    .open_prospective_task(trial_id, &source_id, source_revision)
                    .ok_or("prospective-task-no-open-attempt")?;
                let (task, context, metric) = self
                    .trials
                    .prospective_trial_contract_scope(trial_id, &source_id, source_revision)
                    .ok_or("trial-unavailable")?;
                Ok(json!({
                    "kind":"prospective-task-recovered", "attempt":attempt,
                    "task":task, "context":context, "metric":metric,
                    "persistent":true, "original_clock":"broker-monotonic",
                    "identity":"user-initiated-receipt-not-independent-task",
                    "recovery":"read-only-original-broker-receipt",
                    "no_action_effect_verified":false, "action_authorized":false
                }))
            }
            SessionCommand::FinishProspectiveTask {
                attempt_id,
                trial_id,
                issued_at_ns,
                source_id,
                source_revision,
                reported_value,
            } => {
                if !self.model.permits_learning(&source_id, source_revision) {
                    return Err("source-learn-grant-required");
                }
                let at = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                    .ok_or("host-clock-unavailable")?;
                self.save_pair(false, |_, trials| {
                    let attempt = trials
                        .finish_prospective_task(
                            ProspectiveAttemptIdentity {
                                attempt_id,
                                trial_id,
                                issued_at_ns,
                            },
                            &source_id,
                            source_revision,
                            reported_value,
                            at,
                        )
                        .map_err(|_| "task-terminal-rejected")?;
                    Ok(json!({
                        "kind":"prospective-task-terminal", "attempt":attempt,
                        "persistent":true, "measurement_source":"explicit-user-report",
                        "independent_task_verified":false,
                        "no_action_effect_verified":false, "action_authorized":false
                    }))
                })
            }
            SessionCommand::EvaluateProspectiveTask { trial_id } => {
                let (source_id, source_revision) = self
                    .trials
                    .trial_scope(trial_id)
                    .ok_or("trial-unavailable")?;
                if !self.model.permits_recommending(source_id, source_revision) {
                    return Err("source-recommend-grant-required");
                }
                let (task, context, metric) = self
                    .trials
                    .prospective_trial_contract_scope(trial_id, source_id, source_revision)
                    .ok_or("trial-unavailable")?;
                let evaluation = self
                    .trials
                    .evaluate_prospective_task(trial_id)
                    .ok_or("trial-unavailable")?;
                Ok(json!({
                    "kind":"prospective-task-evaluation", "evaluation": evaluation,
                    "source_id":source_id, "source_revision":source_revision,
                    "task":task, "context":context, "metric":metric,
                    "causal_proof":false, "system_core_authority":false,
                    "source":"broker-anchored-user-reported-task-attempts"
                }))
            }
        }
    }
}

fn routine_response(
    draft: &RoutineDraft,
    rehearse: bool,
    draft_id: Option<u64>,
    bound: bool,
) -> Value {
    let available = draft.available();
    json!({
        "kind": if rehearse {"routine-rehearsal"} else {"routine-preview"},
        "task":draft.task,
        "context":draft.context,
        "status":if !available {"insufficient-evidence"} else if rehearse {"shadow-checked"} else {"ready"},
        "available":available,
        "steps":draft.strategies(),
        "typed_steps":draft.typed_steps,
        "max_steps":MAX_ROUTINE_STEPS,
        "draft_id":draft_id,
        "draft_revision":draft.schema_version,
        "expires_in_seconds":ROUTINE_PREVIEW_TTL.as_secs(),
        "preview_binding":if bound || !rehearse {"explicit"} else {"implicit"},
        "bound_to_prior_preview":bound,
        "imitation":draft.imitation,
        "alternative":draft.alternative,
        "simulated":rehearse,
        "simulation_mode":if rehearse {"structural-only"} else {"not-run"},
        "environment_simulated":false,
        "structural_checks_passed":rehearse && draft.structurally_valid(),
        "estimated_effect":"unknown",
        "observed_outcome":Value::Null,
        "requires_execute_grant":true,
        "execution_enabled":false,
        "real_action_receipt":false,
        "gold_evidence":false,
        "assumptions":["user-supplied-demonstrations-only","no-side-effects",
                       "no-environment-simulator","no-causal-benefit-claim"]
    })
}

fn random_nonce() -> io::Result<u64> {
    let mut file = File::open("/dev/urandom")?;
    let mut nonce = [0_u8; 8];
    file.read_exact(&mut nonce)?;
    let result = u64::from_le_bytes(nonce);
    if result == 0 {
        return Err(io::Error::other("invalid random session nonce"));
    }
    Ok(result)
}

fn read_frame(
    reader: &mut impl BufRead,
    deadline: Instant,
    mut update_read_timeout: impl FnMut(Duration) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "session frame deadline",
            ));
        }
        update_read_timeout(remaining)?;
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete request",
            ));
        }
        let used = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(available.len());
        if bytes.len().saturating_add(used) > MAX_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request exceeds limit",
            ));
        }
        let complete = available[used - 1] == b'\n';
        bytes.extend_from_slice(&available[..used]);
        reader.consume(used);
        if complete {
            break;
        }
    }
    Ok(bytes)
}

fn send_reply(stream: &mut UnixStream, reply: SessionReply, deadline: Instant) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    if bytes.len() > MAX_REPLY_BYTES {
        bytes = serde_json::to_vec(&SessionReply::error(reply.request_id, "response-too-large"))
            .map_err(io::Error::other)?;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "session response deadline",
        ));
    }
    stream.set_write_timeout(Some(remaining))?;
    stream.write_all(&bytes)?;
    stream.write_all(b"\n")?;
    stream.flush()
}

/// Opaque Darwin audit token ABI (`mach/message.h`). Its fields are never
/// inspected directly; libbsm decodes kernel-provided identities.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PeerAuditToken {
    val: [libc::c_uint; 8],
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
enum ClientTrustPolicy {
    /// Available only to explicitly opted-in local debug/test brokers.
    #[cfg(debug_assertions)]
    DevelopmentUnverified,
    /// Immutable at build time. Do not source it from peer input or runtime env.
    DeveloperId(PinnedDeveloperId),
}

#[cfg(target_os = "macos")]
impl ClientTrustPolicy {
    fn handshake_identity(self) -> &'static str {
        match self {
            #[cfg(debug_assertions)]
            Self::DevelopmentUnverified => "kernel-audit-token-uid-and-session-only",
            Self::DeveloperId(_) => "pinned-developer-id-and-kernel-audit-session-only",
        }
    }

    fn requires_unavailable_user_presence(self) -> bool {
        match self {
            // The unverified debug test mode preserves existing tests for
            // local synthetic user data. This is NOT a secure production path.
            #[cfg(debug_assertions)]
            Self::DevelopmentUnverified => false,
            Self::DeveloperId(_) => true,
        }
    }
}

#[cfg(target_os = "macos")]
#[link(name = "bsm")]
unsafe extern "C" {
    fn audit_token_to_euid(token: PeerAuditToken) -> libc::uid_t;
    fn audit_token_to_pid(token: PeerAuditToken) -> libc::pid_t;
    fn audit_token_to_asid(token: PeerAuditToken) -> libc::pid_t;
}

/// Read the broker's audit session from its own kernel task token, never from
/// an environment variable or client-provided request field.
#[cfg(target_os = "macos")]
fn own_audit_session() -> Option<libc::pid_t> {
    const TASK_AUDIT_TOKEN: libc::task_flavor_t = 15;
    let mut token = PeerAuditToken::default();
    let expected = std::mem::size_of::<PeerAuditToken>() / std::mem::size_of::<libc::natural_t>();
    let mut count = expected as libc::mach_msg_type_number_t;
    #[allow(deprecated)]
    let task = unsafe { libc::mach_task_self() };
    let result = unsafe {
        libc::task_info(
            task,
            TASK_AUDIT_TOKEN,
            (&mut token as *mut PeerAuditToken).cast(),
            &mut count,
        )
    };
    if result != 0 || count as usize != expected {
        return None;
    }
    let asid = unsafe { audit_token_to_asid(token) };
    (asid > 0).then_some(asid)
}

/// UID-level kernel peer provenance; does NOT attest signed application,
/// human consent, unlocked console or per-operation authorization.
#[cfg(target_os = "macos")]
fn admitted_peer_uid(
    socket_euid: u32,
    audit_identity: Option<(u32, libc::pid_t, libc::pid_t)>,
    broker_euid: u32,
    broker_audit_session: Option<libc::pid_t>,
) -> Option<u32> {
    match (audit_identity, broker_audit_session) {
        (Some((audit_euid, pid, peer_session)), Some(broker_session))
            if pid > 0
                && peer_session > 0
                && peer_session == broker_session
                && socket_euid == audit_euid
                && audit_euid == broker_euid =>
        {
            Some(socket_euid)
        }
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn verified_peer_token(stream: &UnixStream) -> Option<PeerAuditToken> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return None;
    }
    let mut token = PeerAuditToken::default();
    let mut length = std::mem::size_of::<PeerAuditToken>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            (&mut token as *mut PeerAuditToken).cast(),
            &mut length,
        )
    };
    if rc != 0 || length as usize != std::mem::size_of::<PeerAuditToken>() {
        return None;
    }
    let identity = unsafe {
        (
            audit_token_to_euid(token),
            audit_token_to_pid(token),
            audit_token_to_asid(token),
        )
    };
    admitted_peer_uid(
        uid,
        Some(identity),
        unsafe { libc::geteuid() },
        own_audit_session(),
    )?;
    Some(token)
}

#[cfg(test)]
fn verified_peer_uid(stream: &UnixStream) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        verified_peer_token(stream).map(|_| unsafe { libc::geteuid() })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stream;
        None
    }
}

#[cfg(target_os = "macos")]
fn authorize_peer(stream: &UnixStream, policy: ClientTrustPolicy) -> bool {
    let Some(token) = verified_peer_token(stream) else {
        return false;
    };
    match policy {
        #[cfg(debug_assertions)]
        ClientTrustPolicy::DevelopmentUnverified => true,
        ClientTrustPolicy::DeveloperId(pin) => {
            signature::verify_signed_guest(&token.val, pin) == SignatureResult::Trusted
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn authorize_peer(_stream: &UnixStream, _policy: ()) -> bool {
    false
}

#[cfg(target_os = "macos")]
type ActiveClientPolicy = ClientTrustPolicy;
#[cfg(not(target_os = "macos"))]
type ActiveClientPolicy = ();

fn destructive_operation_unavailable(policy: ActiveClientPolicy) -> bool {
    #[cfg(target_os = "macos")]
    {
        policy.requires_unavailable_user_presence()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = policy;
        true
    }
}

/// A notification observed between requests is treated as a loss of volatile
/// authority even if the primary UID later returned to the same account.
/// Run this *with the broker owner lock held* immediately before any personal
/// dispatch so a concurrent connection cannot retire grants and then have an
/// earlier connection recreate them using a stale admission decision.
/// This is NOT a screen lock/unlock check or an OS user-presence prompt.
fn current_console_under_owner_lock(owner: &mut BrokerState) -> bool {
    #[cfg(target_os = "macos")]
    let is_current = console::current_primary_console_eligible();
    #[cfg(not(target_os = "macos"))]
    let is_current = false;

    #[cfg(target_os = "macos")]
    let notification = owner
        .console_monitor
        .as_ref()
        .and_then(ConsoleLifecycleMonitor::poll_changed);
    #[cfg(not(target_os = "macos"))]
    let notification: Option<bool> = None;
    if !is_current || notification != Some(false) {
        owner.retire_console_session();
        return false;
    }
    true
}

fn current_console_or_retire(broker: &Arc<Mutex<BrokerState>>) -> bool {
    let mut owner = broker.lock().unwrap_or_else(|poison| poison.into_inner());
    current_console_under_owner_lock(&mut owner)
}

fn serve_connection(
    mut stream: UnixStream,
    broker: &Arc<Mutex<BrokerState>>,
    policy: ActiveClientPolicy,
) -> io::Result<()> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    if !authorize_peer(&stream, policy) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer authorization failed",
        ));
    }
    if !current_console_or_retire(broker) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "primary GUI console session unavailable or changed",
        ));
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let hello_frame = match read_frame(&mut reader, deadline, |remaining| {
        stream.set_read_timeout(Some(remaining))
    }) {
        Ok(frame) => frame,
        Err(_) => {
            return send_reply(
                &mut stream,
                SessionReply::error(0, "invalid-request"),
                deadline,
            )
        }
    };
    let hello = match serde_json::from_slice::<CommandEnvelope>(&hello_frame) {
        Ok(envelope) => envelope,
        Err(_) => {
            return send_reply(
                &mut stream,
                SessionReply::error(0, "invalid-request"),
                deadline,
            )
        }
    };
    if hello.schema_version != SCHEMA_VERSION || hello.request_id == 0 {
        return send_reply(
            &mut stream,
            SessionReply::error(hello.request_id, "unsupported-schema"),
            deadline,
        );
    }
    if hello.session != 0 || !matches!(hello.command, SessionCommand::Hello {}) {
        return send_reply(
            &mut stream,
            SessionReply::error(hello.request_id, "hello-required"),
            deadline,
        );
    }
    // A peer may delay its first frame for almost the whole connection
    // deadline. Never issue a new session token based solely on a console
    // eligibility check performed *before* those bytes arrived.
    if !current_console_or_retire(broker) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "primary GUI console changed before issuing hello",
        ));
    }
    let token = random_nonce()?;
    #[cfg(target_os = "macos")]
    let peer_identity = policy.handshake_identity();
    #[cfg(not(target_os = "macos"))]
    let peer_identity = "no-peer-identity-supported";
    send_reply(
        &mut stream,
        SessionReply::ok(
            hello.request_id,
            json!({
                "type":"session",
                "session":token,
                "capabilities":[
                    "system-status","machine-coverage","machine-evidence","source-authority-status","grant-source","revoke-source",
                    "grant-simulation","revoke-simulation","operation-audit",
                    "demonstrate","advise","correct","clear-correction","forget-source",
                    "forget-all","preview-goal","preview-routine","rehearse-routine","replay-synthetic-routine",
                    "register-trial","record-outcome","evaluate-outcome","health"
                ],
                "mutations": "user-presence-not-verified",
                "peer_identity": peer_identity,
                "console_eligibility": "primary-quartz-session-not-screen-unlock",
                "screen_unlock_verified": false,
                "root_authority": false
            }),
        ),
        deadline,
    )?;
    let command_frame = match read_frame(&mut reader, deadline, |remaining| {
        stream.set_read_timeout(Some(remaining))
    }) {
        Ok(frame) => frame,
        Err(_) => {
            return send_reply(
                &mut stream,
                SessionReply::error(0, "invalid-request"),
                deadline,
            )
        }
    };
    let request = match serde_json::from_slice::<CommandEnvelope>(&command_frame) {
        Ok(command) => command,
        Err(_) => {
            return send_reply(
                &mut stream,
                SessionReply::error(0, "invalid-request"),
                deadline,
            )
        }
    };
    if request.schema_version != SCHEMA_VERSION {
        return send_reply(
            &mut stream,
            SessionReply::error(request.request_id, "unsupported-schema"),
            deadline,
        );
    }
    if request.session != token || request.request_id == hello.request_id {
        return send_reply(
            &mut stream,
            SessionReply::error(request.request_id, "session-or-replay-denied"),
            deadline,
        );
    }
    // Re-evaluate the kernel peer audit session immediately before dispatch:
    // a validated hello is not durable permission if the local session drifts.
    // This does not identify a transferred FD's current writer or screen lock.
    if !authorize_peer(&stream, policy) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer audit session changed or unavailable",
        ));
    }
    let (result, receipt) = match request.command {
        // Public technical projections may perform a slow read without
        // holding the broker's personal-memory lock. They have no private
        // mutation or user evidence access.
        command @ (SessionCommand::SystemStatus {}
        | SessionCommand::MachineCoverage {}
        | SessionCommand::MachineEvidence {}) => {
            if !current_console_or_retire(broker) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "primary GUI console changed before technical query",
                ));
            }
            let fresh = broker
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .reserve_request(request.request_id);
            if !fresh {
                return send_reply(
                    &mut stream,
                    SessionReply::error(request.request_id, "session-or-replay-denied"),
                    deadline,
                );
            }
            let projection = match command {
                SessionCommand::SystemStatus {} => machine::technical_view(),
                SessionCommand::MachineCoverage {} => machine::coverage_view(),
                SessionCommand::MachineEvidence {} => machine::evidence_view(),
                _ => unreachable!("exhaustive public technical command match"),
            };
            (Ok(projection), None)
        }
        other => {
            let operation = other.operation_name();
            let effect_class = other.effect_class();
            let persistent = other.records_persistent_user_state();
            let is_forget_all = matches!(other, SessionCommand::ForgetAll {});
            let destructive = other.destructive();
            // The same lock protects eligibility observation, notification
            // consumption, ID reservation, dispatch and receipt assignment.
            // No concurrent connection may retire grants between these steps.
            let mut owner = broker.lock().unwrap_or_else(|poison| poison.into_inner());
            if !current_console_under_owner_lock(&mut owner) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "primary GUI console changed before personal operation",
                ));
            }
            if !owner.reserve_request(request.request_id) {
                drop(owner);
                return send_reply(
                    &mut stream,
                    SessionReply::error(request.request_id, "session-or-replay-denied"),
                    deadline,
                );
            }
            let result = if destructive && destructive_operation_unavailable(policy) {
                Err("os-user-presence-required")
            } else {
                owner.dispatch(other)
            };
            let receipt = owner.record_operation(
                request.request_id,
                operation,
                effect_class,
                persistent,
                is_forget_all,
                &result,
            );
            (result, Some(receipt))
        }
    };
    let mut reply = match result {
        Ok(value) => SessionReply::ok(request.request_id, value),
        Err(reason) => SessionReply::error(request.request_id, reason),
    };
    if let Some(receipt) = receipt {
        reply = reply.with_operation_receipt(receipt);
    }
    send_reply(&mut stream, reply, deadline)
}

struct SocketGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && m.dev() == self.dev && m.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn bind_private_socket(directory: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    let path = directory.join(SOCKET_FILE);
    if path.as_os_str().as_bytes().len() > 103 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AddrInUse));
            }
            fs::remove_file(&path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    // Bind with a restrictive umask so the socket is private even before
    // explicit chmod. No root-owned location or daemon socket is modified.
    let previous = unsafe { libc::umask(0o077) };
    let bound = UnixListener::bind(&path);
    unsafe { libc::umask(previous) };
    let listener = bound?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let meta = fs::symlink_metadata(&path)?;
    if !meta.file_type().is_socket()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o600
    {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok((
        listener,
        SocketGuard {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        },
    ))
}

#[cfg(target_os = "macos")]
fn release_client_policy() -> io::Result<ClientTrustPolicy> {
    // These are immutable values embedded in the binary at compile time.
    // No production Team ID has been supplied for this workspace; refusing
    // to create a socket is safer than silently treating ad-hoc as trusted.
    let pin = PinnedDeveloperId {
        team_id: option_env!("APOLLO_COMPANION_RELEASE_TEAM_ID").unwrap_or(""),
        bundle_id: option_env!("APOLLO_COMPANION_RELEASE_BUNDLE_ID").unwrap_or(""),
    };
    if signature::developer_id_requirement(pin).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing or malformed build-time Developer ID client pin",
        ));
    }
    Ok(ClientTrustPolicy::DeveloperId(pin))
}

pub fn run() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--help") && args.next().is_none() {
        println!(
            "Apollo Companion Broker, user-only. Usage: apollo-companiond [--max-connections N]"
        );
        #[cfg(debug_assertions)]
        println!("DEBUG ONLY: --dev-unverified-peer (unsafe local test) or --test-strict-peer (forced reject fixture)");
        println!("Trusted clients require compile-time release Team ID and bundle ID pins.");
        println!("Does not collect personal data, execute routines or deploy/restart the daemon.");
        return Ok(());
    }
    let mut max_connections = None;
    #[cfg(debug_assertions)]
    let mut debug_unverified = false;
    #[cfg(debug_assertions)]
    let mut debug_strict = false;
    let mut remaining = first.into_iter().chain(args);
    while let Some(arg) = remaining.next() {
        match arg.as_str() {
            "--max-connections" if max_connections.is_none() => {
                max_connections = Some(
                    remaining
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|limit| (1..=1000).contains(limit))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
                );
            }
            #[cfg(debug_assertions)]
            "--dev-unverified-peer" if !debug_unverified && !debug_strict => {
                debug_unverified = true;
            }
            #[cfg(debug_assertions)]
            "--test-strict-peer" if !debug_unverified && !debug_strict => {
                debug_strict = true;
            }
            _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
    if unsafe { libc::geteuid() } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "broker must not run as root",
        ));
    }
    #[cfg(target_os = "macos")]
    let policy = {
        #[cfg(debug_assertions)]
        {
            if debug_unverified {
                ClientTrustPolicy::DevelopmentUnverified
            } else if debug_strict {
                ClientTrustPolicy::DeveloperId(PinnedDeveloperId {
                    team_id: "AAAAAAAAAA",
                    bundle_id: "com.apollo.companion.commandcenter",
                })
            } else {
                release_client_policy()?
            }
        }
        #[cfg(not(debug_assertions))]
        {
            release_client_policy()?
        }
    };
    #[cfg(not(target_os = "macos"))]
    let policy = ();
    let store = BehaviorDiskStore::open_default()?;
    let (listener, _socket_guard) = bind_private_socket(&store.directory)?;
    let broker = Arc::new(Mutex::new(BrokerState::new(store)?));
    let active_connections = Arc::new(AtomicUsize::new(0));
    let mut owned_test_connections = Vec::new();
    eprintln!("Apollo Companion Broker ready: user-session-only, no personal capture");
    for (index, stream) in listener.incoming().enumerate() {
        if let Ok(stream) = stream {
            if active_connections.fetch_add(1, Ordering::AcqRel) >= MAX_ACTIVE_CLIENTS {
                active_connections.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let broker = Arc::clone(&broker);
            let active = Arc::clone(&active_connections);
            let worker = thread::spawn(move || {
                let _active_guard = ActiveClientGuard(active);
                let _ = serve_connection(stream, &broker, policy);
            });
            // The developer --max-connections mode waits for its exact bounded
            // set of accepted work before exiting; default mode detaches.
            if max_connections.is_some() {
                owned_test_connections.push(worker);
            }
        }
        if max_connections.is_some_and(|limit| index + 1 >= limit) {
            break;
        }
    }
    for worker in owned_test_connections {
        let _ = worker.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::behavior_evaluation::{
        MetricDirection, ObservedArm, OutcomeMetric, OutcomeOrigin,
    };
    use apollo_engine::engine::personal_behavior::{
        CorrectionKind, ExampleOrigin, Feedback, WorkStrategy,
    };

    fn temporary_broker() -> (tempfile::TempDir, BrokerState) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = BehaviorDiskStore::open_for_home(dir.path()).unwrap();
        (dir, BrokerState::new(store).unwrap())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn k01_k04_kernel_peer_token_binds_euid_and_pid_before_hello() {
        let uid = unsafe { libc::geteuid() };
        let asid = own_audit_session().expect("macOS login audit session must be available");
        assert_eq!(
            admitted_peer_uid(uid, Some((uid, 100, asid)), uid, Some(asid)),
            Some(uid)
        );
        for invalid in [
            None,
            Some((uid, 0, asid)),
            Some((uid, -1, asid)),
            Some((uid + 1, 100, asid)),
        ] {
            assert_eq!(admitted_peer_uid(uid, invalid, uid, Some(asid)), None);
        }
        assert_eq!(
            admitted_peer_uid(uid + 1, Some((uid, 100, asid)), uid, Some(asid)),
            None
        );
        assert_eq!(
            admitted_peer_uid(uid, Some((uid, 100, asid)), uid + 1, Some(asid)),
            None
        );

        // Exercise actual Darwin LOCAL_PEERTOKEN on a private Unix socket.
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join("peer-audit.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert_eq!(verified_peer_uid(&accepted), Some(uid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a01_a02_a03_rejects_cross_audit_session_even_with_matching_uid_and_pid() {
        let uid = unsafe { libc::geteuid() };
        let asid = own_audit_session().expect("audit session is required for broker admission");
        assert_eq!(
            admitted_peer_uid(uid, Some((uid, 77, asid)), uid, Some(asid)),
            Some(uid)
        );
        for invalid_session in [0, -1, asid.wrapping_add(1)] {
            assert_eq!(
                admitted_peer_uid(uid, Some((uid, 77, invalid_session)), uid, Some(asid)),
                None
            );
        }
        for missing_broker_session in [None, Some(0), Some(-1)] {
            assert_eq!(
                admitted_peer_uid(uid, Some((uid, 77, asid)), uid, missing_broker_session),
                None
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn s01_s03_developer_id_pins_are_injection_safe_and_chain_bound() {
        let good = PinnedDeveloperId {
            team_id: "ABCDEFGHIJ",
            bundle_id: "com.apollo.companion.commandcenter",
        };
        let requirement = signature::developer_id_requirement(good).unwrap();
        assert!(requirement.contains("identifier \"com.apollo.companion.commandcenter\""));
        assert!(requirement.contains("certificate 1[field.1.2.840.113635.100.6.2.6]"));
        assert!(requirement.contains("certificate leaf[field.1.2.840.113635.100.6.1.13]"));
        assert!(requirement.contains("certificate leaf[subject.OU] = \"ABCDEFGHIJ\""));
        for bad in [
            PinnedDeveloperId {
                team_id: "",
                ..good
            },
            PinnedDeveloperId {
                team_id: "aaaaaaaaaa",
                ..good
            },
            PinnedDeveloperId {
                team_id: "AAAA\"AAAAAA",
                ..good
            },
            PinnedDeveloperId {
                team_id: "AAAAAAAAAAA",
                ..good
            },
            PinnedDeveloperId {
                bundle_id: "com.apollo.\" or true",
                ..good
            },
            PinnedDeveloperId {
                bundle_id: "com..apollo",
                ..good
            },
            PinnedDeveloperId {
                bundle_id: "",
                ..good
            },
        ] {
            assert_eq!(signature::developer_id_requirement(bad), None);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn s02_s03_real_kernel_peer_does_not_pass_untrusted_developer_id_requirement() {
        // This debug test executable has no verified Apollo Developer ID pin.
        // It must not become trusted merely because Darwin reports valid code.
        let home = tempfile::TempDir::new().unwrap();
        let listener = UnixListener::bind(home.path().join("signed-guest.sock")).unwrap();
        let _client = UnixStream::connect(home.path().join("signed-guest.sock")).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let peer = verified_peer_token(&accepted).expect("real kernel token required");
        let fake = PinnedDeveloperId {
            team_id: "AAAAAAAAAA",
            bundle_id: "com.apollo.companion.commandcenter",
        };
        assert_eq!(
            signature::verify_signed_guest(&peer.val, fake),
            SignatureResult::RequirementRejected,
            "Security.framework must find real peer guest, then reject bogus Developer ID chain"
        );
        assert!(!authorize_peer(
            &accepted,
            ClientTrustPolicy::DeveloperId(fake)
        ));
    }

    #[test]
    fn session_protocol_deserialization_rejects_extra_authority() {
        let invalid = r#"{"schema_version":1,"request_id":1,"session":0,"command":{"type":"grant-source","source_id":"manual","source_revision":1,"learn":true,"recommend":true,"execute":true}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(invalid).is_err());
        let forbidden = r#"{"schema_version":1,"request_id":1,"session":0,"command":{"type":"confirm-routine"}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(forbidden).is_err());
        let canary = r#"{"schema_version":1,"request_id":1,"session":0,"command":{"type":"hello"},"secret":"canary"}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(canary).is_err());
        let forged_simulator_authority = r#"{"schema_version":1,"request_id":1,"session":1,"command":{"type":"replay-synthetic-routine","draft_id":123,"task":"debug","context":"ambiguous","fixture":"nominal","budget_steps":1,"execute":true}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(forged_simulator_authority).is_err());
        let unknown_fixture = r#"{"schema_version":1,"request_id":1,"session":1,"command":{"type":"replay-synthetic-routine","draft_id":123,"task":"debug","context":"ambiguous","fixture":"open-application","budget_steps":1}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(unknown_fixture).is_err());
        let forged_machine_evidence = r#"{"schema_version":1,"request_id":1,"session":1,"command":{"type":"machine-evidence","include_private_processes":true}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(forged_machine_evidence).is_err());
        let valid_machine_evidence = r#"{"schema_version":1,"request_id":1,"session":1,"command":{"type":"machine-evidence"}}"#;
        assert!(serde_json::from_str::<CommandEnvelope>(valid_machine_evidence).is_ok());
    }

    #[test]
    fn h01_h02_exact_authority_status_wire_rejects_extra_or_missing_fields() {
        let valid = json!({
            "schema_version": SCHEMA_VERSION,
            "request_id": 333,
            "session": 444,
            "command": {
                "type":"source-authority-status",
                "source_id":"manual",
                "source_revision":1
            }
        });
        assert!(serde_json::from_value::<CommandEnvelope>(valid.clone()).is_ok());
        for field in [
            "execute",
            "include_stored_sources",
            "dry_run",
            "user_presence",
        ] {
            let mut forged = valid.clone();
            forged["command"][field] = json!(true);
            assert!(
                serde_json::from_value::<CommandEnvelope>(forged).is_err(),
                "source-authority-status accepted undeclared {field}"
            );
        }
        for field in ["source_id", "source_revision"] {
            let mut incomplete = valid.clone();
            incomplete["command"].as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<CommandEnvelope>(incomplete).is_err(),
                "source-authority-status accepted missing {field}"
            );
        }
    }

    #[test]
    fn h02_h05_source_authority_status_is_volatile_exact_and_not_durable_discovery() {
        let (home, mut broker) = temporary_broker();
        let status = |broker: &mut BrokerState, source: &str, revision: u64| {
            broker
                .dispatch(SessionCommand::SourceAuthorityStatus {
                    source_id: source.into(),
                    source_revision: revision,
                })
                .unwrap()
        };
        let initial = status(&mut broker, "manual", 1);
        assert_eq!(initial["type"], "source-authority-status");
        assert_eq!(initial["broker_instance_id"], broker.broker_instance_id);
        assert_eq!(initial["authority_epoch"], 0);
        assert_eq!(initial.as_object().unwrap().len(), 9);
        for field in [
            "learn",
            "recommend",
            "simulate",
            "execute",
            "os_user_presence_verified",
        ] {
            assert_eq!(initial[field], false);
        }
        assert_eq!(initial["volatile"], true);
        for field in [
            "source_id",
            "source_revision",
            "registered",
            "stored_examples",
            "durable",
        ] {
            assert!(
                initial.get(field).is_none(),
                "private field disclosed: {field}"
            );
        }

        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: false,
            })
            .unwrap();
        let only_learn = status(&mut broker, "manual", 1);
        assert_eq!(only_learn["learn"], true);
        assert_eq!(only_learn["recommend"], false);
        assert_eq!(only_learn["simulate"], false);
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: false,
                recommend: true,
            })
            .unwrap();
        let only_recommend = status(&mut broker, "manual", 1);
        assert_eq!(only_recommend["learn"], false);
        assert_eq!(only_recommend["recommend"], true);
        assert_eq!(only_recommend["simulate"], false);
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(status(&mut broker, "manual", 1)["recommend"], true);
        let wrong = status(&mut broker, "manual", 999);
        let unknown = status(&mut broker, "not-registered", 1);
        for candidate in [wrong, unknown] {
            assert_eq!(candidate["learn"], false);
            assert_eq!(candidate["recommend"], false);
            assert_eq!(candidate["simulate"], false);
            assert!(candidate.get("source_revision").is_none());
        }
        broker
            .dispatch(SessionCommand::GrantSimulation {
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let simulated = status(&mut broker, "manual", 1);
        assert_eq!(simulated["simulate"], true);
        assert_eq!(simulated["execute"], false);
        assert_eq!(simulated["os_user_presence_verified"], false);
        broker
            .dispatch(SessionCommand::RevokeSimulation {
                source_id: "manual".into(),
            })
            .unwrap();
        let without_simulate = status(&mut broker, "manual", 1);
        assert_eq!(without_simulate["recommend"], true);
        assert_eq!(without_simulate["simulate"], false);
        broker
            .dispatch(SessionCommand::GrantSimulation {
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(status(&mut broker, "manual", 1)["simulate"], false);
        assert!(
            status(&mut broker, "manual", 1)["authority_epoch"]
                .as_u64()
                .unwrap()
                > initial["authority_epoch"].as_u64().unwrap()
        );

        let state_file = broker.store.directory.join("behavior-lab-v1.json");
        let before_query = fs::read(&state_file).unwrap();
        assert_eq!(status(&mut broker, "manual", 1)["learn"], true);
        assert_eq!(fs::read(&state_file).unwrap(), before_query);
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        let revoked = status(&mut broker, "manual", 1);
        assert_eq!(revoked["learn"], false);
        assert_eq!(revoked["recommend"], false);
        assert_eq!(revoked["simulate"], false);
        assert_eq!(fs::read(&state_file).unwrap(), before_query);

        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        broker
            .dispatch(SessionCommand::GrantSimulation {
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let before_retire = fs::read(&state_file).unwrap();
        broker.retire_console_session();
        assert_eq!(status(&mut broker, "manual", 1)["simulate"], false);
        assert_eq!(status(&mut broker, "manual", 1)["recommend"], false);
        assert_eq!(fs::read(&state_file).unwrap(), before_retire);
        let old_instance = broker.broker_instance_id;
        drop(broker);

        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut restarted = BrokerState::new(store).unwrap();
        let reboot = status(&mut restarted, "manual", 1);
        assert_ne!(reboot["broker_instance_id"], old_instance);
        assert_eq!(reboot["learn"], false);
        assert_eq!(reboot["recommend"], false);
        assert_eq!(reboot["simulate"], false);
        restarted
            .dispatch(SessionCommand::ForgetSource {
                source_id: "manual".into(),
            })
            .unwrap();
        let forgotten_source = status(&mut restarted, "manual", 1);
        assert_eq!(forgotten_source["learn"], false);
        assert_eq!(forgotten_source["recommend"], false);
        assert_eq!(forgotten_source["simulate"], false);
        restarted
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 2,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(status(&mut restarted, "manual", 2)["learn"], true);
        restarted.dispatch(SessionCommand::ForgetAll {}).unwrap();
        let forgotten_all = status(&mut restarted, "manual", 2);
        assert_eq!(forgotten_all["learn"], false);
        assert_eq!(forgotten_all["recommend"], false);
        assert_eq!(forgotten_all["simulate"], false);
        restarted.persistence_uncertain = true;
        assert_eq!(
            restarted.dispatch(SessionCommand::SourceAuthorityStatus {
                source_id: "manual".into(),
                source_revision: 1
            }),
            Err("state-store-unavailable")
        );
    }

    #[test]
    fn o01_o04_simulate_requires_separate_revocable_exact_scope_and_fresh_preview() {
        let (home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None),
            Err("source-simulation-grant-required")
        );
        assert_eq!(
            broker.dispatch(SessionCommand::GrantSimulation {
                source_id: "manual".into(),
                source_revision: 2,
            }),
            Err("source-recommend-grant-required")
        );
        grant_simulation(&mut broker);
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        let fresh = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, fresh, SyntheticFixture::Nominal, 1, None).unwrap()
                ["shadow_world"]["transitions_applied"],
            1
        );
        assert_eq!(
            broker
                .dispatch(SessionCommand::RevokeSimulation {
                    source_id: "manual".into(),
                })
                .unwrap()["recommend_grant_unchanged"],
            true
        );
        assert_eq!(
            synthetic_replay(&mut broker, fresh, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        let new_id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, new_id, SyntheticFixture::Nominal, 1, None),
            Err("source-simulation-grant-required")
        );
        grant_simulation(&mut broker);
        // Re-authorizing Learn/Recommend does not revive Simulate.
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(broker.simulation_grants.len(), 0);
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let restored = BrokerState::new(store).unwrap();
        assert!(restored.simulation_grants.is_empty());
        assert_eq!(restored.model.live_grants(), 0);
        assert!(restored.routine_previews.is_empty());
    }

    #[test]
    fn o03_preference_correction_without_event_ids_still_has_source_lineage() {
        let (_home, mut broker) = temporary_broker();
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        broker
            .dispatch(SessionCommand::Correct {
                correction: BehaviorCorrection {
                    source_id: "manual".into(),
                    source_revision: 1,
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous,
                    strategy: WorkStrategy::Outline,
                    kind: CorrectionKind::Prefer,
                },
            })
            .unwrap();
        let draft = preview(&mut broker);
        assert!(draft["typed_steps"][0]["evidence_ids"]
            .as_array()
            .unwrap()
            .is_empty());
        let id = draft["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None),
            Err("source-simulation-grant-required")
        );
        grant_simulation(&mut broker);
        let refreshed = preview(&mut broker)["draft_id"].as_u64().unwrap();
        let result =
            synthetic_replay(&mut broker, refreshed, SyntheticFixture::Nominal, 1, None).unwrap();
        assert_eq!(result["shadow_world"]["transitions_applied"], 1);
        assert!(!result["real_action_receipt"].as_bool().unwrap());
    }

    #[test]
    fn o03_p1_old_source_omitted_from_eight_display_ids_still_requires_simulate() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker); // manual source contributed oldest event #1
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "second".into(),
                source_revision: 9,
                learn: true,
                recommend: true,
            })
            .unwrap();
        for id in 2..=9 {
            broker
                .dispatch(SessionCommand::Demonstrate {
                    example: BehaviorExample {
                        event_id: id,
                        source_id: "second".into(),
                        source_revision: 9,
                        source_sequence: id - 1,
                        task: WorkTask::Debug,
                        context: WorkContext::Ambiguous,
                        strategy: WorkStrategy::GatherEvidence,
                        origin: ExampleOrigin::UserDemonstration,
                        feedback: Feedback::Helpful,
                    },
                })
                .unwrap();
        }
        let advice = broker.model.advise(WorkTask::Debug, WorkContext::Ambiguous);
        let imitation = advice.imitation.as_ref().unwrap();
        assert_eq!(imitation.demonstrations, 9);
        assert_eq!(imitation.evidence_ids.len(), 8);
        assert!(!imitation.evidence_ids.contains(&1));
        let scopes = broker.model.declared_advice_scopes(&advice).unwrap();
        assert_eq!(scopes, vec![("manual".into(), 1), ("second".into(), 9)]);
        broker
            .dispatch(SessionCommand::GrantSimulation {
                source_id: "second".into(),
                source_revision: 9,
            })
            .unwrap();
        let before = fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap();
        let draft = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, draft, SyntheticFixture::Nominal, 1, None),
            Err("source-simulation-grant-required")
        );
        assert_eq!(
            fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap(),
            before
        );
        grant_simulation(&mut broker);
        assert_eq!(
            synthetic_replay(&mut broker, draft, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        let next = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, next, SyntheticFixture::Nominal, 1, None).unwrap()
                ["shadow_world"]["transitions_applied"],
            1
        );
    }

    #[test]
    fn o05_o06_bounded_volatile_receipts_and_unknown_commit_are_not_causal_proof() {
        let (home, mut broker) = temporary_broker();
        let first_instance = broker.broker_instance_id;
        let denied = Err("source-learn-grant-required");
        let receipt = broker.record_operation(
            11,
            "demonstrate",
            "user-declared-private-write",
            true,
            false,
            &denied,
        );
        assert_eq!(receipt.durable_commit, "not-committed");
        assert_eq!(receipt.decision, "rejected");
        assert!(!receipt.verified_user_presence);
        assert!(!receipt.causal_proof);
        let unknown = Err("state-commit-indeterminate");
        let unknown_receipt = broker.record_operation(
            12,
            "record-outcome",
            "user-declared-private-write",
            true,
            false,
            &unknown,
        );
        assert_eq!(unknown_receipt.durable_commit, "unknown");
        for request in 13..100 {
            let outcome = Ok(json!({"kind":"behavior-advice"}));
            broker.record_operation(request, "advise", "read-only", false, false, &outcome);
        }
        assert_eq!(broker.operation_receipts.len(), MAX_OPERATION_RECEIPTS);
        assert_eq!(
            broker.operation_audit()["entries"]
                .as_array()
                .unwrap()
                .len(),
            32
        );
        let forgotten = Ok(json!({"forgotten": true}));
        broker.record_operation(
            101,
            "forget-all",
            "user-declared-private-deletion",
            true,
            true,
            &forgotten,
        );
        assert_eq!(broker.operation_receipts.len(), 1);
        assert_eq!(broker.operation_receipts[0].operation, "forget-all");
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let restarted = BrokerState::new(store).unwrap();
        assert_ne!(restarted.broker_instance_id, first_instance);
        assert!(restarted.operation_receipts.is_empty());
    }

    #[test]
    fn l04_console_retirement_clears_all_grants_previews_receipts_without_erasing_data() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        grant_simulation(&mut broker);
        let id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        let outcome = Ok(json!({"status":"shadow-completed"}));
        broker.record_operation(
            700,
            "replay-synthetic-routine",
            "fictional-shadow-only",
            false,
            false,
            &outcome,
        );
        let persisted = fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap();
        assert_eq!(broker.model.live_grants(), 1);
        assert_eq!(broker.simulation_grants.len(), 1);
        assert_eq!(broker.operation_receipts.len(), 1);

        broker.retire_console_session();
        assert_eq!(broker.model.live_grants(), 0);
        assert!(broker.simulation_grants.is_empty());
        assert!(broker.routine_previews.is_empty());
        assert!(broker.operation_receipts.is_empty());
        assert_eq!(
            broker.operation_audit()["entries"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        assert!(
            broker
                .model
                .advise(WorkTask::Debug, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        assert_eq!(
            fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap(),
            persisted,
            "OS session retirement must not rewrite or erase durable personal data"
        );
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: false,
                recommend: true,
            })
            .unwrap();
        assert!(
            !broker
                .model
                .advise(WorkTask::Debug, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        assert_eq!(broker.simulation_grants.len(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn o07_destructive_release_policy_is_blocked_without_os_user_presence() {
        let release = ClientTrustPolicy::DeveloperId(PinnedDeveloperId {
            team_id: "ABCDEFGHIJ",
            bundle_id: "com.apollo.companion.commandcenter",
        });
        assert!(destructive_operation_unavailable(release));
        #[cfg(debug_assertions)]
        assert!(!destructive_operation_unavailable(
            ClientTrustPolicy::DevelopmentUnverified
        ));
    }

    #[test]
    fn u01_u02_all_zero_payload_commands_reject_any_extra_field_without_wire_change() {
        // A `deny_unknown_fields` internally tagged UNIT variant still ignores
        // injected fields. Every zero-payload command is deliberately a
        // STRUCT variant, preserving the same public JSON layout instead.
        for name in [
            "hello",
            "system-status",
            "machine-coverage",
            "machine-evidence",
            "forget-all",
            "health",
        ] {
            let command = json!({"type": name});
            let valid = json!({
                "schema_version": SCHEMA_VERSION,
                "request_id": 91,
                "session": 77,
                "command": command,
            });
            assert!(
                serde_json::from_value::<CommandEnvelope>(valid.clone()).is_ok(),
                "zero-payload v1 command must remain compatible: {name}"
            );
            for (field, value) in [
                ("execute", json!(true)),
                ("include_private_processes", json!({"mode": "all"})),
                ("source_id", json!("manual")),
                ("undocumented", Value::Null),
            ] {
                let mut forged = valid.clone();
                forged["command"][field] = value;
                assert!(
                    serde_json::from_value::<CommandEnvelope>(forged).is_err(),
                    "{name} silently accepted unknown {field}"
                );
            }
        }
    }

    #[test]
    fn w05_w06_shadow_adapter_is_bound_to_preview_and_never_persists_virtual_state() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        grant_simulation(&mut broker);
        let id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        let before = fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap();
        let result = synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 2, None).unwrap();
        let world = &result["shadow_world"];
        assert_eq!(world["kind"], "closed-memory-only");
        assert_eq!(world["origin"], "fictional-preset");
        assert_eq!(world["initial"]["revision"], 0);
        assert_eq!(world["final_state"]["revision"], 1);
        assert_eq!(world["transitions_applied"], 1);
        assert_eq!(
            result["synthetic_step_receipts"][0]["shadow_before"]["revision"],
            0
        );
        assert_eq!(
            result["synthetic_step_receipts"][0]["shadow_after"]["revision"],
            1
        );
        assert_eq!(world["real_environment_observed"], false);
        assert_eq!(world["user_outcome_observed"], false);
        assert_eq!(world["external_effects"], false);
        assert_eq!(result["real_action_receipt"], false);
        assert_eq!(result["gold_evidence"], false);
        assert_eq!(result["causal_proof"], false);
        assert_eq!(broker.trials.trial_count(), 0);
        assert_eq!(broker.trials.outcome_count(), 0);
        assert_eq!(
            fs::read(broker.store.directory.join("behavior-lab-v1.json")).unwrap(),
            before
        );
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 2, None),
            Err("stale-routine-preview")
        );
    }

    #[test]
    fn broker_grant_learn_revoke_and_forget_are_end_to_end_in_memory() {
        let (_dir, mut broker) = temporary_broker();
        let grant = broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(grant["expires_on_process_exit"], true);
        let event = BehaviorExample {
            event_id: 1,
            source_id: "manual".into(),
            source_revision: 1,
            source_sequence: 1,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            strategy: WorkStrategy::GatherEvidence,
            origin: apollo_engine::engine::personal_behavior::ExampleOrigin::UserDemonstration,
            feedback: apollo_engine::engine::personal_behavior::Feedback::Helpful,
        };
        broker
            .dispatch(SessionCommand::Demonstrate { example: event })
            .unwrap();
        let result = broker
            .dispatch(SessionCommand::Advise {
                task: WorkTask::Debug,
                context: WorkContext::Ambiguous,
            })
            .unwrap();
        assert_eq!(result["advice"]["imitation"]["strategy"], "gather-evidence");
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            broker
                .dispatch(SessionCommand::Advise {
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous
                })
                .unwrap()["advice"]["insufficient_evidence"],
            true
        );
        broker
            .dispatch(SessionCommand::ForgetSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(broker.model.event_count(), 0);
    }

    #[test]
    fn all_previews_are_action_free_even_for_real_observations() {
        let (_dir, mut broker) = temporary_broker();
        let goal = broker
            .dispatch(SessionCommand::PreviewGoal {
                task: WorkTask::Debug,
                context: WorkContext::Normal,
            })
            .unwrap();
        assert_eq!(goal["action_available"], false);
        let rehearsal = broker
            .dispatch(SessionCommand::RehearseRoutine {
                task: WorkTask::Debug,
                context: WorkContext::Normal,
                draft_id: None,
            })
            .unwrap();
        assert_eq!(rehearsal["simulated"], true);
        assert_eq!(rehearsal["execution_enabled"], false);
        assert_eq!(rehearsal["real_action_receipt"], false);
        assert_eq!(rehearsal["gold_evidence"], false);
    }

    #[test]
    fn bounded_frames_reject_incomplete_and_oversized() {
        let mut incomplete = std::io::Cursor::new(b"not-terminated".to_vec());
        assert_eq!(
            read_frame(
                &mut incomplete,
                Instant::now() + CONNECT_TIMEOUT,
                |_| Ok(()),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut giant = std::io::Cursor::new(vec![b'A'; MAX_REQUEST_BYTES + 1]);
        assert_eq!(
            read_frame(&mut giant, Instant::now() + CONNECT_TIMEOUT, |_| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn bind_rejects_symlink_and_preserves_unrelated_target() {
        use std::os::unix::fs::symlink;
        let (dir, _broker) = temporary_broker();
        let private = dir.path().join("Library/Application Support/Apollo");
        let target = dir.path().join("never-touch");
        fs::write(&target, b"original").unwrap();
        symlink(&target, private.join(SOCKET_FILE)).unwrap();
        assert!(bind_private_socket(&private).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
    }

    #[test]
    fn duplicate_request_ids_cannot_mutate_twice() {
        let (_dir, mut broker) = temporary_broker();
        assert!(broker.reserve_request(5));
        assert!(!broker.reserve_request(5));
        assert!(!broker.reserve_request(0));
    }

    #[test]
    fn trial_evaluation_requires_current_recommend_grant_for_exact_source() {
        let (_home, mut broker) = temporary_broker();
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: false,
            })
            .unwrap();
        let contract = TrialContract {
            trial_id: 3,
            source_id: "manual".into(),
            source_revision: 1,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            metric: OutcomeMetric::DurationMs,
            direction: MetricDirection::LowerIsBetter,
            minimum_practical_gain: 20.0,
            registered_at_ns: 1,
        };
        broker
            .dispatch(SessionCommand::RegisterTrial { contract })
            .unwrap();
        assert_eq!(
            broker.dispatch(SessionCommand::EvaluateOutcome { trial_id: 3 }),
            Err("source-recommend-grant-required")
        );
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert!(broker
            .dispatch(SessionCommand::EvaluateOutcome { trial_id: 3 })
            .is_ok());
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            broker.dispatch(SessionCommand::EvaluateOutcome { trial_id: 3 }),
            Err("source-recommend-grant-required")
        );
    }

    fn grant_demo(broker: &mut BrokerState) {
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        broker
            .dispatch(SessionCommand::Demonstrate {
                example: BehaviorExample {
                    event_id: 1,
                    source_id: "manual".into(),
                    source_revision: 1,
                    source_sequence: 1,
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous,
                    strategy: WorkStrategy::GatherEvidence,
                    origin: ExampleOrigin::UserDemonstration,
                    feedback: Feedback::Helpful,
                },
            })
            .unwrap();
    }

    fn registered_prospective_broker() -> (tempfile::TempDir, BrokerState) {
        let (home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        broker
            .dispatch(SessionCommand::RegisterTrial {
                contract: TrialContract {
                    trial_id: 900,
                    source_id: "manual".into(),
                    source_revision: 1,
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous,
                    metric: OutcomeMetric::DurationMs,
                    direction: MetricDirection::LowerIsBetter,
                    minimum_practical_gain: 10.0,
                    registered_at_ns: 100,
                },
            })
            .unwrap();
        (home, broker)
    }

    #[test]
    fn r81a_lost_start_reply_recovers_only_exact_current_granted_open_receipt() {
        let (home, mut broker) = registered_prospective_broker();
        // The durable write completed but the client never received BEGIN.
        let committed = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let issued = committed["attempt"].clone();
        assert_eq!(committed["metric"], "duration-ms");
        assert_eq!(committed["task"], "debug");
        assert_eq!(committed["context"], "ambiguous");
        assert_eq!(
            broker.dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("task-start-rejected"),
            "no duplicate assignment even after an ambiguous committed START"
        );
        let original = broker
            .dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        assert_eq!(original["attempt"], issued);
        assert_eq!(original["metric"], "duration-ms");
        assert_eq!(original["task"], "debug");
        assert_eq!(original["context"], "ambiguous");
        assert_eq!(original["recovery"], "read-only-original-broker-receipt");
        assert_eq!(original["action_authorized"], false);
        assert_eq!(
            broker.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 901,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("prospective-task-no-open-attempt")
        );
        assert_eq!(
            broker.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 2,
            }),
            Err("source-learn-grant-required")
        );
        let id = issued["attempt_id"].as_u64().unwrap();
        broker
            .dispatch(SessionCommand::FinishProspectiveTask {
                attempt_id: id,
                trial_id: 900,
                issued_at_ns: issued["issued_at_ns"].as_u64().unwrap(),
                source_id: "manual".into(),
                source_revision: 1,
                reported_value: None,
            })
            .unwrap();
        let evaluated = broker
            .dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 })
            .unwrap();
        assert_eq!(evaluated["source_id"], "manual");
        assert_eq!(evaluated["source_revision"], 1);
        assert_eq!(evaluated["task"], "debug");
        assert_eq!(evaluated["context"], "ambiguous");
        assert_eq!(evaluated["metric"], "duration-ms");
        assert_eq!(evaluated["evaluation"]["causal_verified"], false);
        assert_eq!(
            broker.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("prospective-task-no-open-attempt"),
            "censored attempts cannot reappear as Open"
        );
        broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            broker.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("source-learn-grant-required")
        );
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut cold = BrokerState::new(store).unwrap();
        assert_eq!(
            cold.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("source-learn-grant-required")
        );
        cold.dispatch(SessionCommand::GrantSource {
            source_id: "manual".into(),
            source_revision: 1,
            learn: true,
            recommend: true,
        })
        .unwrap();
        assert_eq!(
            cold.dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            }),
            Err("prospective-task-no-open-attempt"),
            "regrant cannot resurrect a revoked or restored Open attempt"
        );
    }

    #[test]
    fn r86f_forget_regrant_reissued_numeric_attempt_rejects_stale_finish_before_commit() {
        let (_home, mut broker) = registered_prospective_broker();
        let old = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let old_attempt = &old["attempt"];
        let id = old_attempt["attempt_id"].as_u64().unwrap();
        let old_stamp = old_attempt["issued_at_ns"].as_u64().unwrap();
        broker.dispatch(SessionCommand::ForgetAll {}).unwrap();
        grant_demo(&mut broker);
        broker
            .dispatch(SessionCommand::RegisterTrial {
                contract: TrialContract {
                    trial_id: 901,
                    source_id: "manual".into(),
                    source_revision: 1,
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous,
                    metric: OutcomeMetric::DurationMs,
                    direction: MetricDirection::LowerIsBetter,
                    minimum_practical_gain: 10.0,
                    registered_at_ns: 100,
                },
            })
            .unwrap();
        let current = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 901,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        assert_eq!(current["attempt"]["attempt_id"], id);
        let new_stamp = current["attempt"]["issued_at_ns"].as_u64().unwrap();
        assert_ne!(old_stamp, new_stamp);
        for (trial_id, issued_at_ns) in [(900, old_stamp), (901, old_stamp), (900, new_stamp)] {
            assert_eq!(
                broker.dispatch(SessionCommand::FinishProspectiveTask {
                    attempt_id: id,
                    trial_id,
                    issued_at_ns,
                    source_id: "manual".into(),
                    source_revision: 1,
                    reported_value: Some(17.0),
                }),
                Err("task-terminal-rejected"),
                "stale trial/clock receipt cannot mutate a reused numeric ID"
            );
        }
        let still_open = broker
            .dispatch(SessionCommand::RecoverProspectiveTask {
                trial_id: 901,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        assert_eq!(still_open["attempt"]["terminal"], "open");
        assert_eq!(
            still_open["attempt"]["reported_value"],
            serde_json::Value::Null
        );
        assert_eq!(
            broker
                .dispatch(SessionCommand::FinishProspectiveTask {
                    attempt_id: id,
                    trial_id: 901,
                    issued_at_ns: new_stamp,
                    source_id: "manual".into(),
                    source_revision: 1,
                    reported_value: Some(17.0),
                })
                .unwrap()["attempt"]["terminal"],
            "completed"
        );
    }

    #[test]
    fn p01_p08_prospective_broker_start_finish_revoke_regrant_censors_old_attempt() {
        let (home, mut broker) = registered_prospective_broker();
        let begin = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let attempt_id = begin["attempt"]["attempt_id"].as_u64().unwrap();
        assert_eq!(begin["attempt"]["arm"], "manual");
        assert_eq!(begin["attempt"]["cohort"], "exploratory");
        assert_eq!(begin["attempt"]["terminal"], "open");
        assert!(begin["attempt"]["issued_at_ns"].as_u64().unwrap() > 0);
        let revoked = broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(revoked["censored_open_attempts"], 1);
        assert_eq!(
            broker.dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 }),
            Err("source-recommend-grant-required")
        );
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(
            broker.dispatch(SessionCommand::FinishProspectiveTask {
                attempt_id,
                trial_id: 900,
                issued_at_ns: begin["attempt"]["issued_at_ns"].as_u64().unwrap(),
                source_id: "manual".into(),
                source_revision: 1,
                reported_value: Some(10.0),
            }),
            Err("task-terminal-rejected")
        );
        let evaluated = broker
            .dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 })
            .unwrap();
        assert_eq!(evaluated["evaluation"]["censored"], 1);
        assert_eq!(evaluated["evaluation"]["verdict"], "insufficient-evidence");
        assert_eq!(evaluated["evaluation"]["causal_verified"], false);
        assert_eq!(evaluated["evaluation"]["promoted_to_core"], false);
        let next = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        assert_eq!(next["attempt"]["arm"], "advisory");
        assert_eq!(next["attempt"]["attempt_id"], attempt_id + 1);
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut restored = BrokerState::new(store).unwrap();
        assert_eq!(restored.model.live_grants(), 0);
        restored
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(
            restored.dispatch(SessionCommand::FinishProspectiveTask {
                attempt_id: attempt_id + 1,
                trial_id: 900,
                issued_at_ns: next["attempt"]["issued_at_ns"].as_u64().unwrap(),
                source_id: "manual".into(),
                source_revision: 1,
                reported_value: Some(1.0),
            }),
            Err("task-terminal-rejected")
        );
        let evaluation = restored
            .dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 })
            .unwrap();
        assert_eq!(evaluation["evaluation"]["censored"], 2);
        assert_eq!(evaluation["evaluation"]["attempts"], 2);
        restored
            .dispatch(SessionCommand::ForgetSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            restored.dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 }),
            Err("trial-unavailable")
        );
    }

    #[test]
    fn p01a_console_retirement_durably_censors_open_task() {
        let (home, mut broker) = registered_prospective_broker();
        let first = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let attempt_id = first["attempt"]["attempt_id"].as_u64().unwrap();
        broker.retire_console_session();
        assert_eq!(broker.model.live_grants(), 0);
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(
            broker.dispatch(SessionCommand::FinishProspectiveTask {
                attempt_id,
                trial_id: 900,
                issued_at_ns: first["attempt"]["issued_at_ns"].as_u64().unwrap(),
                source_id: "manual".into(),
                source_revision: 1,
                reported_value: Some(42.0),
            }),
            Err("task-terminal-rejected")
        );
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut cold = BrokerState::new(store).unwrap();
        cold.dispatch(SessionCommand::GrantSource {
            source_id: "manual".into(),
            source_revision: 1,
            learn: true,
            recommend: true,
        })
        .unwrap();
        assert_eq!(
            cold.dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 })
                .unwrap()["evaluation"]["censored"],
            1
        );
    }

    #[test]
    fn p01c_same_revision_regrant_is_new_incarnation_not_prior_task_consent() {
        let (_home, mut broker) = registered_prospective_broker();
        let started = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        let original = started["attempt"]["attempt_id"].as_u64().unwrap();
        let regrant = broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(regrant["censored_previous_grant_attempts"], 1);
        assert_eq!(
            broker.dispatch(SessionCommand::FinishProspectiveTask {
                attempt_id: original,
                trial_id: 900,
                issued_at_ns: started["attempt"]["issued_at_ns"].as_u64().unwrap(),
                source_id: "manual".into(),
                source_revision: 1,
                reported_value: Some(10.0),
            }),
            Err("task-terminal-rejected")
        );
        let next = broker
            .dispatch(SessionCommand::StartProspectiveTask {
                trial_id: 900,
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
        assert_eq!(next["attempt"]["attempt_id"], original + 1);
        assert_eq!(next["attempt"]["arm"], "advisory");
        assert_eq!(
            broker
                .dispatch(SessionCommand::EvaluateProspectiveTask { trial_id: 900 })
                .unwrap()["evaluation"]["censored"],
            1
        );
    }

    fn grant_simulation(broker: &mut BrokerState) {
        broker
            .dispatch(SessionCommand::GrantSimulation {
                source_id: "manual".into(),
                source_revision: 1,
            })
            .unwrap();
    }

    fn preview(broker: &mut BrokerState) -> Value {
        broker
            .dispatch(SessionCommand::PreviewRoutine {
                task: WorkTask::Debug,
                context: WorkContext::Ambiguous,
            })
            .unwrap()
    }

    fn rehearse(
        broker: &mut BrokerState,
        id: Option<u64>,
        context: WorkContext,
    ) -> Result<Value, &'static str> {
        broker.dispatch(SessionCommand::RehearseRoutine {
            task: WorkTask::Debug,
            context,
            draft_id: id,
        })
    }

    fn synthetic_replay(
        broker: &mut BrokerState,
        draft_id: u64,
        fixture: SyntheticFixture,
        budget_steps: u8,
        cancel_before_step: Option<u8>,
    ) -> Result<Value, &'static str> {
        broker.dispatch(SessionCommand::ReplaySyntheticRoutine {
            draft_id,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            fixture,
            budget_steps,
            cancel_before_step,
        })
    }

    #[test]
    fn s01_s02_s03_s04_synthetic_replay_has_explicit_binding_and_no_authority() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        grant_simulation(&mut broker);
        let id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        let report = synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None).unwrap();
        assert_eq!(report["kind"], "synthetic-routine-replay");
        assert_eq!(report["draft_id"], id);
        assert_eq!(report["preview_binding"], "explicit");
        assert_eq!(report["status"], "shadow-completed");
        assert_eq!(report["mode"], "synthetic-fixture-only");
        assert_eq!(report["steps_considered"], 1);
        assert_eq!(
            report["synthetic_step_receipts"][0]["status"],
            "would-consider"
        );
        assert_eq!(report["synthetic_step_receipts"][0]["synthetic"], true);
        for name in [
            "environment_simulated",
            "execution_enabled",
            "real_action_receipt",
            "gold_evidence",
            "causal_proof",
            "action_authority",
            "live_machine_data_used",
        ] {
            assert_eq!(report[name], false, "{name}");
        }
        assert_eq!(report["observed_outcome"], Value::Null);
        assert_eq!(report["utility_estimate"], Value::Null);
        let fail = synthetic_replay(
            &mut broker,
            id,
            SyntheticFixture::ForcedStepFailure,
            8,
            None,
        )
        .unwrap();
        assert_eq!(fail["status"], "shadow-rejected");
        assert_eq!(
            fail["synthetic_step_receipts"][0]["reason"],
            "synthetic-step-failure"
        );
        let cancelled =
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 8, Some(1)).unwrap();
        assert_eq!(cancelled["status"], "shadow-cancelled");
        assert_eq!(cancelled["steps_considered"], 0);
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 0, None),
            Err("invalid-synthetic-fixture")
        );
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 9, None),
            Err("invalid-synthetic-fixture")
        );
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, Some(9)),
            Err("invalid-synthetic-fixture")
        );
        assert_eq!(
            synthetic_replay(&mut broker, 0, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        assert_eq!(broker.trials.trial_count(), 0);
    }

    #[test]
    fn s05_synthetic_replay_revoked_or_stale_ids_never_replay() {
        let (home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, id, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        let next = preview(&mut broker)["draft_id"].as_u64().unwrap();
        broker.dispatch(SessionCommand::ForgetAll {}).unwrap();
        assert_eq!(
            synthetic_replay(&mut broker, next, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut restarted = BrokerState::new(store).unwrap();
        assert_eq!(
            synthetic_replay(&mut restarted, id, SyntheticFixture::Nominal, 1, None),
            Err("stale-routine-preview")
        );
    }

    #[test]
    fn v01_v03_preview_binds_real_lineage_and_rehearsal_is_inert() {
        let (_home, mut broker) = temporary_broker();
        assert_eq!(preview(&mut broker)["status"], "insufficient-evidence");
        assert!(preview(&mut broker)["draft_id"].is_null());
        grant_demo(&mut broker);
        let draft = preview(&mut broker);
        assert_eq!(draft["status"], "ready");
        assert_eq!(draft["typed_steps"][0]["evidence_ids"][0], 1);
        assert_eq!(draft["typed_steps"][0]["kind"], "imitation");
        assert_eq!(draft["typed_steps"][0]["basis"], "demonstrated");
        let id = draft["draft_id"].as_u64().unwrap();
        let report = rehearse(&mut broker, Some(id), WorkContext::Ambiguous).unwrap();
        assert_eq!(report["status"], "shadow-checked");
        assert_eq!(report["draft_id"], id);
        assert_eq!(report["bound_to_prior_preview"], true);
        assert_eq!(report["structural_checks_passed"], true);
        assert_eq!(report["environment_simulated"], false);
        assert_eq!(report["estimated_effect"], "unknown");
        assert_eq!(report["real_action_receipt"], false);
        assert_eq!(report["observed_outcome"], Value::Null);
        assert_eq!(report["execution_enabled"], false);
        assert_eq!(report["gold_evidence"], false);
        let implicit = rehearse(&mut broker, None, WorkContext::Ambiguous).unwrap();
        assert_eq!(implicit["preview_binding"], "implicit");
        assert_eq!(implicit["bound_to_prior_preview"], false);
    }

    #[test]
    fn v04_v05_rehearsal_rejects_context_stale_and_revoked_grants() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let first = preview(&mut broker)["draft_id"].as_u64().unwrap();
        assert_eq!(
            rehearse(&mut broker, Some(0), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        assert_eq!(
            rehearse(&mut broker, Some(first), WorkContext::Incident),
            Err("stale-routine-preview")
        );
        assert_eq!(
            rehearse(
                &mut broker,
                Some(first.wrapping_add(1)),
                WorkContext::Ambiguous
            ),
            Err("stale-routine-preview")
        );
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            rehearse(&mut broker, Some(first), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        assert_eq!(preview(&mut broker)["available"], false);
        broker
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        let next = preview(&mut broker)["draft_id"].as_u64().unwrap();
        broker
            .dispatch(SessionCommand::ForgetSource {
                source_id: "manual".into(),
            })
            .unwrap();
        assert_eq!(
            rehearse(&mut broker, Some(next), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        assert_eq!(preview(&mut broker)["available"], false);
    }

    #[test]
    fn v05_any_saved_change_invalidates_even_identical_strategy_preview() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let first = preview(&mut broker)["draft_id"].as_u64().unwrap();
        broker
            .dispatch(SessionCommand::Demonstrate {
                example: BehaviorExample {
                    event_id: 2,
                    source_id: "manual".into(),
                    source_revision: 1,
                    source_sequence: 2,
                    task: WorkTask::Debug,
                    context: WorkContext::Ambiguous,
                    strategy: WorkStrategy::GatherEvidence,
                    origin: ExampleOrigin::UserDemonstration,
                    feedback: Feedback::Helpful,
                },
            })
            .unwrap();
        assert_eq!(
            rehearse(&mut broker, Some(first), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
    }

    #[test]
    fn v06_expiry_capacity_and_process_restart_do_not_revive_preview() {
        let (home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let expired = preview(&mut broker)["draft_id"].as_u64().unwrap();
        broker.routine_previews.back_mut().unwrap().created = Instant::now() - ROUTINE_PREVIEW_TTL;
        assert_eq!(
            rehearse(&mut broker, Some(expired), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        let mut ids = Vec::new();
        for _ in 0..=MAX_ROUTINE_PREVIEWS {
            ids.push(preview(&mut broker)["draft_id"].as_u64().unwrap());
        }
        assert_eq!(broker.routine_previews.len(), MAX_ROUTINE_PREVIEWS);
        assert_eq!(
            rehearse(&mut broker, Some(ids[0]), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        assert!(rehearse(
            &mut broker,
            Some(*ids.last().unwrap()),
            WorkContext::Ambiguous
        )
        .is_ok());
        let prior_id = *ids.last().unwrap();
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut restarted = BrokerState::new(store).unwrap();
        assert_eq!(
            rehearse(&mut restarted, Some(prior_id), WorkContext::Ambiguous),
            Err("stale-routine-preview")
        );
        assert_eq!(preview(&mut restarted)["available"], false);
    }

    #[test]
    fn d03_d04_post_rename_failure_disables_all_personal_reads_and_mutations() {
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let draft_id = preview(&mut broker)["draft_id"].as_u64().unwrap();
        let previous = broker.model.clone();
        let previous_trials = broker.trials.clone();
        let error = broker
            .store
            .save_with_parent_sync(&BehaviorModel::default(), |_| {
                Err(io::Error::other("injected directory sync failure"))
            })
            .unwrap_err();
        assert_eq!(
            broker.failed_save(previous, previous_trials, error),
            Err("state-commit-indeterminate")
        );
        assert!(broker.persistence_uncertain);
        assert_eq!(broker.model.live_grants(), 0);
        assert!(broker.routine_previews.is_empty());
        assert_eq!(
            broker.dispatch(SessionCommand::Health {}),
            Err("state-store-unavailable")
        );
        assert_eq!(
            broker.dispatch(SessionCommand::Advise {
                task: WorkTask::Debug,
                context: WorkContext::Ambiguous
            }),
            Err("state-store-unavailable")
        );
        assert_eq!(
            broker.dispatch(SessionCommand::ForgetAll {}),
            Err("state-store-unavailable")
        );
        assert_eq!(
            broker.dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true
            }),
            Err("state-store-unavailable")
        );
        assert_eq!(
            rehearse(&mut broker, Some(draft_id), WorkContext::Ambiguous),
            Err("state-store-unavailable")
        );
        assert_eq!(broker.store.load().unwrap().event_count(), 0);
    }

    #[test]
    fn j02_j03_trial_restore_revoke_and_forget_share_one_durable_snapshot() {
        let (home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let contract = TrialContract {
            trial_id: 55,
            source_id: "manual".into(),
            source_revision: 1,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            metric: OutcomeMetric::DurationMs,
            direction: MetricDirection::LowerIsBetter,
            minimum_practical_gain: 10.0,
            registered_at_ns: 100,
        };
        let registered = broker
            .dispatch(SessionCommand::RegisterTrial { contract })
            .unwrap();
        assert_eq!(registered["persistent"], true);
        let outcome = TrialOutcome {
            outcome_id: 30,
            episode_id: 30,
            trial_id: 55,
            source_id: "manual".into(),
            source_revision: 1,
            sequence: 1,
            observed_at_ns: 101,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            arm: ObservedArm::Manual,
            origin: OutcomeOrigin::UserReported,
            value: 150.0,
        };
        let recorded = broker
            .dispatch(SessionCommand::RecordOutcome { outcome })
            .unwrap();
        assert_eq!(recorded["persisted"], true);
        assert_eq!(
            broker.dispatch(SessionCommand::Health {}).unwrap()["recommend_visible_outcomes"],
            1
        );
        broker
            .dispatch(SessionCommand::RevokeSource {
                source_id: "manual".into(),
            })
            .unwrap();
        let no_grant = broker.dispatch(SessionCommand::Health {}).unwrap();
        assert_eq!(no_grant["recommend_visible_outcomes"], 0);
        assert_eq!(no_grant["recommend_visible_trials"], 0);
        assert_eq!(no_grant["stored_examples"], 0);
        drop(broker);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut restarted = BrokerState::new(store).unwrap();
        assert_eq!(restarted.trials.trial_count(), 1);
        assert_eq!(restarted.trials.outcome_count(), 1);
        assert_eq!(restarted.model.live_grants(), 0);
        assert_eq!(
            restarted.dispatch(SessionCommand::Health {}).unwrap()["stored_examples"],
            0
        );
        assert_eq!(
            restarted.dispatch(SessionCommand::EvaluateOutcome { trial_id: 55 }),
            Err("source-recommend-grant-required")
        );
        restarted
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: false,
                recommend: true,
            })
            .unwrap();
        let evaluation = restarted
            .dispatch(SessionCommand::EvaluateOutcome { trial_id: 55 })
            .unwrap();
        assert_eq!(evaluation["evaluation"]["manual"]["count"], 1);
        assert_eq!(evaluation["causal_proof"], false);
        assert_eq!(
            restarted.dispatch(SessionCommand::Health {}).unwrap()["stored_examples"],
            1
        );
        assert_eq!(
            restarted.dispatch(SessionCommand::Health {}).unwrap()["recommend_visible_trials"],
            1
        );
        restarted
            .dispatch(SessionCommand::ForgetSource {
                source_id: "manual".into(),
            })
            .unwrap();
        drop(restarted);
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut erased = BrokerState::new(store).unwrap();
        assert_eq!(erased.trials.trial_count(), 0);
        assert_eq!(erased.trials.outcome_count(), 0);
        erased
            .dispatch(SessionCommand::GrantSource {
                source_id: "manual".into(),
                source_revision: 1,
                learn: true,
                recommend: true,
            })
            .unwrap();
        assert_eq!(
            erased.dispatch(SessionCommand::EvaluateOutcome { trial_id: 55 }),
            Err("trial-unavailable")
        );
    }

    #[test]
    fn j06_precommit_failure_rolls_back_both_ledger_and_behavior_without_claiming_receipt() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, mut broker) = temporary_broker();
        grant_demo(&mut broker);
        let dir = broker.store.directory.clone();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let reply = broker.dispatch(SessionCommand::RegisterTrial {
            contract: TrialContract {
                trial_id: 56,
                source_id: "manual".into(),
                source_revision: 1,
                task: WorkTask::Debug,
                context: WorkContext::Ambiguous,
                metric: OutcomeMetric::DurationMs,
                direction: MetricDirection::LowerIsBetter,
                minimum_practical_gain: 10.0,
                registered_at_ns: 100,
            },
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(reply, Err("state-save-failed"));
        assert!(!broker.persistence_uncertain);
        assert_eq!(broker.trials.trial_count(), 0);
        assert_eq!(broker.store.load_joint().unwrap().1.trial_count(), 0);
        assert_eq!(broker.model.event_count(), 1);
        assert_eq!(broker.store.load().unwrap().event_count(), 1);
    }
}
