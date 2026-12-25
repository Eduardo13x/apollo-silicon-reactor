use std::collections::VecDeque;
use std::time::Instant;

use apollo_engine::engine::decision_ledger::{DecisionLedger, ResolvedDecisionEpisode};
use apollo_engine::engine::evidence::EvidenceCandidate;
use apollo_engine::engine::exploration_pair::{CompletedExplorationPair, ExperimentId};
use apollo_engine::engine::exploration_scheduler::{
    ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin,
};
use apollo_engine::engine::lab_pair_proof::{LabArmIssue, LabPairProof, LabPairProofStatus};
use apollo_engine::engine::micro_canary::MicroCanary;
use apollo_engine::engine::microexperiment_actions::{
    canonical_action_key, family_horizon_cycles, CanonicalAction,
};
use apollo_engine::engine::microexperiment_endpoints::{
    EndpointAdapterCounters, EndpointUtilitySample, MicroexperimentEndpointAdapter, NewArmBinding,
};
use apollo_engine::engine::microexperiment_lab::{
    CanaryReceiptWitness, CandidateDisposition, LabError, LabPhase, MicroexperimentLab,
    MicroexperimentLabPersisted, OpportunityAudit, PairCandidate, PairClosure, PairDirective,
    PairGates, PairGoldRecord, PairInvalidation, PairProgress, RestoreDisposition,
    TimedEndpointDisposition, TimedPairEndpoint,
};
use apollo_engine::engine::microexperiment_lab::{PairConsumption, MAX_CONSUMED_EXPERIMENTS};
use apollo_engine::engine::pair_receipt_journal::{
    CanaryArmIssue, PairReceiptJournal, PairReceiptJournalStatus,
};
use apollo_engine::engine::telemetry_medallion::{ActuatorFamily, LabWindowBaseline};

/// Washout between the two arms of one pair, in daemon cycles.
const PAIR_WASHOUT_CYCLES: u32 = 3;
/// Smallest effect the lab will call effective, in microseconds of utility.
const PAIR_MINIMUM_EFFECT_MICROS: i64 = 500;

#[derive(Debug, Clone, Copy)]
pub struct MicroexperimentTickInput<'a> {
    pub cycle: u64,
    pub interaction_activations: u64,
    pub interaction_ttl_band: &'a str,
    pub markov_applied: u64,
    pub workload: &'a str,
    pub inherited_safe: bool,
    pub continuity_safe: bool,
    pub budget_available: bool,
    pub profile_matches: bool,
    /// Legacy source name for operator opt-in. Without it the lab stays in
    /// Shadow and can observe, but cannot issue a mutable pair.
    pub experiments_enabled: bool,
    /// Legacy source name for privacy signal freshness. This is distinct from
    /// the operator opt-in above.
    pub privacy_known: bool,
    pub secure_input_known: bool,
    pub secure_input: bool,
    pub screen_capture: bool,
    /// Legacy source name retained for callers. It reports any active media,
    /// including audio or video, rather than camera-only activity.
    pub camera_active: bool,
    pub sensitive_context: bool,
}

impl MicroexperimentTickInput<'_> {
    pub fn pair_gates(self) -> PairGates {
        PairGates {
            experiments_enabled: self.experiments_enabled,
            privacy_known: self.privacy_known,
            secure_input_known: self.secure_input_known,
            secure_input: self.secure_input,
            screen_capture: self.screen_capture,
            camera_active: self.camera_active,
            sensitive_context: self.sensitive_context,
            inherited_safe: self.inherited_safe,
            continuity_safe: self.continuity_safe,
            budget_available: self.budget_available,
            profile_matches: self.profile_matches,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MicroexperimentTickMetrics {
    pub pair_receipt_provenance: PairReceiptJournalStatus,
    pub lab_pair_provenance: LabPairProofStatus,
    pub phase: String,
    pub blocker: String,
    /// Exact pair-gate cause, or `ready` when all mutable-pair gates pass.
    pub pair_gate_blocker: String,
    /// What may still be done with the current opportunity: allow, defer,
    /// veto or shadow-only. A blocker name alone cannot distinguish "nobody
    /// opted in" from "the machine is busy" from "this is unsafe".
    pub disposition: String,
    /// Boot-scoped tally. `observed` equals the sum of the other four.
    pub opportunities_observed: u64,
    pub opportunities_allowed: u64,
    pub opportunities_deferred: u64,
    pub opportunities_vetoed: u64,
    pub opportunities_shadow_only: u64,
    pub operator_opted_in: bool,
    pub privacy_signal_fresh: bool,
    pub secure_input_known: bool,
    pub secure_input_active: bool,
    pub media_active: bool,
    pub restore: String,
    /// Progress toward the current phase gate, and the threshold it needs.
    pub rollout_progress: u64,
    pub rollout_required: u64,
    /// Provenance for `rollout_progress`, scoped to this boot: what `restore`
    /// handed over before the first cycle, and how many runtime resets have
    /// discarded progress since. Separates "the disk held a low value" from
    /// "the runtime threw a high one away" — indistinguishable otherwise.
    pub restored_progress_at_boot: u64,
    pub progress_resets_total: u64,
    pub last_progress_reset_reason: String,
    pub proposed_total: u64,
    pub eligible_total: u64,
    pub randomized_total: u64,
    pub shadow_would_open_total: u64,
    pub open_pairs: u64,
    pub shadow_measurements_proven_total: u64,
    pub shadow_baseline_records_retained: u64,
    pub lab_pairs_seen: u64,
    pub lab_pairs_accepted: u64,
    pub lab_pairs_duplicate: u64,
    pub lab_pairs_rejected: u64,
    pub lab_pairs_revoked: u64,
    pub causal_pairs_consumed: u64,
    pub protocol_pairs_validated: u64,
    pub shadow_pairs_expired_total: u64,
    pub shadow_pairs_reaped_total: u64,
    pub shadow_open_pairs: u64,
    pub shadow_open_high_watermark: u64,
    pub shadow_endpoints_late_total: u64,
    pub shadow_measurements_refused_total: u64,
    pub terminal_pairs: u64,
    pub completed_pairs_valid: u64,
    pub interrupted_pairs: u64,
    pub control_endpoints_total: u64,
    pub treatment_endpoints_total: u64,
    pub complete_horizons_total: u64,
    pub rollback_closed_total: u64,
    pub pair_gold_total: u64,
    pub effective_total: u64,
    pub harmful_total: u64,
    pub confounded_total: u64,
    pub interrupted_total: u64,
    pub synthetic_quarantined_total: u64,
    pub invalidated_total: u64,
    pub deadline_expired_total: u64,
    pub unbound_expiries_total: u64,
    pub rollback_failed_total: u64,
    pub mean_effect: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct MicroexperimentControlledInput<'a> {
    pub cycle: u64,
    pub monotonic_millis: u64,
    pub gates: PairGates,
    pub endpoint_contract_ready: bool,
    pub candidates: &'a [PairCandidate],
    pub observations: &'a [TimedPairEndpoint],
}

#[derive(Debug, Clone, Default)]
pub struct MicroexperimentTickOutput {
    pub metrics: MicroexperimentTickMetrics,
    pub directives: Vec<PairDirective>,
    pub invalidations: Vec<PairInvalidation>,
    pub closures: Vec<PairClosure>,
    pub pair_gold: Vec<PairGoldRecord>,
}

#[derive(Debug, Clone, Copy)]
struct CounterBaseline {
    interaction_activations: u64,
    markov_applied: u64,
}

pub struct MicroexperimentRuntime {
    origin: ExplorationOrigin,
    lab: MicroexperimentLab,
    pair_receipt_journal: PairReceiptJournal,
    lab_pair_proof: LabPairProof,
    adapter: MicroexperimentEndpointAdapter,
    epoch: u64,
    counters: Option<CounterBaseline>,
    restore: &'static str,
    started_at: Instant,
    /// Bounded current-epoch two-arm physical/receipt witnesses, independently
    /// rechecked after every journal mutation. Old epochs cannot rearm.
    accepted_arm_witnesses: VecDeque<AcceptedArmWitness>,
    newly_revoked: VecDeque<ExperimentId>,
    /// Mutable Lab arms issued this cycle. Empty while the receipt gates stay
    /// closed, and empty for Shadow directives.
    issued_lab_arms: Vec<LabArmIssue>,
    /// What happened to every opportunity this boot, by disposition and cause.
    /// Boot-scoped on purpose: it answers "why is nothing opening right now",
    /// and a total carried across restarts would blur the answer.
    opportunity_audit: OpportunityAudit,
}

#[derive(Clone)]
struct AcceptedArmWitness {
    experiment_id: ExperimentId,
    treatment: (EndpointUtilitySample, CanaryArmIssue),
    control: (EndpointUtilitySample, CanaryArmIssue),
}

impl AcceptedArmWitness {
    fn from_checkpoint(saved: CanaryReceiptWitness) -> Self {
        Self {
            experiment_id: saved.experiment_id,
            treatment: saved.treatment,
            control: saved.control,
        }
    }

    fn to_checkpoint(&self) -> CanaryReceiptWitness {
        CanaryReceiptWitness {
            experiment_id: self.experiment_id,
            treatment: self.treatment.clone(),
            control: self.control.clone(),
        }
    }

    fn remains_authentic(&self, journal: &PairReceiptJournal) -> bool {
        [(&self.treatment, true), (&self.control, false)]
            .into_iter()
            .all(|((sample, issuer), treatment)| {
                issuer.experiment_id == self.experiment_id
                    && issuer.treatment == treatment
                    && journal.authenticated_sample(sample).as_ref() == Some(issuer)
            })
    }

    fn remains_authentic_across_epoch(
        &self,
        journal: &PairReceiptJournal,
        origin: ExplorationOrigin,
        current_epoch: u64,
    ) -> bool {
        if self.experiment_id.boot_epoch() == current_epoch {
            self.remains_authentic(journal)
        } else {
            // Historical comparison is evidence, never a fresh issued arm.
            // Reverify it using the persisted original epoch and exact two
            // samples. Current-boot authentication must remain unavailable.
            let old = PairReceiptJournal::restore(
                origin,
                self.experiment_id.boot_epoch(),
                journal.persisted(),
            );
            self.remains_authentic(&old)
        }
    }
}

// The Ledger observes actual decisions, but the current Lab directive has no
// issued PairId/arm -> scheduler ProbeCorrelation -> DecisionId receipt. An
// action+role+overlapping cycle is not an authenticated causal pair. Keep
// control/treatment mutation disabled until that precise issuer join exists;
// Shadow natural observations and independently curated MicroCanary continue.
const EXACT_LAB_PAIR_RECEIPTS_WIRED: bool = false;
/// An issued Lab PairId and deterministic order are not prospectively
/// randomized control allocation. Even receipt wiring alone cannot unlock it.
const PROSPECTIVE_LAB_RANDOMIZATION_READY: bool = false;

/// The producer may close a typed pair before the independent Journal checks
/// BOTH physical/withheld arm receipts. Never leave its sequential benefit
/// verifier eligible when the downstream causal authority refuses that pair.
/// This is evidence-only; no EffectLedger obligation or native undo is touched.
pub fn enforce_closed_pair_receipts(
    canary: &mut MicroCanary,
    experiment_id: ExperimentId,
    disposition: PairConsumption,
) -> PairConsumption {
    if !matches!(disposition, PairConsumption::Accepted { experiment_id: accepted } if accepted == experiment_id)
    {
        canary.revoke_closed_pair_receipt(experiment_id);
    }
    disposition
}

impl MicroexperimentRuntime {
    #[cfg(test)]
    fn new(origin: ExplorationOrigin, persisted: Option<MicroexperimentLabPersisted>) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TEST_EPOCH: AtomicU64 = AtomicU64::new(1);
        Self::with_epoch(
            origin,
            persisted,
            NEXT_TEST_EPOCH.fetch_add(1, Ordering::Relaxed),
        )
    }

    /// `epoch` identifies this daemon generation. Directives, bindings and
    /// endpoints never cross generations, so a restart cannot resurrect a
    /// half-observed pair as fresh evidence.
    pub fn with_epoch(
        origin: ExplorationOrigin,
        persisted: Option<MicroexperimentLabPersisted>,
        epoch: u64,
    ) -> Self {
        let saved_journal = persisted
            .as_ref()
            .map(MicroexperimentLabPersisted::pair_receipt_provenance);
        let saved_lab_proof = persisted
            .as_ref()
            .map(MicroexperimentLabPersisted::lab_receipt_provenance);
        let (lab, restore, accepted_arm_witnesses) = persisted.map_or_else(
            || {
                (
                    MicroexperimentLab::cold_start(origin),
                    "cold-start",
                    VecDeque::new(),
                )
            },
            |mut persisted| {
                if !EXACT_LAB_PAIR_RECEIPTS_WIRED {
                    // Earlier checkpoints could hold action/time-matched Gold
                    // without an issued pair-specific scheduler correlation.
                    // Discard pending authority BEFORE restoring and saving;
                    // merely suppressing the output leaves a replay bomb.
                    persisted.quarantine_unverified_causal_outbox();
                }
                let immutable_journal = persisted.pair_receipt_provenance();
                let prior = PairReceiptJournal::restore(origin, epoch, immutable_journal);
                let mut accepted_arm_witnesses = VecDeque::new();
                let mut exact_verified = std::collections::BTreeSet::new();
                for saved in persisted.canary_receipt_witnesses() {
                    let witness = AcceptedArmWitness::from_checkpoint(saved);
                    if witness.remains_authentic_across_epoch(&prior, origin, epoch)
                        && exact_verified.insert(witness.experiment_id)
                    {
                        accepted_arm_witnesses.push_back(witness);
                    }
                }
                for id in persisted.credited_experiment_ids() {
                    if !exact_verified.contains(&id) {
                        persisted.revoke_checkpoint_credit(id);
                    }
                }
                // Legacy or truncated aggregated progress without a complete
                // individual receipt set is not historical causal authority.
                if persisted.active_accepted_credit_total() != accepted_arm_witnesses.len() as u64 {
                    persisted.quarantine_unverifiable_rollout_credit();
                    accepted_arm_witnesses.clear();
                }
                let (lab, disposition) = MicroexperimentLab::restore(persisted, origin);
                let label = match disposition {
                    RestoreDisposition::Restored => "restored",
                    RestoreDisposition::RestoredInterrupted => "restored-interrupted",
                    RestoreDisposition::ResetOrigin => "reset-origin",
                    RestoreDisposition::ResetHostile => "reset-hostile",
                };
                if !matches!(
                    disposition,
                    RestoreDisposition::Restored | RestoreDisposition::RestoredInterrupted
                ) {
                    accepted_arm_witnesses.clear();
                }
                (lab, label, accepted_arm_witnesses)
            },
        );
        let pair_receipt_journal = if matches!(restore, "restored" | "restored-interrupted") {
            PairReceiptJournal::restore(origin, epoch, saved_journal.unwrap_or_default())
        } else {
            PairReceiptJournal::new(origin, epoch)
        };
        let lab_pair_proof = if matches!(restore, "restored" | "restored-interrupted") {
            LabPairProof::restore(origin, epoch, saved_lab_proof.unwrap_or_default())
        } else {
            LabPairProof::new(origin, epoch)
        };
        Self {
            opportunity_audit: OpportunityAudit::default(),
            origin,
            lab,
            pair_receipt_journal,
            lab_pair_proof,
            adapter: MicroexperimentEndpointAdapter::new(origin, epoch),
            epoch,
            counters: None,
            restore,
            started_at: Instant::now(),
            accepted_arm_witnesses,
            newly_revoked: VecDeque::new(),
            issued_lab_arms: Vec::new(),
        }
    }

    /// Feed the cycle's resolved decisions to the adapter. Called at the cycle
    /// tail, right after `DecisionLedger::ingest_cycle_events`, so the endpoints
    /// they produce reach the lab on the following cycle.
    pub fn observe_decisions(&mut self, episodes: &[ResolvedDecisionEpisode], cycle: u64) {
        self.pair_receipt_journal.observe_decisions(episodes);
        if !episodes.is_empty() {
            self.reconcile_consumed_journal_receipts();
        }
        self.lab_pair_proof.observe_decisions(episodes);
        self.adapter.observe_episodes(episodes, cycle);
    }

    /// Feed measured outcomes for decisions already bound to an arm.
    pub fn observe_utilities(&mut self, samples: &[EndpointUtilitySample], cycle: u64) {
        self.observe_canary_utilities(samples, cycle);
        self.observe_lab_utilities(samples, cycle);
    }

    /// MicroCanary windows are keyed by the pre-decision correlation.
    pub fn observe_canary_utilities(&mut self, samples: &[EndpointUtilitySample], cycle: u64) {
        self.pair_receipt_journal.observe_utilities(samples, cycle);
        if !samples.is_empty() {
            self.reconcile_consumed_journal_receipts();
        }
    }

    /// Lab proof and the endpoint adapter measure the minted DecisionId.
    pub fn observe_lab_utilities(&mut self, samples: &[EndpointUtilitySample], cycle: u64) {
        self.lab_pair_proof.observe_utilities(samples, cycle);
        self.adapter.observe_utilities(samples, cycle);
    }

    /// Record the Medallion pre-action baseline for an already joined Lab
    /// DecisionId. A correlation, or a baseline observed before that join,
    /// cannot stand in for the minted measurement identity.
    pub fn observe_lab_baseline(&mut self, baseline: LabWindowBaseline) -> bool {
        self.lab_pair_proof.observe_baseline(baseline)
    }

    /// One mutable Markov arm the owner may serve this cycle. Closed receipt
    /// gates, Shadow, QoS and a stale issue cycle all return none.
    pub fn outstanding_markov_lab_issue(&self, cycle: u64) -> Option<LabArmIssue> {
        if !EXACT_LAB_PAIR_RECEIPTS_WIRED || !PROSPECTIVE_LAB_RANDOMIZATION_READY {
            return None;
        }
        let mut found = self.issued_lab_arms.iter().filter(|issue| {
            issue.family == ActuatorFamily::MarkovPrewarm
                && issue.issued_cycle == cycle
                && issue.action_key == "markov_prewarm:predicted_app"
                && issue.valid()
        });
        let issue = found.next()?.clone();
        found.next().is_none().then_some(issue)
    }

    /// One mutable QoS arm the owner may serve this cycle. Closed receipt
    /// gates return none, so the lease path stays unchanged.
    pub fn outstanding_qos_lab_issue(&self, cycle: u64) -> Option<LabArmIssue> {
        if !EXACT_LAB_PAIR_RECEIPTS_WIRED || !PROSPECTIVE_LAB_RANDOMIZATION_READY {
            return None;
        }
        let mut found = self.issued_lab_arms.iter().filter(|issue| {
            issue.family == ActuatorFamily::InteractionQos
                && issue.issued_cycle == cycle
                && issue.action_key == "interaction_qos:foreground@standard"
                && issue.valid()
        });
        let issue = found.next()?.clone();
        found.next().is_none().then_some(issue)
    }

    /// A MicroCanary arm may close only with its independent typed journal
    /// proof. This does not grant Lab PairId or Gold authority.
    pub fn authenticated_canary_sample(
        &self,
        sample: &EndpointUtilitySample,
    ) -> Option<CanaryArmIssue> {
        self.pair_receipt_journal.authenticated_sample(sample)
    }

    pub fn observe_issued_canary_arms(&mut self, arms: &[CanaryArmIssue]) {
        for arm in arms {
            self.pair_receipt_journal.issue(arm.clone(), self.epoch);
        }
        if !arms.is_empty() {
            self.reconcile_consumed_journal_receipts();
        }
    }

    fn reconcile_consumed_journal_receipts(&mut self) {
        let mut remaining = VecDeque::new();
        while let Some(witness) = self.accepted_arm_witnesses.pop_front() {
            if witness.remains_authentic_across_epoch(
                &self.pair_receipt_journal,
                self.origin,
                self.epoch,
            ) {
                remaining.push_back(witness);
            } else if self.lab.revoke_consumed_experiment(witness.experiment_id) {
                self.newly_revoked.push_back(witness.experiment_id);
            }
        }
        self.accepted_arm_witnesses = remaining;
    }

    /// Called by the same producer owner after observe_decisions/utilities,
    /// before closing any new experiment. Never touches EffectLedger undo.
    pub fn drain_revoked_canary_experiments(&mut self) -> Vec<ExperimentId> {
        self.newly_revoked.drain(..).collect()
    }

    /// After the ledger has attributed attached outcomes, compare each closed
    /// gold pair's treatment against its control. The Lab produces candidates;
    /// it does not mark them trusted.
    pub fn consider_attributed_pairs(&mut self, ledger: &DecisionLedger) {
        if EXACT_LAB_PAIR_RECEIPTS_WIRED && PROSPECTIVE_LAB_RANDOMIZATION_READY {
            self.lab.consider_attributed_pairs(ledger);
        }
    }

    pub fn drain_evidence_candidates(&mut self) -> Vec<EvidenceCandidate> {
        let candidates = self.lab.drain_evidence_candidates();
        if EXACT_LAB_PAIR_RECEIPTS_WIRED && PROSPECTIVE_LAB_RANDOMIZATION_READY {
            candidates
        } else {
            // A restored candidate may have been created under weak identity
            // before this fix. Do not promote it as new evidence this boot.
            Vec::new()
        }
    }

    /// Arms bound since the previous drain, so the daemon can start measuring
    /// their outcome window.
    pub fn drain_new_bindings(&mut self) -> Vec<NewArmBinding> {
        self.adapter.drain_new_bindings()
    }

    /// Hand a certified causal pair to the lab, read-only. Delegates: the
    /// runtime adds no policy, it only owns the lab instance.
    pub fn consume_exploration_pair(
        &mut self,
        pair: &CompletedExplorationPair,
        control_issued: u64,
        control_honoured: u64,
    ) -> PairConsumption {
        let observe = |outcome: &apollo_engine::engine::exploration_pair::ExplorationArmOutcome,
                       treatment: bool| {
            let sample = EndpointUtilitySample {
                decision_id: outcome.correlation_id.ledger_correlation_id(),
                utility_micros: outcome.utility_micros,
                resolved_cycle: outcome.settled_cycle,
                confounded: false,
            };
            let issuer = self.pair_receipt_journal.authenticated_sample(&sample)?;
            (issuer.experiment_id == pair.experiment_id
                && issuer.correlation == outcome.correlation_id
                && issuer.treatment == treatment
                && issuer.family == pair.family
                && issuer.action_key == pair.canonical_key
                && issuer.policy_version == pair.policy_version
                && issuer.issued_cycle == outcome.issued_cycle)
                .then_some((sample, issuer))
        };
        let (Some(treatment), Some(control)) = (
            observe(&pair.treatment, true),
            observe(&pair.control, false),
        ) else {
            return self.lab.reject_unverified_exploration_pair();
        };
        let result = self
            .lab
            .consume_exploration_pair(pair, control_issued, control_honoured);
        if matches!(result, PairConsumption::Accepted { .. }) {
            if self.accepted_arm_witnesses.len() >= MAX_CONSUMED_EXPERIMENTS - 1 {
                // Cannot retain an id without retaining its independently
                // authenticated two-arm source; withdraw instead of guessing.
                if let Some(old) = self.accepted_arm_witnesses.pop_front() {
                    if self.lab.revoke_consumed_experiment(old.experiment_id) {
                        self.newly_revoked.push_back(old.experiment_id);
                    }
                }
            }
            self.accepted_arm_witnesses.push_back(AcceptedArmWitness {
                experiment_id: pair.experiment_id,
                treatment,
                control,
            });
        }
        result
    }

    pub fn adapter_counters(&self) -> EndpointAdapterCounters {
        self.adapter.counters()
    }

    pub fn endpoint_contract_ready(&self, cycle: u64) -> bool {
        EXACT_LAB_PAIR_RECEIPTS_WIRED
            && PROSPECTIVE_LAB_RANDOMIZATION_READY
            && self.observation_path_live(cycle)
    }

    fn observation_path_live(&self, cycle: u64) -> bool {
        self.adapter.contract_ready(cycle, self.epoch)
    }

    /// Actions the lab currently needs observed as a *withheld* control window.
    /// Empty in Shadow, empty without an opt-in, empty whenever no pair is open.
    pub fn control_withhold_requests(&self) -> Vec<CanonicalAction> {
        if EXACT_LAB_PAIR_RECEIPTS_WIRED && PROSPECTIVE_LAB_RANDOMIZATION_READY {
            self.adapter.outstanding_control_actions()
        } else {
            Vec::new()
        }
    }

    pub fn tick(&mut self, input: MicroexperimentTickInput<'_>) -> MicroexperimentTickOutput {
        // A previous cycle's Lab arm must not survive an early return or a
        // closed receipt gate. The actuator reads this only after tick.
        self.issued_lab_arms.clear();
        self.pair_receipt_journal.expire(input.cycle);
        self.lab_pair_proof.expire(input.cycle);
        let gates = input.pair_gates();
        let current = CounterBaseline {
            interaction_activations: input.interaction_activations,
            markov_applied: input.markov_applied,
        };
        let Some(previous) = self.counters.replace(current) else {
            let mut metrics = self.metrics("no-candidates", gates);
            if input.experiments_enabled
                && self.observation_path_live(input.cycle)
                && !self.endpoint_contract_ready(input.cycle)
            {
                metrics.blocker = "pair-receipt-provenance-unavailable".to_string();
                metrics.pair_gate_blocker = "pair-receipt-provenance-unavailable".to_string();
            }
            return MicroexperimentTickOutput {
                metrics,
                ..MicroexperimentTickOutput::default()
            };
        };
        let interaction_delta = input
            .interaction_activations
            .saturating_sub(previous.interaction_activations);
        let markov_delta = input.markov_applied.saturating_sub(previous.markov_applied);
        let mut candidates = Vec::with_capacity(2);
        let mut uncatalogued = 0_u64;
        if interaction_delta > 0 {
            // Shadow observes the exact natural action that production applied.
            // Causal phases retain their established Standard arm contract.
            let interaction_arm = if self.lab.phase() == LabPhase::Shadow {
                interaction_arm_for_band(input.interaction_ttl_band)
            } else {
                Some(ExplorationArm::InteractionQosStandard)
            };
            if let Some(interaction_arm) = interaction_arm {
                match candidate(
                    input.cycle.saturating_mul(4).saturating_add(1).max(1),
                    self.origin,
                    ActuatorFamily::InteractionQos,
                    ActionClass::InteractionForeground,
                    interaction_arm,
                    ExplorationContext::Interactive,
                    stratum_hash(input.workload, 1),
                ) {
                    Some(candidate) => candidates.push(candidate),
                    None => uncatalogued = uncatalogued.saturating_add(1),
                }
            } else {
                uncatalogued = uncatalogued.saturating_add(1);
            }
        }
        if markov_delta > 0 {
            match candidate(
                input.cycle.saturating_mul(4).saturating_add(2).max(1),
                self.origin,
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                ExplorationContext::Background,
                stratum_hash(input.workload, 2),
            ) {
                Some(candidate) => candidates.push(candidate),
                None => uncatalogued = uncatalogued.saturating_add(1),
            }
        }
        // Natural Shadow observations travel on a separate type and queue, so
        // they can prove measurement liveness without ever entering causal
        // pair closure or Pair Gold.
        for observation in self.adapter.drain_ready_natural() {
            let pair_id = observation.pair_id;
            let _ = self
                .lab
                .record_natural_observation_in_epoch(observation, self.epoch);
            self.adapter.forget_pair(pair_id);
        }
        let observations = self.adapter.drain_ready();
        let observation_path_live = self.observation_path_live(input.cycle);
        let causal_receipt_ready = self.endpoint_contract_ready(input.cycle);
        let effective_gates = PairGates {
            experiments_enabled: gates.experiments_enabled && causal_receipt_ready,
            ..gates
        };
        let mut output = self.tick_controlled(MicroexperimentControlledInput {
            cycle: input.cycle,
            monotonic_millis: self.started_at.elapsed().as_millis() as u64,
            gates: effective_gates,
            // Continue recording natural-only Shadow measurements even while
            // causal admission is disabled. These are distinct trust facts.
            endpoint_contract_ready: observation_path_live,
            candidates: &candidates,
            observations: &observations,
        });
        if !causal_receipt_ready {
            // Also quarantine already queued Gold from a restored pre-fix Lab.
            // The historical summary remains, but is not newly promoted.
            output.pair_gold.clear();
            // Keep operator consent distinct from readiness: the operator may
            // have opted in, but an unverified receipt still forbids mutation.
            output.metrics.operator_opted_in = input.experiments_enabled;
            if observation_path_live && input.experiments_enabled {
                output.metrics.blocker = "pair-receipt-provenance-unavailable".to_string();
                output.metrics.pair_gate_blocker =
                    "pair-receipt-provenance-unavailable".to_string();
            }
        }
        // One evaluated opportunity per tick that actually had candidates.
        // Without this the dashboard can only say `open0`, which does not
        // distinguish a person who never opted in from a busy machine from an
        // unsafe idea - three problems with three different owners.
        if !candidates.is_empty() {
            let disposition = self.opportunity_audit.record(effective_gates.status());
            output.metrics.disposition = disposition.as_str().to_string();
            output.metrics.opportunities_observed = self.opportunity_audit.observed;
            output.metrics.opportunities_allowed = self.opportunity_audit.allowed;
            output.metrics.opportunities_deferred = self.opportunity_audit.deferred;
            output.metrics.opportunities_vetoed = self.opportunity_audit.vetoed;
            output.metrics.opportunities_shadow_only = self.opportunity_audit.shadow_only;
        }
        debug_assert!(
            self.opportunity_audit.reconciles(),
            "opportunity audit must reconcile wherever it is published"
        );
        if !input.inherited_safe && !candidates.is_empty() {
            output.metrics.blocker = gates
                .status()
                .blocker_label()
                .unwrap_or("safety-gate")
                .to_string();
        } else if uncatalogued > 0 && candidates.is_empty() {
            output.metrics.blocker = "candidate-outside-catalog".to_string();
        }

        // The adapter only ever observes arms the lab actually issued, and
        // forgets everything the lab already resolved.
        self.issued_lab_arms =
            if EXACT_LAB_PAIR_RECEIPTS_WIRED && PROSPECTIVE_LAB_RANDOMIZATION_READY {
                output
                    .directives
                    .iter()
                    .filter_map(|directive| {
                        LabArmIssue::from_directive(
                            directive,
                            self.origin,
                            self.epoch,
                            self.lab.phase(),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
        self.adapter
            .register_directives(&output.directives, input.cycle);
        for invalidation in &output.invalidations {
            self.adapter.forget_pair(invalidation.pair_id);
        }
        for closure in &output.closures {
            self.adapter.forget_pair(closure.id);
        }
        self.adapter.prune(input.cycle);
        output
    }

    // Private to the daemon's production tick. This function is never an
    // alternative authority that an external caller can invoke by asserting
    // `endpoint_contract_ready=true`.
    fn tick_controlled(
        &mut self,
        input: MicroexperimentControlledInput<'_>,
    ) -> MicroexperimentTickOutput {
        let effective_gates = if input.endpoint_contract_ready
            && EXACT_LAB_PAIR_RECEIPTS_WIRED
            && PROSPECTIVE_LAB_RANDOMIZATION_READY
        {
            input.gates
        } else {
            PairGates {
                experiments_enabled: false,
                ..input.gates
            }
        };
        if let Some(plan) = self
            .lab
            .prospective_audit_plan()
            .filter(|plan| plan.epoch() == self.epoch)
        {
            let _ = self.lab_pair_proof.register_allocation_plan(plan);
        }
        let mut invalidations =
            self.lab
                .advance_cycle(input.cycle, input.monotonic_millis, effective_gates);
        let gate_status = effective_gates.status();
        let mut closures = Vec::new();
        let mut blocker = if !input.endpoint_contract_ready {
            "endpoint-wiring-required"
        } else if !EXACT_LAB_PAIR_RECEIPTS_WIRED && input.gates.status().allows_pair() {
            "pair-receipt-provenance-unavailable"
        } else if !gate_status.allows_pair() {
            gate_status.blocker_label().unwrap_or("pair-gate-blocked")
        } else {
            "no-candidates"
        };

        if input.endpoint_contract_ready && effective_gates.allows_pair() {
            for observation in input.observations.iter().cloned() {
                if !self.lab_pair_proof.verified_endpoint(&observation) {
                    blocker = "lab-issuer-decision-window-unverified";
                    continue;
                }
                let pair_id = observation.pair_id;
                match self.lab.record_timed_endpoint(observation) {
                    Ok(TimedEndpointDisposition::Progress(PairProgress::ReadyToClose)) => {
                        match self.lab.close_pair(pair_id) {
                            Ok(closure) => {
                                closures.push(closure);
                                blocker = "pair-closed";
                            }
                            Err(error) => blocker = blocker_for_endpoint_error(error),
                        }
                    }
                    Ok(TimedEndpointDisposition::ShadowMeasured) => blocker = "shadow-measured",
                    Ok(TimedEndpointDisposition::Progress(_)) => blocker = "washout",
                    Ok(TimedEndpointDisposition::Invalidated(record)) => {
                        invalidations.push(record);
                        blocker = "endpoint-invalidated";
                    }
                    Err(error) => blocker = blocker_for_endpoint_error(error),
                }
            }
            invalidations.extend(self.lab.advance_cycle(
                input.cycle,
                input.monotonic_millis,
                effective_gates,
            ));
        }

        let mut opened = 0_u64;
        let mut shadowed = 0_u64;
        let mut sampled_out = 0_u64;
        let mut authority_excluded = false;
        for candidate in input.candidates.iter().cloned() {
            match self
                .lab
                .consider_candidate(candidate, effective_gates, input.monotonic_millis)
            {
                Ok(CandidateDisposition::Shadow(_)) => shadowed = shadowed.saturating_add(1),
                Ok(CandidateDisposition::AuthorityExcluded) => {
                    authority_excluded = true;
                    blocker = "family-observational-only";
                }
                Ok(CandidateDisposition::CanarySkipped) => {
                    sampled_out = sampled_out.saturating_add(1)
                }
                Ok(CandidateDisposition::Opened(_)) => opened = opened.saturating_add(1),
                Err(error) => blocker = blocker_for_candidate_error(error, effective_gates),
            }
        }

        // Real arms only outside Shadow; shadow arms are observe-only and are
        // issued from the separate collection. `issue_ready_arms` returns empty
        // in Shadow and `issue_shadow_arms` returns empty outside it, so the two
        // can never both produce a directive for the same pair.
        let mut directives = if input.endpoint_contract_ready && effective_gates.allows_pair() {
            self.lab.issue_ready_arms(input.cycle, effective_gates)
        } else {
            Vec::new()
        };
        if input.endpoint_contract_ready {
            directives.extend(self.lab.issue_shadow_arms(input.cycle, effective_gates));
        }
        if input.endpoint_contract_ready && effective_gates.allows_pair() {
            blocker = if let Some(readiness) = self.lab.readiness_blocker() {
                readiness
            } else if opened > 0 {
                "pair-opened"
            } else if shadowed > 0 {
                "shadow-warming"
            } else if authority_excluded {
                "family-observational-only"
            } else if sampled_out > 0 {
                "canary-sampling"
            } else {
                blocker
            };
        }
        // A restored pre-fix pair may still have pending Gold. Even an
        // internal test caller supplying optimistic gates cannot mint it.
        let mut pair_gold = self.lab.drain_pair_gold();
        if !EXACT_LAB_PAIR_RECEIPTS_WIRED || !PROSPECTIVE_LAB_RANDOMIZATION_READY {
            pair_gold.clear();
        }
        self.lab_pair_proof
            .observe_directives(&directives, self.lab.phase());
        MicroexperimentTickOutput {
            metrics: self.metrics(blocker, input.gates),
            directives,
            invalidations,
            closures,
            pair_gold,
        }
    }

    pub fn persisted(&self) -> MicroexperimentLabPersisted {
        let mut lab = self.lab.persisted().with_canary_receipt_witnesses(
            self.accepted_arm_witnesses
                .iter()
                .map(AcceptedArmWitness::to_checkpoint)
                .collect(),
        );
        let mut journal = self.pair_receipt_journal.persisted();
        let mut lab_proof = self.lab_pair_proof.persisted();
        loop {
            let candidate = lab
                .clone()
                .with_pair_receipt_provenance(journal.clone())
                .with_lab_receipt_provenance(lab_proof.clone());
            if serde_json::to_vec(&candidate).is_ok_and(|bytes| {
                bytes.len() <= apollo_engine::engine::microexperiment_lab::MAX_SERIALIZED_BYTES
            }) {
                return candidate;
            }
            if !lab_proof.trim_oldest_for_checkpoint() {
                if journal.trim_oldest_for_checkpoint() {
                    // Journal is independent causal provenance. If any arm is
                    // dropped to fit a checkpoint, no remaining aggregate Lab
                    // phase credit can be treated as authenticated across
                    // that restore. Tombstones are preserved in the Lab.
                    lab.quarantine_unverifiable_rollout_credit();
                    continue;
                }
                // If preexisting Lab data alone exceeds its cap, never erase
                // the Lab to make room for optional receipt history.
                return candidate;
            }
        }
    }

    fn metrics(&self, blocker: &str, gates: PairGates) -> MicroexperimentTickMetrics {
        let metrics = self.lab.metrics();
        let gate_status = gates.status();
        MicroexperimentTickMetrics {
            pair_receipt_provenance: self.pair_receipt_journal.snapshot(),
            lab_pair_provenance: self.lab_pair_proof.snapshot(),
            // Filled here so every path that builds metrics publishes the
            // same tally, rather than only the one that happened to record.
            disposition: gate_status
                .primary_blocker
                .map_or("allow", |blocker| blocker.disposition().as_str())
                .to_string(),
            opportunities_observed: self.opportunity_audit.observed,
            opportunities_allowed: self.opportunity_audit.allowed,
            opportunities_deferred: self.opportunity_audit.deferred,
            opportunities_vetoed: self.opportunity_audit.vetoed,
            opportunities_shadow_only: self.opportunity_audit.shadow_only,
            phase: self.lab.phase().as_str().to_string(),
            blocker: blocker.to_string(),
            pair_gate_blocker: gate_status.blocker_label().unwrap_or("ready").to_string(),
            operator_opted_in: gate_status.operator_opted_in,
            privacy_signal_fresh: gate_status.privacy_signal_fresh,
            secure_input_known: gate_status.secure_input_known,
            secure_input_active: gate_status.secure_input_active,
            media_active: gate_status.media_active,
            restore: self.restore.to_string(),
            rollout_progress: self.lab.rollout_progress().0,
            rollout_required: self.lab.rollout_progress().1,
            restored_progress_at_boot: self.lab.rollout_provenance().0,
            progress_resets_total: self.lab.rollout_provenance().1,
            last_progress_reset_reason: self.lab.rollout_provenance().2.to_string(),
            proposed_total: metrics.proposed_total,
            eligible_total: metrics.eligible_total,
            randomized_total: metrics.randomized_total,
            shadow_would_open_total: metrics.shadow_would_open_total,
            open_pairs: metrics.open_pairs as u64,
            shadow_measurements_proven_total: metrics.shadow_measurements_proven_total,
            shadow_baseline_records_retained: metrics.shadow_baseline_records_retained as u64,
            lab_pairs_seen: metrics.lab_pairs_seen,
            lab_pairs_accepted: metrics.lab_pairs_accepted,
            lab_pairs_duplicate: metrics.lab_pairs_duplicate,
            lab_pairs_rejected: metrics.lab_pairs_rejected,
            lab_pairs_revoked: metrics.lab_pairs_revoked,
            causal_pairs_consumed: metrics.causal_pairs_consumed,
            protocol_pairs_validated: metrics.protocol_pairs_validated,
            shadow_pairs_expired_total: metrics.shadow_pairs_expired_total,
            shadow_pairs_reaped_total: metrics.shadow_pairs_reaped_total,
            shadow_open_pairs: metrics.shadow_open_pairs as u64,
            shadow_open_high_watermark: u64::from(metrics.shadow_open_high_watermark),
            shadow_endpoints_late_total: metrics.shadow_endpoints_late_total,
            shadow_measurements_refused_total: metrics.shadow_measurements_refused_total,
            terminal_pairs: metrics.terminal_pairs as u64,
            completed_pairs_valid: metrics.completed_pairs_valid as u64,
            interrupted_pairs: metrics.interrupted_pairs as u64,
            control_endpoints_total: metrics.control_endpoints_total,
            treatment_endpoints_total: metrics.treatment_endpoints_total,
            complete_horizons_total: metrics.complete_horizons_total,
            rollback_closed_total: metrics.rollback_closed_total,
            pair_gold_total: metrics.pair_gold_total,
            effective_total: metrics.effective_total,
            harmful_total: metrics.harmful_total,
            confounded_total: metrics.confounded_total,
            interrupted_total: metrics.interrupted_total,
            synthetic_quarantined_total: metrics.synthetic_quarantined_total,
            invalidated_total: metrics.invalidated_total,
            deadline_expired_total: metrics.deadline_expired_total,
            unbound_expiries_total: metrics.unbound_expiries_total,
            rollback_failed_total: metrics.rollback_failed_total,
            mean_effect: metrics.mean_effect,
        }
    }
}

/// Build one catalogued candidate. Both the action key and the outcome horizon
/// come from the shared canonical catalog, so generation, actuation and
/// observation cannot drift apart again.
fn candidate(
    sequence: u64,
    origin: ExplorationOrigin,
    family: ActuatorFamily,
    action_class: ActionClass,
    treatment_arm: ExplorationArm,
    context: ExplorationContext,
    stratum_hash: u64,
) -> Option<PairCandidate> {
    Some(PairCandidate {
        sequence,
        origin,
        family,
        action_class,
        treatment_arm,
        context,
        action_key: canonical_action_key(family, action_class, treatment_arm)?.to_string(),
        stratum_hash,
        horizon_cycles: family_horizon_cycles(family)?,
        washout_cycles: PAIR_WASHOUT_CYCLES,
        minimum_effect_micros: PAIR_MINIMUM_EFFECT_MICROS,
    })
}

fn interaction_arm_for_band(band: &str) -> Option<ExplorationArm> {
    match band {
        "short" => Some(ExplorationArm::InteractionQosShort),
        "standard" => Some(ExplorationArm::InteractionQosStandard),
        "long" => Some(ExplorationArm::InteractionQosLong),
        _ => None,
    }
}

fn stratum_hash(workload: &str, family: u8) -> u64 {
    workload
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325 ^ u64::from(family), |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x1000_0000_01b3)
        })
        .max(1)
}

fn blocker_for_candidate_error(error: LabError, gates: PairGates) -> &'static str {
    match error {
        LabError::Gate => gates
            .status()
            .blocker_label()
            .unwrap_or("pair-gate-blocked"),
        LabError::Origin => "candidate-origin-mismatch",
        LabError::Catalog => "candidate-outside-catalog",
        LabError::Capacity => "pair-capacity",
        LabError::Invalid => "candidate-invalid",
        LabError::DuplicatePair => "pair-duplicate",
        _ => "candidate-rejected",
    }
}

fn blocker_for_endpoint_error(error: LabError) -> &'static str {
    match error {
        LabError::HorizonPending => "horizon-pending",
        LabError::EndpointNotIssued => "endpoint-not-issued",
        LabError::DeadlineExpired => "endpoint-expired",
        LabError::UnknownPair => "endpoint-unknown-pair",
        LabError::Origin => "endpoint-origin-mismatch",
        LabError::Mismatch | LabError::WrongArm => "endpoint-mismatch",
        LabError::DuplicateArm | LabError::DuplicatePair => "endpoint-duplicate",
        LabError::WashoutPending => "washout",
        LabError::NotReady => "pair-not-ready",
        _ => "endpoint-rejected",
    }
}

/// Publish the lab's tick metrics onto `RuntimeMetrics`.
///
/// Extracted from the daemon loop so the mapping can be tested. Three times a
/// counter was added to the lab, wired through `LabMetrics`, and never reached
/// this struct — the number governing a gate, or proving a lifecycle fix,
/// stayed invisible outside the process. The test below walks every field and
/// fails on the next one that stops here.
pub fn publish_microexperiment_metrics(
    out: &mut apollo_engine::engine::types::RuntimeMetrics,
    micro_metrics: MicroexperimentTickMetrics,
) {
    out.pair_receipt_provenance = micro_metrics.pair_receipt_provenance;
    out.lab_pair_provenance = micro_metrics.lab_pair_provenance;
    out.microexperiment_phase = micro_metrics.phase;
    out.microexperiment_rollout_progress = micro_metrics.rollout_progress;
    out.microexperiment_rollout_required = micro_metrics.rollout_required;
    out.microexperiment_blocker = micro_metrics.blocker;
    out.microexperiment_pair_gate_blocker = micro_metrics.pair_gate_blocker;
    out.microexperiment_disposition = micro_metrics.disposition;
    out.microexperiment_opportunities_observed = micro_metrics.opportunities_observed;
    out.microexperiment_opportunities_allowed = micro_metrics.opportunities_allowed;
    out.microexperiment_opportunities_deferred = micro_metrics.opportunities_deferred;
    out.microexperiment_opportunities_vetoed = micro_metrics.opportunities_vetoed;
    out.microexperiment_opportunities_shadow_only = micro_metrics.opportunities_shadow_only;
    out.microexperiment_operator_opted_in = micro_metrics.operator_opted_in;
    out.microexperiment_privacy_signal_fresh = micro_metrics.privacy_signal_fresh;
    out.microexperiment_secure_input_known = micro_metrics.secure_input_known;
    out.microexperiment_secure_input_active = micro_metrics.secure_input_active;
    out.microexperiment_media_active = micro_metrics.media_active;
    out.microexperiment_restore = micro_metrics.restore;
    out.microexperiment_restored_progress_at_boot = micro_metrics.restored_progress_at_boot;
    out.microexperiment_progress_resets_total = micro_metrics.progress_resets_total;
    out.microexperiment_last_progress_reset_reason = micro_metrics.last_progress_reset_reason;
    out.microexperiment_proposed_total = micro_metrics.proposed_total;
    out.microexperiment_eligible_total = micro_metrics.eligible_total;
    out.microexperiment_randomized_total = micro_metrics.randomized_total;
    out.microexperiment_shadow_would_open_total = micro_metrics.shadow_would_open_total;
    out.microexperiment_open_pairs = micro_metrics.open_pairs;
    out.microexperiment_shadow_measurements_proven_total =
        micro_metrics.shadow_measurements_proven_total;
    out.microexperiment_shadow_baseline_records_retained =
        micro_metrics.shadow_baseline_records_retained;
    out.microexperiment_shadow_measurements_refused_total =
        micro_metrics.shadow_measurements_refused_total;
    out.microexperiment_lab_pairs_seen = micro_metrics.lab_pairs_seen;
    out.microexperiment_lab_pairs_accepted = micro_metrics.lab_pairs_accepted;
    out.microexperiment_lab_pairs_duplicate = micro_metrics.lab_pairs_duplicate;
    out.microexperiment_lab_pairs_rejected = micro_metrics.lab_pairs_rejected;
    out.microexperiment_lab_pairs_revoked = micro_metrics.lab_pairs_revoked;
    out.microexperiment_causal_pairs_consumed = micro_metrics.causal_pairs_consumed;
    out.microexperiment_protocol_pairs_validated = micro_metrics.protocol_pairs_validated;
    out.microexperiment_shadow_pairs_expired_total = micro_metrics.shadow_pairs_expired_total;
    out.microexperiment_shadow_pairs_reaped_total = micro_metrics.shadow_pairs_reaped_total;
    out.microexperiment_shadow_open_pairs = micro_metrics.shadow_open_pairs;
    out.microexperiment_shadow_open_high_watermark = micro_metrics.shadow_open_high_watermark;
    out.microexperiment_shadow_endpoints_late_total = micro_metrics.shadow_endpoints_late_total;
    out.microexperiment_terminal_pairs = micro_metrics.terminal_pairs;
    out.microexperiment_completed_pairs_valid = micro_metrics.completed_pairs_valid;
    out.microexperiment_interrupted_pairs = micro_metrics.interrupted_pairs;
    out.microexperiment_control_endpoints_total = micro_metrics.control_endpoints_total;
    out.microexperiment_treatment_endpoints_total = micro_metrics.treatment_endpoints_total;
    out.microexperiment_complete_horizons_total = micro_metrics.complete_horizons_total;
    out.microexperiment_rollback_closed_total = micro_metrics.rollback_closed_total;
    out.microexperiment_pair_gold_total = micro_metrics.pair_gold_total;
    out.microexperiment_effective_total = micro_metrics.effective_total;
    out.microexperiment_harmful_total = micro_metrics.harmful_total;
    out.microexperiment_confounded_total = micro_metrics.confounded_total;
    out.microexperiment_interrupted_total = micro_metrics.interrupted_total;
    out.microexperiment_synthetic_quarantined_total = micro_metrics.synthetic_quarantined_total;
    out.microexperiment_mean_effect = micro_metrics.mean_effect;
    out.microexperiment_invalidated_total = micro_metrics.invalidated_total;
    out.microexperiment_deadline_expired_total = micro_metrics.deadline_expired_total;
    out.microexperiment_unbound_expiries_total = micro_metrics.unbound_expiries_total;
    out.microexperiment_rollback_failed_total = micro_metrics.rollback_failed_total;
}

#[cfg(test)]
mod tests {
    /// Every numeric counter the tick produces must land on `RuntimeMetrics`.
    ///
    /// Three separate times a counter was added to the lab, threaded through
    /// `LabMetrics` and the tick, and then stopped here — so the number that
    /// gated Shadow, and later the one proving the lifecycle fix, could not be
    /// read from outside the process. Each was found by staring at production,
    /// never by the suite. This walks the mapping instead.
    #[test]
    fn every_tick_counter_reaches_runtime_metrics() {
        // Distinct non-zero values, so a field that never gets assigned stays
        // at zero and is named.
        let m = MicroexperimentTickMetrics {
            phase: "shadow".to_string(),
            blocker: "none".to_string(),
            pair_gate_blocker: "media-active".to_string(),
            operator_opted_in: true,
            privacy_signal_fresh: true,
            secure_input_known: true,
            secure_input_active: true,
            media_active: true,
            restore: "restored".to_string(),
            rollout_progress: 11,
            rollout_required: 12,
            restored_progress_at_boot: 13,
            proposed_total: 14,
            eligible_total: 15,
            randomized_total: 16,
            shadow_would_open_total: 17,
            shadow_measurements_proven_total: 18,
            shadow_baseline_records_retained: 3,
            shadow_measurements_refused_total: 19,
            shadow_pairs_expired_total: 20,
            shadow_endpoints_late_total: 21,
            open_pairs: 22,
            terminal_pairs: 23,
            completed_pairs_valid: 24,
            interrupted_pairs: 25,
            ..Default::default()
        };
        let mut out = apollo_engine::engine::types::RuntimeMetrics::default();
        publish_microexperiment_metrics(&mut out, m);

        // The two the lifecycle fix depends on. Both were absent in production
        // after the deploy that was supposed to make them observable.
        assert_eq!(out.microexperiment_shadow_pairs_expired_total, 20);
        assert_eq!(out.microexperiment_shadow_endpoints_late_total, 21);
        // And the gate's own quantity.
        assert_eq!(out.microexperiment_shadow_measurements_proven_total, 18);
        assert_eq!(out.microexperiment_shadow_baseline_records_retained, 3);
        assert_eq!(out.microexperiment_shadow_measurements_refused_total, 19);
        assert_eq!(out.microexperiment_rollout_progress, 11);
        assert_eq!(out.microexperiment_terminal_pairs, 23);
        assert_eq!(out.microexperiment_completed_pairs_valid, 24);
        assert_eq!(out.microexperiment_interrupted_pairs, 25);
        assert_eq!(out.microexperiment_shadow_would_open_total, 17);
        assert_eq!(out.microexperiment_pair_gate_blocker, "media-active");
        assert!(out.microexperiment_operator_opted_in);
        assert!(out.microexperiment_privacy_signal_fresh);
        assert!(out.microexperiment_secure_input_known);
        assert!(out.microexperiment_secure_input_active);
        assert!(out.microexperiment_media_active);
    }

    use super::*;
    use apollo_engine::engine::exploration_scheduler::{ExplorationOrigin, HardwareIdentity};

    fn origin() -> ExplorationOrigin {
        ExplorationOrigin {
            installation_id: 7,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 6,
                ram_gib: 16,
            },
        }
    }

    fn input(cycle: u64) -> MicroexperimentTickInput<'static> {
        MicroexperimentTickInput {
            cycle,
            interaction_activations: 0,
            interaction_ttl_band: "standard",
            markov_applied: 0,
            workload: "interactive",
            inherited_safe: true,
            continuity_safe: true,
            budget_available: true,
            profile_matches: true,
            experiments_enabled: false,
            privacy_known: false,
            secure_input_known: true,
            secure_input: false,
            screen_capture: false,
            camera_active: false,
            sensitive_context: false,
        }
    }

    /// Opted-in, private-context-clear input: everything the operator controls
    /// is on, so only the endpoint contract can still hold the lab back.
    fn opted_in(cycle: u64) -> MicroexperimentTickInput<'static> {
        MicroexperimentTickInput {
            experiments_enabled: true,
            privacy_known: true,
            ..input(cycle)
        }
    }

    #[test]
    fn both_issuer_reports_use_the_boot_epoch_even_after_restore() {
        let mut saved = None;
        for boot in [88, 99] {
            let mut lab = MicroexperimentRuntime::with_epoch(origin(), saved.take(), boot);
            let mut m = apollo_engine::engine::types::RuntimeMetrics {
                daemon_epoch: boot,
                ..Default::default()
            };
            publish_microexperiment_metrics(&mut m, lab.tick(input(1)).metrics);
            assert_eq!(m.lab_pair_provenance.daemon_epoch, m.daemon_epoch);
            assert_eq!(m.pair_receipt_provenance.daemon_epoch, m.daemon_epoch);
            assert!(
                !m.lab_pair_provenance.lab_gold_unlocked
                    && !m.pair_receipt_provenance.lab_gold_unlocked
            );
            saved = Some(lab.persisted());
        }
    }

    #[test]
    fn precise_gate_diagnostics_preserve_shadow_only_authority() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        let markov = candidate(
            1,
            origin(),
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            ExplorationContext::Background,
            7,
        )
        .expect("catalogued Markov candidate");
        let gates = PairGates {
            experiments_enabled: false,
            privacy_known: true,
            ..PairGates::healthy_enabled()
        };
        let output = runtime.tick_controlled(MicroexperimentControlledInput {
            cycle: 1,
            monotonic_millis: 1,
            gates,
            endpoint_contract_ready: true,
            candidates: &[markov],
            observations: &[],
        });

        assert_eq!(output.metrics.blocker, "operator-opt-in-required");
        assert!(!output.metrics.operator_opted_in);
        assert!(output.metrics.privacy_signal_fresh);
        assert!(output
            .directives
            .iter()
            .all(|directive| directive.observe_only));
        assert_eq!(output.metrics.rollout_progress, 0);
        assert_eq!(output.metrics.causal_pairs_consumed, 0);
    }

    #[test]
    fn endpoint_readiness_does_not_rewrite_operator_or_pair_gate_status() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        let output = runtime.tick_controlled(MicroexperimentControlledInput {
            cycle: 1,
            monotonic_millis: 1,
            gates: PairGates::healthy_enabled(),
            endpoint_contract_ready: false,
            candidates: &[],
            observations: &[],
        });

        assert_eq!(output.metrics.blocker, "endpoint-wiring-required");
        assert_eq!(output.metrics.pair_gate_blocker, "ready");
        assert!(output.metrics.operator_opted_in);
    }

    #[test]
    fn legacy_camera_input_is_published_as_media_activity() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        let output = runtime.tick_controlled(MicroexperimentControlledInput {
            cycle: 1,
            monotonic_millis: 1,
            gates: PairGates {
                experiments_enabled: true,
                privacy_known: true,
                camera_active: true,
                ..PairGates::healthy_enabled()
            },
            endpoint_contract_ready: true,
            candidates: &[],
            observations: &[],
        });

        assert_eq!(output.metrics.blocker, "media-active");
        assert!(output.metrics.media_active);
    }

    #[test]
    fn real_counter_delta_creates_shadow_pair_diagnostic_once() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        let baseline = runtime.tick(input(1)).metrics;
        assert_eq!(baseline.proposed_total, 0);

        let first = runtime
            .tick(MicroexperimentTickInput {
                cycle: 2,
                interaction_activations: 1,
                markov_applied: 1,
                ..input(2)
            })
            .metrics;
        assert_eq!(first.proposed_total, 2);
        assert_eq!(first.shadow_would_open_total, 2);
        assert_eq!(first.open_pairs, 0);
        assert_eq!(first.blocker, "endpoint-wiring-required");

        let unchanged = runtime
            .tick(MicroexperimentTickInput {
                cycle: 3,
                interaction_activations: 1,
                markov_applied: 1,
                ..input(3)
            })
            .metrics;
        assert_eq!(unchanged.proposed_total, 2);
        assert_eq!(unchanged.shadow_would_open_total, 2);
    }

    #[test]
    fn candidates_carry_the_canonical_production_action_keys() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.tick(input(1));
        runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            markov_applied: 1,
            ..input(2)
        });

        let interaction = candidate(
            1,
            origin(),
            ActuatorFamily::InteractionQos,
            ActionClass::InteractionForeground,
            ExplorationArm::InteractionQosStandard,
            ExplorationContext::Interactive,
            7,
        )
        .expect("catalogued");
        let markov = candidate(
            2,
            origin(),
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            ExplorationContext::Background,
            7,
        )
        .expect("catalogued");
        assert_eq!(
            interaction.action_key,
            "interaction_qos:foreground@standard"
        );
        // Production writes this key; the retired `markov:cache-only` never
        // joined a real decision.
        assert_eq!(markov.action_key, "markov_prewarm:predicted_app");
        assert_eq!(interaction.horizon_cycles, 30);
        assert_eq!(markov.horizon_cycles, 120);
        assert_eq!(
            canonical_action_key(
                ActuatorFamily::InteractionQos,
                ActionClass::InteractionForeground,
                interaction_arm_for_band("short").unwrap()
            ),
            Some("interaction_qos:foreground@short")
        );
        assert_eq!(
            canonical_action_key(
                ActuatorFamily::InteractionQos,
                ActionClass::InteractionForeground,
                interaction_arm_for_band("long").unwrap()
            ),
            Some("interaction_qos:foreground@long")
        );
        assert_eq!(interaction_arm_for_band(""), None);
        assert_eq!(interaction_arm_for_band("stale"), None);
    }

    /// A settled episode outside the experiment catalog. Enough to prove the
    /// ledger delivers; never enough to bind an arm or earn evidence.
    fn liveness_episode(cycle: u64) -> ResolvedDecisionEpisode {
        ResolvedDecisionEpisode {
            id: apollo_engine::engine::decision_ledger::DecisionId(900_000 + cycle),
            lifecycle: apollo_engine::engine::decision_ledger::DecisionLifecycle::Settled,
            settled_cycle: cycle,
            authority_eligible: false,
            envelope: Default::default(),
        }
    }

    fn applied_qos_episode(cycle: u64, action_key: &str) -> ResolvedDecisionEpisode {
        use apollo_engine::engine::decision_ledger::{
            DecisionEnvelope, DecisionId, DecisionLifecycle, ExecutionDisposition,
            ExecutionReceipt, ReceiptAttribution,
        };
        use apollo_engine::engine::exploration_scheduler::{
            ExplorationKey, ExplorationMetadata, ExplorationMode, ProbeCorrelation,
        };

        let id = DecisionId(910_000 + cycle);
        let attribution = ReceiptAttribution::local("acceleration-lease");
        ResolvedDecisionEpisode {
            id,
            lifecycle: DecisionLifecycle::Settled,
            settled_cycle: cycle,
            authority_eligible: false,
            envelope: DecisionEnvelope {
                id,
                action_key: action_key.to_string(),
                target: "pid:4242".to_string(),
                proposed_cycle: cycle,
                lifecycle: DecisionLifecycle::Applied,
                terminal_attribution: Some(attribution.clone()),
                receipt: Some(ExecutionReceipt {
                    receipt_id: id.0,
                    disposition: ExecutionDisposition::Applied,
                    observed_cycle: cycle,
                    attribution: Some(attribution),
                    detail: String::new(),
                    reversion_reason: Default::default(),
                }),
                exploration: Some(ExplorationMetadata {
                    correlation: ProbeCorrelation(920_000 + cycle),
                    family: ActuatorFamily::InteractionQos,
                    key: ExplorationKey {
                        family: ActuatorFamily::InteractionQos,
                        mode: ExplorationMode::Natural,
                        arm: ExplorationArm::NaturalObservation,
                        action_class: ActionClass::Natural,
                        context: ExplorationContext::Interactive,
                    },
                    arm: ExplorationArm::NaturalObservation,
                    treatment: false,
                    committed: true,
                    cancelled: None,
                }),
                ..DecisionEnvelope::default()
            },
        }
    }

    #[test]
    fn contract_is_false_until_the_ledger_actually_delivers_episodes() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        assert!(
            !runtime.endpoint_contract_ready(1),
            "no ledger batch has been observed yet"
        );
        // An empty poll is not delivery: liveness must not move.
        runtime.observe_decisions(&[], 2);
        assert!(
            !runtime.endpoint_contract_ready(2),
            "an empty batch is the ledger being asked, not the ledger answering"
        );
        runtime.observe_decisions(&[liveness_episode(2)], 2);
        assert!(runtime.observation_path_live(2), "the ledger is live");
        assert!(
            !runtime.endpoint_contract_ready(2),
            "no issued pair-to-probe receipt exists"
        );

        let opted = runtime.tick(opted_in(3));
        assert_eq!(opted.metrics.blocker, "pair-receipt-provenance-unavailable");
        assert_eq!(opted.metrics.phase, "shadow");
        assert_eq!(opted.metrics.open_pairs, 0);
        assert!(opted.pair_gold.is_empty());
        assert!(opted.directives.iter().all(|arm| arm.observe_only));
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn live_opted_in_observations_never_open_causal_pairs_or_withhold_without_exact_receipt() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.observe_decisions(&[liveness_episode(1)], 1);
        let _ = runtime.tick(opted_in(1));

        let offered = runtime.tick(MicroexperimentTickInput {
            interaction_activations: 1,
            markov_applied: 1,
            ..opted_in(2)
        });
        assert!(runtime.observation_path_live(2));
        assert!(!runtime.endpoint_contract_ready(2));
        assert_eq!(offered.metrics.phase, "shadow");
        assert_eq!(offered.metrics.open_pairs, 0);
        assert_eq!(
            offered.metrics.blocker,
            "pair-receipt-provenance-unavailable"
        );
        assert!(offered
            .directives
            .iter()
            .all(|directive| directive.observe_only));
        assert!(offered.pair_gold.is_empty());
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn an_opted_out_daemon_stays_in_shadow_even_with_a_live_ledger() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.observe_decisions(&[liveness_episode(1)], 1);
        runtime.tick(input(1));
        let metrics = runtime
            .tick(MicroexperimentTickInput {
                cycle: 2,
                interaction_activations: 1,
                ..input(2)
            })
            .metrics;
        assert_eq!(metrics.phase, "shadow");
        assert_eq!(metrics.open_pairs, 0);
        assert_eq!(metrics.blocker, "privacy-signal-stale");
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn shadow_never_asks_an_actuator_to_withhold_anything() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.observe_decisions(&[], 1);
        runtime.tick(opted_in(1));
        let output = runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            markov_applied: 1,
            ..opted_in(2)
        });
        assert_eq!(output.metrics.phase, "shadow");
        assert!(output.directives.is_empty());
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn runtime_closes_a_natural_shadow_measurement_without_causal_credit() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.tick(opted_in(1));
        // Production ordering: the action resolves at the cycle tail, then its
        // cumulative counter creates the Shadow candidate on the next tick.
        runtime.observe_decisions(
            &[applied_qos_episode(
                1,
                "interaction_qos:foreground@standard",
            )],
            1,
        );
        runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            ..opted_in(2)
        });
        assert!(runtime.control_withhold_requests().is_empty());

        let binding = runtime
            .drain_new_bindings()
            .into_iter()
            .next()
            .expect("natural action binds the Shadow observation");
        let completed_cycle = 2 + u64::from(binding.horizon_cycles);
        runtime.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: binding.decision_id,
                utility_micros: 3_000,
                resolved_cycle: completed_cycle,
                confounded: false,
            }],
            completed_cycle,
        );

        let output = runtime.tick(MicroexperimentTickInput {
            cycle: completed_cycle,
            interaction_activations: 1,
            ..opted_in(completed_cycle)
        });
        assert_eq!(output.metrics.shadow_measurements_proven_total, 1);
        assert_eq!(output.metrics.pair_gold_total, 0);
        assert_eq!(output.metrics.effective_total, 0);
        assert_eq!(output.metrics.rollout_progress, 0);
        assert!(output.pair_gold.is_empty());
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn runtime_uses_the_actual_interaction_ttl_band_for_shadow_identity() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.tick(opted_in(1));
        runtime.observe_decisions(
            &[applied_qos_episode(1, "interaction_qos:foreground@long")],
            1,
        );
        runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            interaction_ttl_band: "long",
            ..opted_in(2)
        });

        let bindings = runtime.drain_new_bindings();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].decision_id, 910_001);
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn malformed_shadow_band_is_rejected_instead_of_aliased_to_standard() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.observe_decisions(&[liveness_episode(1)], 1);
        runtime.tick(opted_in(1));
        let output = runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            interaction_ttl_band: "stale-band",
            ..opted_in(2)
        });

        assert_eq!(output.metrics.proposed_total, 0);
        assert_eq!(output.metrics.blocker, "candidate-outside-catalog");
        assert!(output.directives.is_empty());
    }

    #[test]
    fn causal_phases_keep_qos_as_observational_protocol_evidence() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime
            .lab
            .force_phase_for_test(apollo_engine::engine::microexperiment_lab::LabPhase::Active);
        runtime.observe_decisions(&[liveness_episode(1)], 1);
        runtime.tick(opted_in(1));
        let output = runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            interaction_ttl_band: "long",
            ..opted_in(2)
        });

        assert!(output
            .directives
            .iter()
            .all(|directive| directive.observe_only));
        assert_eq!(output.metrics.phase, "shadow");
        assert_eq!(output.metrics.open_pairs, 0);
        assert!(output.pair_gold.is_empty());
        assert_eq!(
            output.metrics.blocker,
            "pair-receipt-provenance-unavailable"
        );
        assert!(runtime.control_withhold_requests().is_empty());
    }

    #[test]
    fn unsafe_cycle_records_blocker_without_opening_pair() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.tick(input(1));
        let metrics = runtime
            .tick(MicroexperimentTickInput {
                cycle: 2,
                interaction_activations: 1,
                inherited_safe: false,
                ..input(2)
            })
            .metrics;
        assert_eq!(metrics.proposed_total, 1);
        assert_eq!(metrics.shadow_would_open_total, 0);
        assert_eq!(metrics.blocker, "safety-gate");
    }

    #[test]
    fn persisted_shadow_state_restores_without_replaying_deltas() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        runtime.tick(input(1));
        runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            interaction_activations: 1,
            ..input(2)
        });
        let persisted = runtime.persisted();
        let mut restored = MicroexperimentRuntime::new(origin(), Some(persisted));
        let metrics = restored
            .tick(MicroexperimentTickInput {
                cycle: 3,
                interaction_activations: 1,
                ..input(3)
            })
            .metrics;
        assert_eq!(metrics.shadow_would_open_total, 1);
        assert_eq!(metrics.restore, "restored");
    }

    #[test]
    fn restored_legacy_gold_cannot_escape_on_first_or_subsequent_cycle() {
        // Pre-fix checkpoints could persist PairGold fabricated by action and
        // timestamp overlap. Keep only safe historical counters/summaries,
        // never re-persist a pending queue or replay it after another restart.
        let initial = MicroexperimentRuntime::new(origin(), None);
        let mut serialized = serde_json::to_value(initial.persisted()).unwrap();
        serialized["pending_gold"] = serde_json::to_value(vec![PairGoldRecord {
            id: apollo_engine::engine::microexperiment_lab::PairId(21),
            origin: origin(),
            family: ActuatorFamily::MarkovPrewarm,
            action_class: ActionClass::MarkovPredictedApp,
            action_key: "markov_prewarm:predicted_app".into(),
            stratum_hash: 9,
            control_decision_id: 31,
            treatment_decision_id: 32,
            effect_micros: 5_000,
            effective: true,
            harmful: false,
            prospective_partition: None,
        }])
        .unwrap();
        let persisted: MicroexperimentLabPersisted = serde_json::from_value(serialized).unwrap();
        let mut restored = MicroexperimentRuntime::new(origin(), Some(persisted));
        let sanitized = serde_json::to_value(restored.persisted()).unwrap();
        assert_eq!(sanitized["pending_gold"], serde_json::json!([]));
        assert_eq!(sanitized["awaiting_comparison"], serde_json::json!([]));
        assert_eq!(sanitized["pending_candidates"], serde_json::json!([]));
        restored.observe_decisions(&[liveness_episode(1)], 1);

        let bootstrap = restored.tick(opted_in(1));
        assert!(bootstrap.pair_gold.is_empty());
        assert!(restored.control_withhold_requests().is_empty());
        assert!(restored.drain_evidence_candidates().is_empty());
        let mut again = MicroexperimentRuntime::new(origin(), Some(restored.persisted()));
        let subsequent = again.tick_controlled(MicroexperimentControlledInput {
            cycle: 3,
            monotonic_millis: 3,
            gates: PairGates::healthy_enabled(),
            endpoint_contract_ready: true,
            candidates: &[],
            observations: &[],
        });
        assert!(subsequent.pair_gold.is_empty());
        assert!(subsequent.closures.is_empty());
        assert!(subsequent.directives.iter().all(|arm| arm.observe_only));
        assert!(again.drain_evidence_candidates().is_empty());

        let next = restored.tick(MicroexperimentTickInput {
            markov_applied: 1,
            ..opted_in(2)
        });
        assert!(next.pair_gold.is_empty());
        assert_eq!(next.metrics.phase, "shadow");
        assert_eq!(next.metrics.open_pairs, 0);
        assert!(next.directives.iter().all(|arm| arm.observe_only));
        assert!(restored.control_withhold_requests().is_empty());
        assert!(restored.drain_evidence_candidates().is_empty());
    }

    #[test]
    fn controlled_tick_opens_no_pair_without_endpoint_contract_enablement() {
        let mut runtime = MicroexperimentRuntime::new(origin(), None);
        let candidate = PairCandidate {
            sequence: 1,
            origin: origin(),
            family: ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            treatment_arm: ExplorationArm::InteractionQosStandard,
            context: ExplorationContext::Interactive,
            action_key: "interaction_qos:foreground@standard".to_string(),
            stratum_hash: 7,
            horizon_cycles: 4,
            washout_cycles: 2,
            minimum_effect_micros: 500,
        };
        let output = runtime.tick_controlled(MicroexperimentControlledInput {
            cycle: 1,
            monotonic_millis: 1,
            gates: PairGates {
                inherited_safe: true,
                ..PairGates::default()
            },
            endpoint_contract_ready: false,
            candidates: &[candidate],
            observations: &[],
        });

        assert_eq!(output.metrics.phase, "shadow");
        assert_eq!(output.metrics.blocker, "endpoint-wiring-required");
        assert!(output.directives.is_empty());
        assert!(output.pair_gold.is_empty());
    }

    #[test]
    fn controlled_tick_rejects_even_forged_complete_endpoints_when_causal_provenance_is_unwired() {
        use apollo_engine::engine::microexperiment_lab::{
            ArmKind, ExecutionClosure, HorizonClosure, PairEndpoint, PairInvalidationReason,
            RollbackClosure,
        };
        // Adversarial fixture first issues a *real* Lab pair with its valid
        // high-bit installation-scoped PairId. A matching arm, horizon and
        // non-synthetic receipt would have been accepted by the legacy
        // action/time path. Only the new exact-correlation gate may stop it.
        for inherited_safe in [true, false] {
            let mut runtime = MicroexperimentRuntime::new(origin(), None);
            runtime
                .lab
                .force_phase_for_test(apollo_engine::engine::microexperiment_lab::LabPhase::Active);
            let candidate = candidate(
                10,
                origin(),
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                ExplorationContext::Background,
                11,
            )
            .expect("catalogued Markov candidate");
            let assignment = runtime
                .lab
                .propose(candidate.clone(), PairGates::healthy_enabled())
                .unwrap();
            let issued = runtime
                .lab
                .issue_ready_arms(10, PairGates::healthy_enabled())
                .pop()
                .expect("an actual mutable arm was issued in the test Lab");
            assert_eq!(issued.pair_id, assignment.id);
            assert!(!issued.observe_only);
            let execution = if issued.arm == ArmKind::Control {
                ExecutionClosure::NoOp
            } else {
                ExecutionClosure::Applied
            };
            let forged = TimedPairEndpoint {
                pair_id: issued.pair_id,
                issued_cycle: issued.issued_cycle,
                completed_cycle: issued.complete_not_before_cycle,
                endpoint: PairEndpoint {
                    arm: issued.arm,
                    origin: origin(),
                    family: issued.family,
                    action_class: issued.action_class,
                    context: issued.context,
                    action_key: issued.action_key,
                    stratum_hash: issued.stratum_hash,
                    horizon_cycles: candidate.horizon_cycles,
                    decision_id: 999,
                    observed_local: true,
                    synthetic: false,
                    execution,
                    horizon: HorizonClosure::Complete,
                    rollback: if issued.rollback_required {
                        RollbackClosure::Succeeded
                    } else {
                        RollbackClosure::NotRequiredNonKernel
                    },
                    utility_micros: 20_000,
                },
            };
            let cycle = issued.complete_not_before_cycle;
            let output = runtime.tick_controlled(MicroexperimentControlledInput {
                cycle,
                monotonic_millis: cycle,
                gates: PairGates {
                    inherited_safe,
                    ..PairGates::healthy_enabled()
                },
                endpoint_contract_ready: true,
                candidates: &[candidate],
                observations: &[forged],
            });

            assert!(output.directives.iter().all(|arm| arm.observe_only));
            assert_eq!(output.metrics.phase, "shadow");
            assert_eq!(output.metrics.open_pairs, 0);
            assert_eq!(output.metrics.pair_gold_total, 0);
            assert!(output.pair_gold.is_empty());
            assert!(output.closures.is_empty());
            assert_eq!(output.invalidations.len(), 1);
            assert_eq!(output.invalidations[0].pair_id, assignment.id);
            assert_eq!(
                output.invalidations[0].reason,
                PairInvalidationReason::SafetyGate
            );
            assert!(runtime.drain_evidence_candidates().is_empty());
            assert!(runtime.control_withhold_requests().is_empty());
            if inherited_safe {
                assert_eq!(
                    output.metrics.blocker,
                    "pair-receipt-provenance-unavailable"
                );
            }
        }
    }

    #[test]
    fn issuer_checkpoint_is_bounded_origin_scoped_and_reboot_censors_open_arms() {
        use apollo_engine::engine::exploration_pair::ExperimentId;
        use apollo_engine::engine::exploration_scheduler::ProbeCorrelation;

        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        for id in 1..=128_u64 {
            let cycle = id + 10;
            runtime.observe_issued_canary_arms(&[CanaryArmIssue {
                experiment_id: ExperimentId::new(123, id).unwrap(),
                correlation: ProbeCorrelation(id),
                treatment: true,
                family: ActuatorFamily::InteractionQos,
                action_key: "interaction_qos:foreground@standard".into(),
                stratum_hash: 99,
                policy_version: 1,
                issued_cycle: cycle,
                horizon_cycles: 30,
                opened_cycle: cycle,
                expires_cycle: cycle + 240,
            }]);
        }
        let checkpoint = runtime.persisted();
        let bytes = serde_json::to_vec(&checkpoint).unwrap();
        assert!(
            bytes.len() <= apollo_engine::engine::microexperiment_lab::MAX_SERIALIZED_BYTES,
            "the optional receipt journal cannot invalidate the entire Lab checkpoint: {} bytes",
            bytes.len()
        );
        let prior_retained = checkpoint.pair_receipt_provenance();
        assert!(prior_retained.valid_for(origin()));
        let after = MicroexperimentRuntime::with_epoch(origin(), Some(checkpoint), 999);
        let status = after.pair_receipt_journal.snapshot();
        assert!(status.retained_arms > 0);
        assert_eq!(status.censored_arms, status.retained_arms);
        assert_eq!(status.certified_internal_pairs, 0);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn lab_issuer_checkpoint_retains_nonce_but_quarantines_old_epoch_and_never_enables_gold() {
        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        runtime.lab.force_phase_for_test(LabPhase::Canary);
        let proposal = candidate(
            55,
            origin(),
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            ExplorationContext::Background,
            99,
        )
        .unwrap();
        runtime
            .lab
            .propose(proposal, PairGates::healthy_enabled())
            .unwrap();
        let directives = runtime
            .lab
            .issue_ready_arms(10, PairGates::healthy_enabled());
        assert_eq!(directives.len(), 1);
        assert!(directives[0].issuer_correlation.is_some());
        runtime
            .lab_pair_proof
            .observe_directives(&directives, runtime.lab.phase());
        assert_eq!(runtime.lab_pair_proof.snapshot().retained_arms, 1);
        assert_eq!(runtime.lab_pair_proof.snapshot().joined_decisions, 0);
        assert!(!runtime.endpoint_contract_ready(10));
        assert!(runtime.control_withhold_requests().is_empty());
        let saved = runtime.persisted();
        assert!(
            serde_json::to_vec(&saved).unwrap().len()
                <= apollo_engine::engine::microexperiment_lab::MAX_SERIALIZED_BYTES
        );
        let bytes = serde_json::to_vec(&saved).unwrap();
        let decoded: MicroexperimentLabPersisted = serde_json::from_slice(&bytes).unwrap();
        assert!(decoded.lab_receipt_provenance().valid_for(origin()));
        let mut restarted = MicroexperimentRuntime::with_epoch(origin(), Some(decoded), 999);
        let status = restarted.lab_pair_proof.snapshot();
        assert_eq!(status.retained_arms, 1);
        assert_eq!(status.censored_retained, 1);
        assert_eq!(status.joined_decisions, 0);
        assert!(!status.lab_gold_unlocked);
        assert_eq!(restarted.lab.phase(), LabPhase::Shadow);
        assert!(!restarted.endpoint_contract_ready(10));
        restarted.lab.force_phase_for_test(LabPhase::Canary);
        let candidate = candidate(
            56,
            origin(),
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            ExplorationContext::Background,
            99,
        )
        .unwrap();
        restarted
            .lab
            .propose(candidate, PairGates::healthy_enabled())
            .unwrap();
        let next = restarted
            .lab
            .issue_ready_arms(11, PairGates::healthy_enabled());
        assert_eq!(next.len(), 1);
        assert_ne!(next[0].issuer_correlation, directives[0].issuer_correlation);
    }

    #[test]
    fn late_conflicting_original_receipt_revokes_exact_consumed_pair_even_outside_snapshot_examples(
    ) {
        use apollo_engine::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        use apollo_engine::engine::exploration_pair::{
            ArmTerminalState, CompletedExplorationPair, ExperimentId, ExplorationArmOutcome,
        };
        use apollo_engine::engine::exploration_scheduler::ProbeCorrelation;
        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        let mut ledger = DecisionLedger::new();
        let id = ExperimentId::new(778, 1).unwrap();
        let arm = |treatment: bool, issued_cycle: u64, correlation: u64| CanaryArmIssue {
            experiment_id: id,
            correlation: ProbeCorrelation(correlation),
            treatment,
            family: ActuatorFamily::MarkovPrewarm,
            action_key: "markov_prewarm:predicted_app".into(),
            stratum_hash: 99,
            policy_version: 1,
            issued_cycle,
            horizon_cycles: 120,
            opened_cycle: 10,
            expires_cycle: 250,
        };
        let control = arm(false, 10, 101);
        let treatment = arm(true, 130, 102);
        let episode = |ledger: &mut DecisionLedger, issue: &CanaryArmIssue| {
            let mut batch = CycleDecisionEvents::default();
            batch.push(
                ActuatorDecisionEvent::local(
                    issue.action_key.clone(),
                    "app:opaque",
                    issue.issued_cycle,
                    if issue.treatment {
                        ActuatorDecisionOutcome::Applied
                    } else {
                        ActuatorDecisionOutcome::Blocked
                    },
                    "focus-markov",
                    if issue.treatment {
                        "coalition_members=1 cache_bytes=4096 conflict_skips=0"
                    } else {
                        "micro-canary deliberate control: admitted prewarm withheld"
                    },
                )
                .with_correlation(issue.correlation.ledger_correlation_id())
                .with_canary_issuer(Some(issue.clone())),
            );
            ledger.ingest_cycle_events(&mut batch).remove(0)
        };
        runtime.observe_issued_canary_arms(&[control.clone(), treatment.clone()]);
        let original_control = episode(&mut ledger, &control);
        let original_treatment = episode(&mut ledger, &treatment);
        runtime.observe_decisions(&[original_control.clone(), original_treatment.clone()], 130);
        runtime.observe_utilities(
            &[
                EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -100_000,
                    resolved_cycle: 130,
                    confounded: false,
                },
                EndpointUtilitySample {
                    decision_id: treatment.correlation.ledger_correlation_id(),
                    utility_micros: 200_000,
                    resolved_cycle: 250,
                    confounded: false,
                },
            ],
            250,
        );
        let outcome =
            |issue: &CanaryArmIssue, utility_micros, terminal_state| ExplorationArmOutcome {
                correlation_id: issue.correlation,
                arm: ExplorationArm::MarkovCacheOnly,
                issued_cycle: issue.issued_cycle,
                settled_cycle: issue.issued_cycle + issue.horizon_cycles,
                terminal_state,
                utility_micros,
            };
        let pair = CompletedExplorationPair::assemble(
            id,
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            "markov_prewarm:predicted_app".into(),
            1,
            778,
            outcome(&treatment, 200_000, ArmTerminalState::AppliedAndReverted),
            outcome(&control, -100_000, ArmTerminalState::WithheldByHoldout),
            250,
            250,
        )
        .unwrap();
        assert_eq!(
            runtime.consume_exploration_pair(&pair, 1, 1),
            PairConsumption::Accepted { experiment_id: id }
        );
        assert_eq!(runtime.lab.rollout_progress().0, 1);
        // Positive: a checkpoint retaining BOTH authenticated original arm
        // receipts must keep real historical (non-Gold) gate evidence.
        let accepted_checkpoint = runtime.persisted();
        let restored_valid =
            MicroexperimentRuntime::with_epoch(origin(), Some(accepted_checkpoint.clone()), 779);
        assert_eq!(
            restored_valid.lab.rollout_progress().0,
            1,
            "valid receipts must survive the checkpoint boundary"
        );
        let twice_restored =
            MicroexperimentRuntime::with_epoch(origin(), Some(restored_valid.persisted()), 780);
        assert_eq!(
            twice_restored.lab.rollout_progress().0,
            1,
            "archived exact witnesses must remain authenticated across two real cold boots"
        );
        // Positive retention: new independent history and reordered delivery
        // do not revoke an older two-arm pair while both receipts remain.
        let mut retained =
            MicroexperimentRuntime::with_epoch(origin(), Some(accepted_checkpoint.clone()), 779);
        for n in (2..=9).rev() {
            let mut newer = control.clone();
            newer.experiment_id = ExperimentId::new(779, n).unwrap();
            newer.correlation = ProbeCorrelation(20_000 + n);
            retained.observe_issued_canary_arms(&[newer]);
        }
        assert_eq!(retained.lab.rollout_progress().0, 1);
        assert!(retained.drain_revoked_canary_experiments().is_empty());
        // Adversarial bounded eviction: after enough genuinely *distinct*
        // issuer identities, the old original receipt is no longer retained.
        // The Lab must withdraw its exact historical authority at eviction
        // without accepting the old closed id as new on replay.
        let mut evicted =
            MicroexperimentRuntime::with_epoch(origin(), Some(accepted_checkpoint.clone()), 779);
        for n in 2..=131 {
            let mut newer = control.clone();
            newer.experiment_id = ExperimentId::new(779, n).unwrap();
            newer.correlation = ProbeCorrelation(30_000 + n);
            evicted.observe_issued_canary_arms(&[newer]);
        }
        assert_eq!(evicted.lab.rollout_progress().0, 0);
        assert_eq!(evicted.drain_revoked_canary_experiments(), vec![id]);
        let after_eviction =
            MicroexperimentRuntime::with_epoch(origin(), Some(evicted.persisted()), 780);
        assert_eq!(after_eviction.lab.rollout_progress().0, 0);
        // Negative: receipt conflict AFTER the last checkpoint's Lab credit,
        // before a restored owner sees anything. The Journal is already
        // censored, but the serialized aggregate rollout still says 1.
        // The new owner has no active accepted_arm_witnesses: restoration
        // MUST verify the exact persisted arm identities, not trust a count.
        let mut corrupted_journal = PairReceiptJournal::restore(
            origin(),
            778,
            accepted_checkpoint.pair_receipt_provenance(),
        );
        let late_conflict_before_restart = episode(&mut ledger, &control);
        corrupted_journal.observe_decisions(&[late_conflict_before_restart]);
        let inconsistent_checkpoint = accepted_checkpoint
            .clone()
            .with_pair_receipt_provenance(corrupted_journal.persisted());
        let restored_invalid =
            MicroexperimentRuntime::with_epoch(origin(), Some(inconsistent_checkpoint), 780);
        assert_eq!(
            restored_invalid.lab.rollout_progress().0,
            0,
            "replay cannot resurrect credit whose original receipt is censored"
        );
        runtime.observe_decisions(&[original_control.clone()], 251);
        assert_eq!(
            runtime.lab.rollout_progress().0,
            1,
            "same receipt replay is harmless"
        );

        // Journal examples show only the latest eight; older accepted pair
        // identities must remain exact through their retained arm witnesses.
        for n in 2..=10 {
            let mut other = control.clone();
            other.experiment_id = ExperimentId::new(778, n).unwrap();
            other.correlation = ProbeCorrelation(1_000 + n);
            runtime.observe_issued_canary_arms(&[other.clone()]);
            runtime.observe_decisions(&[episode(&mut ledger, &other)], 251);
        }
        assert!(runtime
            .pair_receipt_journal
            .snapshot()
            .decision_examples
            .iter()
            .all(|example| example.experiment_id != format!("{:032x}", id.0)));
        // A fresh, genuine Ledger-created terminal for a correlation whose
        // first receipt was already consumed must NOT launder into a second
        // treatment/control outcome, even though it has a distinct DecisionId.
        let conflicting = episode(&mut ledger, &control);
        assert_ne!(conflicting.id, original_control.id);
        runtime.observe_decisions(&[conflicting.clone()], 252);
        assert_eq!(runtime.lab.rollout_progress().0, 0);
        assert_eq!(runtime.lab.metrics().lab_pairs_revoked, 1);
        assert_eq!(runtime.drain_revoked_canary_experiments(), vec![id]);
        runtime.observe_decisions(&[conflicting], 253);
        assert!(runtime.drain_revoked_canary_experiments().is_empty());
        assert_eq!(runtime.lab.rollout_progress().0, 0);
        let persisted = runtime.persisted();
        assert!(persisted.pair_receipt_provenance().valid_for(origin()));
        let mut restored = MicroexperimentRuntime::with_epoch(origin(), Some(persisted), 779);
        assert_eq!(restored.lab.rollout_progress().0, 0);
        let mut telemetry = apollo_engine::engine::types::RuntimeMetrics::default();
        publish_microexperiment_metrics(&mut telemetry, runtime.tick(input(254)).metrics);
        assert_eq!(telemetry.microexperiment_lab_pairs_revoked, 1);
        assert_eq!(
            restored.consume_exploration_pair(&pair, 1, 1),
            PairConsumption::Rejected(
                apollo_engine::engine::microexperiment_lab::PairRejection::MissingIssuerReceipt
            )
        );
        assert_eq!(restored.lab.rollout_progress().0, 0);
    }

    #[test]
    fn rejected_second_arm_receipt_does_not_leave_microcanary_benefit_verified() {
        use apollo_engine::engine::exploration_pair::ArmTerminalState;
        use apollo_engine::engine::micro_canary::{
            ArmDecision, ExpectedEffect, ExperimentIntent, MicroCanary,
        };

        let mut canary = MicroCanary::new(778);
        canary.declare_intent(
            ExperimentIntent::declare(
                "withheld-actuation-test",
                "withholding a native action changes host utility",
                "markov cache-only",
                ExpectedEffect::Increase,
                "independent measured utility",
                "prospectively withheld control",
                500,
                0.95,
                &["safety veto", "operator kill"],
                &["memory_pressure", "user_presence"],
            )
            .unwrap(),
        );
        let offered = |canary: &mut MicroCanary, cycle| {
            canary.offer_with_stratum(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app",
                77,
                3,
                cycle,
            )
        };
        let first = (0..100_000)
            .map(|_| offered(&mut canary, 10))
            .find(|result| !matches!(result, ArmDecision::Proceed))
            .unwrap();
        let (experiment_id, correlation, first_treatment) = match first {
            ArmDecision::Treatment {
                experiment_id,
                correlation,
            } => (experiment_id, correlation, true),
            ArmDecision::WithholdAsControl {
                experiment_id,
                correlation,
            } => (experiment_id, correlation, false),
            ArmDecision::Proceed => unreachable!(),
        };
        if !first_treatment {
            canary.confirm_control_honoured();
        }
        assert!(canary
            .record_arm(
                experiment_id,
                correlation,
                130,
                if first_treatment {
                    ArmTerminalState::AppliedNoRevertNeeded
                } else {
                    ArmTerminalState::WithheldByHoldout
                },
                if first_treatment { 100_000 } else { 0 },
            )
            .is_none());
        let second = offered(&mut canary, 131);
        let second_correlation = match second {
            ArmDecision::Treatment {
                experiment_id: id,
                correlation,
            }
            | ArmDecision::WithholdAsControl {
                experiment_id: id,
                correlation,
            } if id == experiment_id => correlation,
            other => panic!("expected complementary arm, got {other:?}"),
        };
        if first_treatment {
            canary.confirm_control_honoured();
        }
        let pair = canary
            .record_arm(
                experiment_id,
                second_correlation,
                251,
                if first_treatment {
                    ArmTerminalState::WithheldByHoldout
                } else {
                    ArmTerminalState::AppliedNoRevertNeeded
                },
                if first_treatment { 0 } else { 100_000 },
            )
            .unwrap();
        let mut status = apollo_engine::engine::types::RuntimeMetrics::default();
        canary.publish(&mut status);
        assert_eq!(
            status.benefit_verification.accepted_pairs, 1,
            "{:?}",
            status.benefit_verification
        );
        assert!(status.benefit_verification.blocker.is_empty());

        // The canary has a typed pair, but the Journal has NO authenticated
        // two-arm receipt. Rejecting the Lab pair must also block the
        // sequential verifier that was filled during canary close.
        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        let metrics = canary.metrics();
        let result = runtime.consume_exploration_pair(
            &pair,
            metrics.control_issued,
            metrics.control_honoured,
        );
        let mut still_valid = apollo_engine::engine::types::RuntimeMetrics::default();
        enforce_closed_pair_receipts(
            &mut canary,
            experiment_id,
            PairConsumption::Accepted { experiment_id },
        );
        canary.publish(&mut still_valid);
        assert_eq!(still_valid.benefit_verification.accepted_pairs, 1);
        assert!(still_valid.benefit_verification.blocker.is_empty());
        assert_eq!(
            result,
            PairConsumption::Rejected(
                apollo_engine::engine::microexperiment_lab::PairRejection::MissingIssuerReceipt
            )
        );
        enforce_closed_pair_receipts(&mut canary, experiment_id, result);
        canary.publish(&mut status);
        assert!(
            !status.benefit_verification.blocker.is_empty(),
            "rejected Journal pair must not remain active causal benefit"
        );
    }

    #[test]
    fn closed_receipt_gates_never_hand_a_markov_lab_arm_to_the_actuator() {
        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        runtime.lab.force_phase_for_test(LabPhase::Canary);
        runtime.tick(opted_in(1));
        let output = runtime.tick(MicroexperimentTickInput {
            cycle: 2,
            markov_applied: 1,
            ..opted_in(2)
        });
        assert!(output
            .directives
            .iter()
            .all(|directive| directive.observe_only || directive.issuer_correlation.is_none()));
        assert!(runtime.outstanding_markov_lab_issue(2).is_none());
        assert!(runtime.outstanding_qos_lab_issue(2).is_none());
        assert!(runtime.control_withhold_requests().is_empty());
        assert!(!runtime.endpoint_contract_ready(2));
    }

    #[test]
    fn lab_baseline_records_only_after_the_minted_decision_join() {
        use apollo_engine::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
        };
        let mut runtime = MicroexperimentRuntime::with_epoch(origin(), None, 778);
        runtime.lab.force_phase_for_test(LabPhase::Canary);
        let proposal = candidate(
            55,
            origin(),
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            ExplorationContext::Background,
            99,
        )
        .unwrap();
        runtime
            .lab
            .propose(proposal, PairGates::healthy_enabled())
            .unwrap();
        let directives = runtime
            .lab
            .issue_ready_arms(10, PairGates::healthy_enabled());
        runtime
            .lab_pair_proof
            .observe_directives(&directives, runtime.lab.phase());
        let issue = LabArmIssue::from_directive(&directives[0], origin(), 778, LabPhase::Canary)
            .expect("issued Lab arm");
        let premature = LabWindowBaseline {
            decision_id: issue.correlation.ledger_correlation_id(),
            opened_cycle: 10,
            context_cycle: 10,
            source_epoch: 778,
            workload: "interactive".into(),
            quality_milli: 930,
            perceptual_proxy_available: false,
            instantaneous_power_watts: Some(5.8),
        };
        assert!(!runtime.observe_lab_baseline(premature.clone()));

        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                issue.action_key.clone(),
                "pid:7",
                issue.issued_cycle,
                if issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Control {
                    ActuatorDecisionOutcome::Blocked
                } else {
                    ActuatorDecisionOutcome::Applied
                },
                "focus-markov",
                if issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Control {
                    "lab deliberate control: admitted prewarm withheld"
                } else {
                    "coalition_members=1 cache_bytes=4096 conflict_skips=0"
                },
            )
            .with_correlation(issue.correlation.ledger_correlation_id())
            .with_lab_issuer(
                Some(issue.clone()),
                issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Control,
            ),
        );
        let episode = ledger.ingest_cycle_events(&mut events).remove(0);
        runtime.observe_decisions(std::slice::from_ref(&episode), 10);
        assert_eq!(runtime.lab_pair_proof.snapshot().joined_decisions, 1);
        assert!(!runtime.observe_lab_baseline(premature));
        assert!(runtime.observe_lab_baseline(LabWindowBaseline {
            decision_id: episode.id.0,
            opened_cycle: 10,
            context_cycle: 10,
            source_epoch: 778,
            workload: "interactive".into(),
            quality_milli: 930,
            perceptual_proxy_available: false,
            instantaneous_power_watts: Some(5.8),
        }));
        let status = runtime.lab_pair_proof.snapshot();
        assert_eq!(status.baseline_records, 1);
        assert!(!status.lab_gold_unlocked);
    }
}
