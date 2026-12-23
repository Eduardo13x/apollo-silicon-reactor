//! Micro-canary: the smallest thing that can produce a causal pair.
//!
//! Shadow cannot produce causal evidence and never will: a control endpoint
//! requires an action to have been *deliberately withheld*, and a phase whose
//! contract is "change nothing" cannot withhold. That is not a defect in
//! Shadow — it is what Shadow means. So the withholding lives here, in a phase
//! named for the fact that it intervenes.
//!
//! What it does, and nothing more:
//!
//! ```text
//! eligible opportunity (already past every normal gate)
//!        ↓  sampled at most 1 in 100
//! experiment_id minted BEFORE randomisation
//!        ↓
//! random assignment ─┬─ treatment: the action runs
//!                    └─ control:   the action is withheld
//!        ↓
//! both arms settle → CompletedExplorationPair
//! ```
//!
//! # What it may never do
//!
//! - Create eligibility. A candidate that failed a normal gate is not offered
//!   here; the sample is drawn from opportunities Apollo was already going to
//!   act on.
//! - Exceed its budget. One open experiment per family, two globally, and at
//!   most one sampled opportunity in a hundred.
//! - Touch a family it was not enabled for. MarkovPrewarm is the only one
//!   enabled, on purpose: the first goal is to prove a lifecycle end to end,
//!   not to make Apollo learn faster.
//! - Survive a kill switch. `disable` stops sampling immediately and lets the
//!   open experiments drain.

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{ExecutionDisposition, ResolvedDecisionEpisode};
use crate::engine::exploration_pair::{
    close_from_observed_dispositions, ArmTerminalState, CompletedExplorationPair, ExperimentId,
    ExplorationArmOutcome, ObservedArmClose, PairAssemblyError, ReceiptCensorCause,
};
use crate::engine::exploration_scheduler::{ActionClass, ExplorationArm, ProbeCorrelation};
use crate::engine::microexperiment_actions::catalogued_effect_needs_revert;
use crate::engine::pair_receipt_journal::{
    witnessed_canary_arm_execution, witnessed_qos_arm_restoration, CanaryArmIssue,
};
use crate::engine::telemetry_medallion::ActuatorFamily;

/// Sampled opportunities per thousand eligible. 10 ‰ = 1.0 %, the ceiling for
/// MarkovPrewarm. Deliberately not a knob: raising it to "learn faster" before
/// one pair has ever completed would be optimising a rate that has never once
/// produced a result.
pub const MARKOV_SAMPLE_PER_MILLE: u64 = 10;
/// InteractionQos, at half the Markov rate. Enabled as a **bootstrap**: Markov
/// pre-warms never fire on this host, so the causal chain has never once run
/// end to end. QoS actuates for real, so it can prove the machinery works.
///
/// Its evidence proves the protocol and nothing else — `consume_exploration_pair`
/// keeps `causal_pairs_consumed` to MarkovPrewarm, so no number of QoS pairs
/// can move `LabPhase` or hand any family authority it did not earn.
pub const INTERACTION_QOS_SAMPLE_PER_MILLE: u64 = 5;

/// Open experiments per family, and in total. One and two: enough to prove the
/// cycle, small enough that a mistake costs a single withheld prewarm.
/// Hard ceiling on one burst. A burst is a one-shot to make a rare protocol
/// observable, not a second sampling rate hiding behind a command.
pub const MAX_BURST_DRAWS: u32 = 24;
/// An armed burst lapses on its own, so it cannot sit for days and then fire
/// against a machine whose state no longer resembles the one it was armed for.
pub const BURST_TTL_CYCLES: u64 = 5_000;
pub const MAX_OPEN_PER_FAMILY: usize = 1;
pub const MAX_OPEN_GLOBAL: usize = 2;

/// A canary may sample only when the shared Microexperiment pair authority is
/// fully open. Empty/legacy status fails closed; enabling the canary is not a
/// substitute for Continuity, privacy, budget or operator consent.
pub fn pair_gate_allows_offer(endpoint_contract_ready: bool, blocker: &str) -> bool {
    endpoint_contract_ready && blocker == "ready"
}

/// Stable, privacy-safe context identity for canary strata. Callers pass only
/// local class labels; the raw labels never enter persisted canary state.
pub fn opaque_stratum_hash(parts: &[&str]) -> u64 {
    parts
        .iter()
        .flat_map(|part| part.as_bytes().iter().chain(std::iter::once(&0xff)))
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x1000_0000_01b3)
        })
        .max(1)
}

/// A control window is comparable once the holdout is honoured. A treatment
/// window exists only after the intended mutation actually landed.
pub fn arm_has_comparable_window(decision: &ArmDecision, treatment_mutated: bool) -> bool {
    match decision {
        ArmDecision::Proceed => false,
        ArmDecision::WithholdAsControl { .. } => true,
        ArmDecision::Treatment { .. } => treatment_mutated,
    }
}

/// Cycles an experiment may stay open before both arms are abandoned.
pub const EXPERIMENT_HORIZON_CYCLES: u64 = 240;

/// With the daemon's ordering an arm issued in cycle N resolves at its
/// horizon *after* the next action admission in that cycle. A second
/// disjoint arm can start no earlier than N+horizon+1, and must still finish
/// before the original experiment expiry. Neither a shorter synthetic
/// measurement nor a silently extended TTL is an admissible workaround.
pub fn serial_arms_fit_declared_window(family: ActuatorFamily, declared_cycles: u64) -> bool {
    crate::engine::microexperiment_actions::family_horizon_cycles(family)
        .and_then(|horizon| u64::from(horizon).checked_mul(2)?.checked_add(1))
        .is_some_and(|minimum| declared_cycles >= minimum)
}

/// What an experiment is for, said out loud before it may withhold anything.
///
/// The producer below could already take a real action away from the machine,
/// and nothing recorded what that withholding was meant to find out. A pair
/// produced that way is a number with no question attached: any sign reads as
/// confirming something, because nothing was claimed in advance. So the
/// declaration comes first and `offer_with_stratum` refuses without one.
///
/// It is **not** the operator's switch. `canary_intent::CanaryIntent` records
/// whether the operator permits experimenting here at all; this records what
/// the experiment tests. One string for both is how `intent unset` became
/// unreadable — it could mean "nobody enabled it" or "it never said what it
/// was for", and those want different fixes.
///
/// The fields are private and the only public constructor validates, so an
/// incomplete declaration cannot be built. `validate` runs again after
/// deserialisation, because a file on disk did not come through `declare`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ExperimentIntent {
    /// Identity of the *question*, stable across restarts and across pairs.
    /// Distinct from `ExperimentId`, which identifies one sampled pair.
    id: String,
    hypothesis: String,
    /// The action under test, in the words its caller uses for it.
    candidate_action: String,
    expected_effect: ExpectedEffect,
    target_metric: String,
    /// What the treatment is compared against. For this producer that is the
    /// withheld-action control arm and nothing else: a baseline that is not a
    /// control arm is a before/after, which is not what a pair measures.
    baseline: String,
    /// How long an arm may stay open. Load-bearing rather than descriptive —
    /// it is the horizon each experiment expires at, so a shorter declared
    /// window is a shorter real one.
    observation_window_cycles: u64,
    /// The bar evidence has to clear before anything may believe it. Nothing
    /// in this commit tests against it; the Lab and Survival do.
    confidence_required: f64,
    /// Guards that stay in force while the experiment runs. An experiment
    /// naming none is not bounded, so `declare` refuses it.
    safety_bounds: Vec<String>,
    /// What else moves inside the window and could explain the effect.
    causal_variables: Vec<String>,
}

/// Which way the target metric is claimed to move. There is deliberately no
/// `NoChange`: an experiment that predicts nothing cannot be wrong, and one
/// that cannot be wrong is not an experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpectedEffect {
    Increase,
    Decrease,
}

impl ExperimentIntent {
    /// Declare an experiment. Every field has to say something, and the error
    /// names the one that did not.
    ///
    /// ponytail: the error is a `&'static str` naming the field rather than a
    /// typed enum. Upgrade it when a caller needs to branch on *which* field
    /// is missing; today both callers only report it.
    #[allow(clippy::too_many_arguments)]
    pub fn declare(
        id: &str,
        hypothesis: &str,
        candidate_action: &str,
        expected_effect: ExpectedEffect,
        target_metric: &str,
        baseline: &str,
        observation_window_cycles: u64,
        confidence_required: f64,
        safety_bounds: &[&str],
        causal_variables: &[&str],
    ) -> Result<Self, &'static str> {
        let intent = Self {
            id: id.trim().to_string(),
            hypothesis: hypothesis.trim().to_string(),
            candidate_action: candidate_action.trim().to_string(),
            expected_effect,
            target_metric: target_metric.trim().to_string(),
            baseline: baseline.trim().to_string(),
            observation_window_cycles,
            confidence_required,
            safety_bounds: safety_bounds.iter().map(|b| b.trim().to_string()).collect(),
            causal_variables: causal_variables
                .iter()
                .map(|v| v.trim().to_string())
                .collect(),
        };
        intent.validate()?;
        Ok(intent)
    }

    /// The same completeness rule applied to a declaration that arrived from
    /// disk. Deserialisation does not go through `declare`, and a hand-edited
    /// or truncated file is the one place an empty hypothesis could get in.
    pub fn validate(&self) -> Result<(), &'static str> {
        for (value, missing) in [
            (&self.id, "an experiment needs an id"),
            (&self.hypothesis, "an experiment needs a hypothesis"),
            (
                &self.candidate_action,
                "an experiment needs the action it tests",
            ),
            (
                &self.target_metric,
                "an experiment needs the metric it reads",
            ),
            (
                &self.baseline,
                "an experiment needs the baseline it compares against",
            ),
        ] {
            if value.is_empty() {
                return Err(missing);
            }
        }
        if self.observation_window_cycles == 0 {
            return Err("an experiment needs a window to be observed over");
        }
        // NaN fails `contains`, which is the answer wanted: a confidence bar
        // that is not a number is not a bar.
        if !(0.0..=1.0).contains(&self.confidence_required) || self.confidence_required == 0.0 {
            return Err("confidence required must sit in (0, 1]");
        }
        if self.safety_bounds.iter().all(|b| b.is_empty()) {
            return Err("an experiment that names no safety bound is not bounded");
        }
        if self.causal_variables.iter().all(|v| v.is_empty()) {
            return Err("an experiment needs the variables that could explain its effect");
        }
        Ok(())
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The horizon this experiment expires at, in cycles.
    pub fn observation_window_cycles(&self) -> u64 {
        self.observation_window_cycles
    }

    /// The experiment this producer runs today: withholding an actuation that
    /// was already going to happen, to see what its absence costs.
    ///
    /// Declared in code rather than by an operator command because the two
    /// enabled families are fixed here too; when a family becomes selectable
    /// this grows a parameter. Restored from disk rather than re-declared at
    /// each boot, so evidence gathered either side of a deploy belongs to one
    /// experiment and not to two with the same name.
    pub fn standing() -> Result<Self, &'static str> {
        Self::declare(
            "withheld-actuation-v1",
            "An already-eligible actuation changes system utility over the \
             observation window, and withholding it on an equivalent \
             opportunity is the only way to see by how much.",
            "the eligible actuation the caller was about to perform \
             (MarkovPrewarm or InteractionQos)",
            ExpectedEffect::Increase,
            "medallion system utility over the arm window, in micros",
            "the paired control arm: an equivalent opportunity with the action \
             withheld",
            EXPERIMENT_HORIZON_CYCLES,
            0.95,
            &[
                "safety.rs veto",
                "Continuity gate",
                "pre-exec filters",
                "one open experiment per family, two globally",
                "the operator kill switch",
            ],
            &[
                "memory_pressure",
                "user_presence",
                "actuator_family",
                "policy_version",
            ],
        )
    }
}

/// Why an experiment left the estimator without contributing an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CensorCause {
    /// The measurement window was confounded.
    Confounded,
    /// An arm never produced a terminal observation.
    Incomplete,
    /// The two arms could not be measured on equal terms at all.
    NotComparable,
    MissingReceipt,
    Blocked,
    Failed,
    NoOp,
    ControlApplied,
    RevertUnobserved,
}

/// What the caller should do with an opportunity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArmDecision {
    /// Not sampled. Behave exactly as if the micro-canary did not exist — this
    /// is the answer for at least 99 opportunities in every 100.
    Proceed,
    /// Sampled into the treatment arm: perform the action, and report its
    /// endpoint under this correlation.
    Treatment {
        experiment_id: ExperimentId,
        correlation: ProbeCorrelation,
    },
    /// Sampled into the control arm: **withhold** the action. This is the only
    /// place in the system that asks for something not to happen, and it is
    /// why this phase is not called Shadow.
    WithholdAsControl {
        experiment_id: ExperimentId,
        correlation: ProbeCorrelation,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroCanaryMetrics {
    /// Opportunities offered, all of them already eligible.
    pub eligible_seen: u64,
    /// Opportunities drawn into an experiment.
    pub sampled: u64,
    /// Draws refused because a budget was full.
    pub refused_budget: u64,
    /// Draws refused because the family is not enabled.
    pub refused_family: u64,
    /// Draws refused because the kill switch is off.
    pub refused_disabled: u64,
    /// Offers without a stable context identity. They cannot be paired safely.
    #[serde(default)]
    pub refused_context: u64,
    /// Offers refused because no experiment had been declared. An enabled
    /// canary sitting at zero draws with this climbing is the readable
    /// version of what `intent unset` used to hide.
    #[serde(default)]
    pub refused_no_intent: u64,
    /// Experiments where both arms settled and the pair assembled.
    pub pairs_completed: u64,
    /// Experiments abandoned at their horizon with an arm missing.
    pub pairs_expired: u64,
    /// Endpoints for an experiment that is no longer open.
    pub endpoints_late: u64,
    /// Endpoints for an arm that already reported.
    pub endpoints_duplicate: u64,
    /// Pairs that failed assembly. Non-zero means the producer emitted
    /// something the contract refuses, which is a bug here and not there.
    pub assembly_refused: u64,
    /// Experiments opened because a burst forced the draw rather than the
    /// lottery granting it. Reported separately because evidence gathered
    /// under a forced draw was not sampled at the declared rate, and saying
    /// otherwise would misdescribe how it was obtained.
    pub forced_draws: u64,
    /// Treatment arms handed to the caller.
    pub treatment_issued: u64,
    /// Control arms handed to the caller — each one is a real action withheld
    /// from the machine, so this is the number that measures the intervention.
    pub control_issued: u64,
    /// Controls the caller reported it actually honoured. It should track
    /// `control_issued`; a gap means something was asked to be withheld and
    /// went ahead anyway, which is the one outcome that would invalidate a
    /// pair without any counter noticing.
    pub control_honoured: u64,
    /// Arms reported in each terminal state.
    pub arms_applied_reverted: u64,
    pub arms_applied_no_revert: u64,
    pub arms_withheld: u64,
    /// Largest number of simultaneously open experiments seen this boot.
    pub open_high_watermark: u32,
    /// Experiments abandoned because the arms could not be compared on equal
    /// terms. Counted apart and never coerced to a zero-utility observation:
    /// "we did not measure" and "we measured nothing" are different facts.
    pub abandoned_not_comparable: u64,
    /// Attrition, **by arm**. Not measuring is correct, but if the treatment
    /// loses more windows than the control, excluding them quietly biases the
    /// effect upward: the surviving treatments would be the ones that went
    /// well. These make the loss visible so it can be shown non-differential.
    pub treatment_confounded: u64,
    pub control_confounded: u64,
    pub treatment_incomplete: u64,
    pub control_incomplete: u64,
    /// Experiments that left the estimator without contributing an effect,
    /// whatever the cause. The denominator for an attrition rate.
    pub pairs_censored: u64,
    /// A formerly completed comparison lost authenticated issuer provenance
    /// later. Historical completions remain counted, not active proof.
    #[serde(default)]
    pub pairs_revoked: u64,
    #[serde(default)]
    pub censored_blocked: u64,
    #[serde(default)]
    pub censored_failed: u64,
    #[serde(default)]
    pub censored_noop: u64,
    #[serde(default)]
    pub censored_missing_receipt: u64,
    #[serde(default)]
    pub censored_control_applied: u64,
    #[serde(default)]
    pub censored_revert_unobserved: u64,
    /// Predictions that resolved, by arm. Diagnostic only — it shows whether
    /// the two arms drew equivalent opportunities. It is never the effect,
    /// because whether a prediction comes true is not something a pre-warm can
    /// change; treating it as the outcome would measure noise and call it zero.
    pub treatment_predictions_resolved: u64,
    pub control_predictions_resolved: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenExperiment {
    experiment_id: ExperimentId,
    family: ActuatorFamily,
    action_class: ActionClass,
    arm: ExplorationArm,
    canonical_key: String,
    #[serde(default)]
    stratum_hash: u64,
    policy_version: u32,
    treatment_correlation: ProbeCorrelation,
    control_correlation: ProbeCorrelation,
    opened_cycle: u64,
    #[serde(default)]
    treatment_issued_cycle: Option<u64>,
    #[serde(default)]
    control_issued_cycle: Option<u64>,
    expires_after_cycle: u64,
    /// Which arm the caller was handed. Without it, the complement is unknown
    /// until something settles — which is exactly when the caller needs it,
    /// since it has to run the other half before either can settle.
    treatment_issued_first: bool,
    /// Whether the second arm has been handed to a caller at its **own**
    /// opportunity. An experiment is two opportunities, not one: the arms have
    /// to be measured over different intervals or the comparison is a window
    /// against itself.
    complement_served: bool,
    treatment: Option<ExplorationArmOutcome>,
    control: Option<ExplorationArmOutcome>,
    #[serde(default)]
    treatment_dispositions: Vec<ExecutionDisposition>,
    /// The actual first Applied DecisionId from Ledger. A later QoS Reverted
    /// is a separate CHILD receipt, never inferred from this correlation.
    #[serde(default)]
    treatment_parent_decision_id: Option<u64>,
    #[serde(default)]
    treatment_restore_decision_id: Option<u64>,
    #[serde(default)]
    control_dispositions: Vec<ExecutionDisposition>,
}

impl OpenExperiment {
    fn is_complete(&self) -> bool {
        self.treatment.is_some() && self.control.is_some()
    }
}

/// The producer. Holds no actuator and performs no action: it answers
/// questions and records what the caller reports back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MicroCanary {
    #[serde(skip)]
    pub boost_trial: crate::engine::boost_trial::BoostTrial,
    #[serde(skip)]
    benefit_verifier: crate::engine::sequential_benefit::SequentialBenefitVerifier,
    boot_epoch: u64,
    next_sequence: u64,
    next_correlation: u64,
    /// Deterministic stream, so a run can be replayed exactly.
    rng_state: u64,
    enabled: bool,
    /// Remaining forced draws. Bounded by construction and consumed only when
    /// an experiment actually opens.
    burst_remaining: u32,
    /// Cycle at which an unused burst lapses on its own.
    burst_expires_cycle: u64,
    open: Vec<OpenExperiment>,
    /// Issuer-owned, same-cycle receipts of assignments. A failed *preaction
    /// window reservation* cancels the unserved assignment before journal
    /// publication; an already executed/withheld arm remains immutable.
    #[serde(skip)]
    issued_this_cycle: Vec<CanaryArmIssue>,
    #[serde(skip)]
    issued_cycle: u64,
    /// Exact experiment identities of recently completed local pairs.
    /// Boot-local like the benefit verifier: old epoch receipts cannot reopen.
    #[serde(skip)]
    closed_receipt_ids: std::collections::VecDeque<ExperimentId>,
    metrics: MicroCanaryMetrics,
    /// What this producer is testing. `None` is not a default to fall back
    /// from: without it the producer answers `Proceed` to everything.
    #[serde(default)]
    intent: Option<ExperimentIntent>,
}

impl MicroCanary {
    /// Construct **disabled**. The producer that ships in a binary must do
    /// nothing until someone turns it on: a wired-but-dormant canary and a
    /// baseline have to be indistinguishable, or the comparison B exists for
    /// is worthless.
    pub fn new_disabled(boot_epoch: u64) -> Self {
        let mut c = Self::new(boot_epoch);
        c.enabled = false;
        c
    }

    /// Start sampling. The moment B begins.
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    pub fn new(boot_epoch: u64) -> Self {
        Self {
            boost_trial: crate::engine::boost_trial::BoostTrial::new(boot_epoch),
            benefit_verifier: crate::engine::sequential_benefit::SequentialBenefitVerifier::new(
                boot_epoch,
            ),
            boot_epoch,
            next_sequence: 0,
            next_correlation: 0,
            // Seeded from the boot epoch: reproducible within a boot, different
            // across boots, so a restart does not replay the same draws.
            rng_state: boot_epoch | 1,
            enabled: true,
            burst_remaining: 0,
            burst_expires_cycle: 0,
            open: Vec::with_capacity(MAX_OPEN_GLOBAL),
            issued_this_cycle: Vec::with_capacity(MAX_OPEN_GLOBAL * 2),
            issued_cycle: 0,
            closed_receipt_ids: std::collections::VecDeque::new(),
            metrics: MicroCanaryMetrics::default(),
            intent: None,
        }
    }

    pub fn metrics(&self) -> &MicroCanaryMetrics {
        &self.metrics
    }

    /// A late conflicting Journal receipt revokes only the named closed pair,
    /// while conservatively disabling the accumulated sequential confidence.
    /// This is evidence-only: EffectLedger physical undo is not released.
    pub fn revoke_closed_pair_receipt(&mut self, experiment_id: ExperimentId) -> bool {
        let Some(position) = self
            .closed_receipt_ids
            .iter()
            .position(|id| *id == experiment_id)
        else {
            return false;
        };
        self.closed_receipt_ids.remove(position);
        self.metrics.pairs_revoked = self.metrics.pairs_revoked.saturating_add(1);
        self.benefit_verifier.invalidate("late-journal-revocation");
        true
    }

    pub fn open_len(&self) -> usize {
        self.open.len()
    }

    /// Stop sampling. Open experiments are left to drain rather than dropped,
    /// so an arm already withheld still gets its pair.
    pub fn disable(&mut self) {
        self.enabled = false;
        self.boost_trial.cancel("canary-disabled");
        // A burst is an intent to sample now. Turning the canary off withdraws
        // that intent; leaving it armed would make the next `on` fire draws
        // nobody asked for at that moment.
        self.burst_remaining = 0;
    }

    /// Arm a bounded burst: the next `draws` eligible opportunities skip the
    /// lottery, and nothing else.
    ///
    /// This exists because the honest sampling rate is too slow to observe.
    /// InteractionQos reaches its offer on roughly 2.7% of cycles, so 5‰ is
    /// well under one draw per daemon lifetime — the protocol would be
    /// unobservable, not because it is broken but because it is rare.
    ///
    /// What a burst does **not** do: it does not raise the concurrent exposure
    /// caps, does not enable a family, does not survive the kill switch, does
    /// not extend a horizon, and does not decide which arm is the treatment.
    /// Only the question "is this opportunity an experiment at all" is forced;
    /// the coin that splits Treatment from Withhold is untouched, which is what
    /// keeps the resulting pairs valid rather than merely numerous.
    pub fn arm_burst(&mut self, draws: u32, cycle: u64) -> u32 {
        let granted = draws.min(MAX_BURST_DRAWS);
        self.burst_remaining = granted;
        self.burst_expires_cycle = cycle.saturating_add(BURST_TTL_CYCLES);
        granted
    }

    pub fn burst_remaining(&self) -> u32 {
        self.burst_remaining
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn offer_boost(
        &mut self,
        scope: crate::engine::boost_trial::BoostScope,
        context: crate::engine::boost_trial::TrialContext,
        cycle: u64,
    ) -> Option<crate::engine::boost_trial::BoostAssignment> {
        if !self.enabled
            || self.intent.is_none()
            || (!self.boost_trial.is_open() && self.open.len() >= MAX_OPEN_GLOBAL)
        {
            return None;
        }
        let first = ProbeCorrelation(self.mint_correlation()).ledger_correlation_id();
        let second = ProbeCorrelation(self.mint_correlation()).ledger_correlation_id();
        self.boost_trial.offer(scope, context, cycle, first, second)
    }

    /// Say what this producer is testing. Until it does, it draws nothing.
    ///
    /// Separate from `enable` because they answer different questions and were
    /// conflated once already: enabling is the operator permitting an
    /// experiment here, declaring is the experiment stating what it is for.
    pub fn declare_intent(&mut self, intent: ExperimentIntent) {
        if self.intent.as_ref().is_some_and(|old| old != &intent) {
            self.benefit_verifier
                .invalidate("experiment-intent-changed");
        }
        self.intent = Some(intent);
    }

    pub fn intent(&self) -> Option<&ExperimentIntent> {
        self.intent.as_ref()
    }

    /// MarkovPrewarm and, as a bootstrap, InteractionQos. Boost stays out.
    fn family_enabled(family: ActuatorFamily) -> bool {
        matches!(
            family,
            ActuatorFamily::MarkovPrewarm | ActuatorFamily::InteractionQos
        )
    }

    /// Sampling ceiling per family. Different rates because the families carry
    /// different risk: withholding a speculative pre-warm removes work, while
    /// withholding a QoS activation touches something the user is interacting
    /// with, so it is drawn half as often.
    fn sample_per_mille(family: ActuatorFamily) -> u64 {
        match family {
            ActuatorFamily::InteractionQos => INTERACTION_QOS_SAMPLE_PER_MILLE,
            _ => MARKOV_SAMPLE_PER_MILLE,
        }
    }

    fn next_u64(&mut self) -> u64 {
        // splitmix64: small, deterministic, adequate for a 1-in-100 draw.
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn budget_allows(&self, family: ActuatorFamily) -> bool {
        if self.open.len() + usize::from(self.boost_trial.is_open()) >= MAX_OPEN_GLOBAL {
            return false;
        }
        self.open.iter().filter(|e| e.family == family).count() < MAX_OPEN_PER_FAMILY
    }

    /// Offer one already-eligible opportunity.
    ///
    /// `eligible` is the caller's assertion that this opportunity passed every
    /// normal gate and Apollo was going to act on it. The micro-canary never
    /// makes something eligible; it only decides whether to withhold something
    /// that was going to happen anyway.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub fn offer(
        &mut self,
        family: ActuatorFamily,
        action_class: ActionClass,
        arm: ExplorationArm,
        canonical_key: &str,
        policy_version: u32,
        cycle: u64,
    ) -> ArmDecision {
        self.offer_with_stratum(
            family,
            action_class,
            arm,
            canonical_key,
            1,
            policy_version,
            cycle,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn offer_with_stratum(
        &mut self,
        family: ActuatorFamily,
        action_class: ActionClass,
        arm: ExplorationArm,
        canonical_key: &str,
        stratum_hash: u64,
        policy_version: u32,
        cycle: u64,
    ) -> ArmDecision {
        self.metrics.eligible_seen = self.metrics.eligible_seen.saturating_add(1);
        if !self.enabled {
            self.metrics.refused_disabled = self.metrics.refused_disabled.saturating_add(1);
            return ArmDecision::Proceed;
        }
        if !Self::family_enabled(family) {
            self.metrics.refused_family = self.metrics.refused_family.saturating_add(1);
            return ArmDecision::Proceed;
        }
        // An experiment has to say what it tests before it may take an action
        // away from the machine. The window is read out here rather than held
        // as a borrow: the counters below are mutable state on the same self.
        let Some(observation_window) = self
            .intent
            .as_ref()
            .map(ExperimentIntent::observation_window_cycles)
        else {
            self.metrics.refused_no_intent = self.metrics.refused_no_intent.saturating_add(1);
            return ArmDecision::Proceed;
        };
        if stratum_hash == 0 {
            self.metrics.refused_context = self.metrics.refused_context.saturating_add(1);
            return ArmDecision::Proceed;
        }
        // An experiment already waiting for its other half claims this
        // opportunity before any new draw. This is what makes a pair a
        // comparison: arm A was measured over the interval after *its*
        // opportunity, and arm B must be measured over the interval after a
        // different one. Opening both windows at a single opportunity would
        // subtract one system-wide utility delta from itself, which is zero by
        // construction and describes an action that was never taken.
        if let Some(pending) = self.serve_pending_complement(
            family,
            action_class,
            arm,
            canonical_key,
            stratum_hash,
            policy_version,
            cycle,
        ) {
            self.remember_issue(&pending, cycle);
            return pending;
        }
        // Draw first, budget second: a budget-refused draw must still consume
        // its share of the rate, or a full budget would silently raise the
        // sampling rate of everything that follows.
        let forced = self.burst_remaining > 0 && cycle < self.burst_expires_cycle;
        if !forced && self.next_u64() % 1_000 >= Self::sample_per_mille(family) {
            return ArmDecision::Proceed;
        }
        if !self.budget_allows(family) {
            self.metrics.refused_budget = self.metrics.refused_budget.saturating_add(1);
            return ArmDecision::Proceed;
        }

        // Identity is minted before randomisation, so which arm goes first
        // cannot influence what the experiment is called.
        let sequence = self.next_sequence.saturating_add(1);
        let Some(experiment_id) = ExperimentId::new(self.boot_epoch, sequence) else {
            return ArmDecision::Proceed;
        };
        self.next_sequence = sequence;
        if forced {
            // Consumed here and not at the draw: a forced draw that the budget
            // then refused produced no experiment, and charging it would spend
            // the burst on nothing.
            self.burst_remaining = self.burst_remaining.saturating_sub(1);
            self.metrics.forced_draws = self.metrics.forced_draws.saturating_add(1);
        }
        let treatment_correlation = ProbeCorrelation(self.mint_correlation());
        let control_correlation = ProbeCorrelation(self.mint_correlation());
        let treatment_first = self.next_u64() & 1 == 0;

        self.open.push(OpenExperiment {
            experiment_id,
            family,
            action_class,
            arm,
            canonical_key: canonical_key.to_string(),
            stratum_hash,
            policy_version,
            treatment_correlation,
            control_correlation,
            opened_cycle: cycle,
            treatment_issued_cycle: treatment_first.then_some(cycle),
            control_issued_cycle: (!treatment_first).then_some(cycle),
            // The horizon the experiment declared, not a constant the
            // experiment never saw.
            expires_after_cycle: cycle.saturating_add(observation_window),
            treatment_issued_first: treatment_first,
            complement_served: false,
            treatment: None,
            control: None,
            treatment_dispositions: Vec::new(),
            treatment_parent_decision_id: None,
            treatment_restore_decision_id: None,
            control_dispositions: Vec::new(),
        });
        self.metrics.sampled = self.metrics.sampled.saturating_add(1);

        let open_len = self.open.len() as u32;
        if open_len > self.metrics.open_high_watermark {
            self.metrics.open_high_watermark = open_len;
        }

        let decision = if treatment_first {
            self.metrics.treatment_issued = self.metrics.treatment_issued.saturating_add(1);
            ArmDecision::Treatment {
                experiment_id,
                correlation: treatment_correlation,
            }
        } else {
            self.metrics.control_issued = self.metrics.control_issued.saturating_add(1);
            ArmDecision::WithholdAsControl {
                experiment_id,
                correlation: control_correlation,
            }
        };
        self.remember_issue(&decision, cycle);
        decision
    }

    /// The caller confirms it actually withheld the action it was asked to
    /// withhold. Separate from issuing on purpose: a control that was issued
    /// and then quietly performed anyway produces a pair whose control arm is
    /// not a control, and no other counter would show it.
    pub fn confirm_control_honoured(&mut self) {
        self.metrics.control_honoured = self.metrics.control_honoured.saturating_add(1);
    }

    /// A lottery assignment is provisional until its exact preaction window
    /// has been accepted. A refused window did not withhold or apply anything:
    /// remove only THAT unserved same-cycle issuer from the journal handoff,
    /// count the abandoned experiment, and restore the issued-arm accounting.
    /// A successfully served earlier complement is never revoked or rewritten.
    pub fn cancel_unserved_arm(&mut self, decision: &ArmDecision, cycle: u64) -> bool {
        let Some(witness) = self.issued_for_arm(decision, cycle) else {
            return false;
        };
        if self.issued_cycle != cycle || !self.issued_this_cycle.contains(&witness) {
            return false;
        }
        self.issued_this_cycle.retain(|issued| issued != &witness);
        if !self.abandon_not_comparable(witness.experiment_id) {
            return false;
        }
        if witness.treatment {
            self.metrics.treatment_issued = self.metrics.treatment_issued.saturating_sub(1);
        } else {
            self.metrics.control_issued = self.metrics.control_issued.saturating_sub(1);
        }
        true
    }

    /// Pair feasibility is an immutable property of the declared policy and
    /// family observation horizon, not a grant of permission to experiment.
    pub fn can_measure_serial_pair(&self, family: ActuatorFamily) -> bool {
        self.intent.as_ref().is_some_and(|intent| {
            serial_arms_fit_declared_window(family, intent.observation_window_cycles())
        })
    }

    fn mint_correlation(&mut self) -> u64 {
        self.next_correlation = self.next_correlation.saturating_add(1);
        // Namespaced by boot so a correlation from a previous boot cannot be
        // mistaken for one of this boot's arms.
        (self.boot_epoch << 32) | (self.next_correlation & 0xFFFF_FFFF)
    }

    /// The complementary arm for an experiment already open, so the caller can
    /// run the half it has not run yet.
    /// Hand the waiting second arm to a caller that has a real opportunity for
    /// it. Consumes no draw and no burst: the experiment was already paid for
    /// when its first arm was issued.
    /// `policy_version` is part of the identity, not decoration.
    ///
    /// The two arms of an experiment are subtracted from each other, so
    /// everything that is not the action under test has to be equal on both
    /// sides. If the control ran under policy 1 and the treatment under policy
    /// 2, the difference between them measures the policy change and reports
    /// it as the effect of the action. The 2026-09-09 audit produced this by
    /// offering the same canonical key twice across a version bump and getting
    /// the pending complement handed back.
    #[allow(clippy::too_many_arguments)]
    fn serve_pending_complement(
        &mut self,
        family: ActuatorFamily,
        action_class: ActionClass,
        arm: ExplorationArm,
        canonical_key: &str,
        stratum_hash: u64,
        policy_version: u32,
        cycle: u64,
    ) -> Option<ArmDecision> {
        let id = self
            .open
            .iter()
            .find(|e| {
                e.family == family
                    && e.action_class == action_class
                    && e.arm == arm
                    && cycle <= e.expires_after_cycle
                    && e.canonical_key == canonical_key
                    && e.stratum_hash == stratum_hash
                    && e.policy_version == policy_version
                    && !e.complement_served
            })
            .map(|e| e.experiment_id)?;
        let decision = self.complementary_arm(id)?;
        if let Some(e) = self.open.iter_mut().find(|e| e.experiment_id == id) {
            e.complement_served = true;
            match decision {
                ArmDecision::Treatment { .. } => e.treatment_issued_cycle = Some(cycle),
                ArmDecision::WithholdAsControl { .. } => e.control_issued_cycle = Some(cycle),
                ArmDecision::Proceed => {}
            }
        }
        match decision {
            ArmDecision::Treatment { .. } => {
                self.metrics.treatment_issued = self.metrics.treatment_issued.saturating_add(1);
            }
            ArmDecision::WithholdAsControl { .. } => {
                self.metrics.control_issued = self.metrics.control_issued.saturating_add(1);
            }
            ArmDecision::Proceed => {}
        }
        Some(decision)
    }

    pub fn complementary_arm(&self, experiment_id: ExperimentId) -> Option<ArmDecision> {
        let e = self
            .open
            .iter()
            .find(|e| e.experiment_id == experiment_id)?;
        let want_control = match (e.treatment.is_some(), e.control.is_some()) {
            (true, false) => true,
            (false, true) => false,
            // Nothing has settled yet: the complement is whichever arm was not
            // handed out at assignment time.
            (false, false) => e.treatment_issued_first,
            (true, true) => return None,
        };
        Some(if want_control {
            ArmDecision::WithholdAsControl {
                experiment_id,
                correlation: e.control_correlation,
            }
        } else {
            ArmDecision::Treatment {
                experiment_id,
                correlation: e.treatment_correlation,
            }
        })
    }

    /// Which experiment and arm a utility-window key belongs to.
    ///
    /// The key is `ProbeCorrelation::ledger_correlation_id`, already namespaced
    /// by the scheduler, so it cannot collide with a real decision id.
    pub fn arm_for_ledger_id(
        &self,
        ledger_id: u64,
    ) -> Option<(ExperimentId, bool, ActuatorFamily)> {
        self.open.iter().find_map(|e| {
            if e.treatment_correlation.ledger_correlation_id() == ledger_id {
                Some((e.experiment_id, true, e.family))
            } else if e.control_correlation.ledger_correlation_id() == ledger_id {
                Some((e.experiment_id, false, e.family))
            } else {
                None
            }
        })
    }

    /// Immutable assignment witnessed by the issuer before Ledger resolution.
    /// A future receipt must carry this same token; action/time alone cannot
    /// authenticate an arm or its intentional control withholding.
    pub fn issued_for_arm(&self, decision: &ArmDecision, cycle: u64) -> Option<CanaryArmIssue> {
        let (experiment_id, correlation, treatment) = match decision {
            ArmDecision::Treatment {
                experiment_id,
                correlation,
            } => (*experiment_id, *correlation, true),
            ArmDecision::WithholdAsControl {
                experiment_id,
                correlation,
            } => (*experiment_id, *correlation, false),
            ArmDecision::Proceed => return None,
        };
        let entry = self
            .open
            .iter()
            .find(|entry| entry.experiment_id == experiment_id)?;
        let declared_cycle = if treatment {
            entry.treatment_issued_cycle
        } else {
            entry.control_issued_cycle
        };
        if declared_cycle != Some(cycle) {
            return None;
        }
        let expected_correlation = if treatment {
            entry.treatment_correlation
        } else {
            entry.control_correlation
        };
        if correlation != expected_correlation {
            return None;
        }
        Some(CanaryArmIssue {
            experiment_id,
            correlation,
            treatment,
            family: entry.family,
            action_key: entry.canonical_key.clone(),
            stratum_hash: entry.stratum_hash,
            policy_version: entry.policy_version,
            issued_cycle: cycle,
            horizon_cycles: u64::from(
                crate::engine::microexperiment_actions::family_horizon_cycles(entry.family)?,
            ),
            opened_cycle: entry.opened_cycle,
            expires_cycle: entry.expires_after_cycle,
        })
    }

    /// Recover the exact issuer-owned witness of an already served arm.
    /// This is an identity lookup, not authorization to infer a new arm from
    /// a correlation; the original issued cycle must be present in the open
    /// experiment. Restored or unissued complements return no witness.
    pub fn issued_for_ledger_id(&self, ledger_id: u64) -> Option<CanaryArmIssue> {
        let entry = self.open.iter().find(|e| {
            e.treatment_correlation.ledger_correlation_id() == ledger_id
                || e.control_correlation.ledger_correlation_id() == ledger_id
        })?;
        let treatment = entry.treatment_correlation.ledger_correlation_id() == ledger_id;
        let cycle = if treatment {
            entry.treatment_issued_cycle
        } else {
            entry.control_issued_cycle
        }?;
        let decision = if treatment {
            ArmDecision::Treatment {
                experiment_id: entry.experiment_id,
                correlation: entry.treatment_correlation,
            }
        } else {
            ArmDecision::WithholdAsControl {
                experiment_id: entry.experiment_id,
                correlation: entry.control_correlation,
            }
        };
        self.issued_for_arm(&decision, cycle)
    }

    fn remember_issue(&mut self, decision: &ArmDecision, cycle: u64) {
        if self.issued_cycle != cycle {
            self.issued_this_cycle.clear();
            self.issued_cycle = cycle;
        }
        if self.issued_this_cycle.len() < MAX_OPEN_GLOBAL * 2 {
            if let Some(issue) = self.issued_for_arm(decision, cycle) {
                self.issued_this_cycle.push(issue);
            }
        }
    }

    /// Existing live producer owns these assignments. Called once at the tail
    /// before its action receipts are joined, never reconstructed from a
    /// settled DecisionId or independently guessed from action/time.
    pub fn issued_at_cycle(&self, cycle: u64) -> Vec<CanaryArmIssue> {
        if self.issued_cycle == cycle {
            self.issued_this_cycle.clone()
        } else {
            Vec::new()
        }
    }

    /// Remember receipts that belong to an open arm. The utility sample that
    /// later closes the arm arrives tens of cycles after `recent` has rotated
    /// the episode out, so the observation has to live on the experiment.
    pub fn observe_resolved_episode(&mut self, episode: &ResolvedDecisionEpisode) {
        let ledger_id = episode.envelope.ledger_correlation.or_else(|| {
            episode
                .envelope
                .exploration
                .as_ref()
                .map(|metadata| metadata.correlation.ledger_correlation_id())
        });
        let Some(ledger_id) = ledger_id else {
            return;
        };
        let Some((experiment_id, is_treatment, _)) = self.arm_for_ledger_id(ledger_id) else {
            return;
        };
        // The correlation is only an index. Require the immutable token from
        // the actual producer, including epoch, arm, stratum, policy and issue
        // horizon. A local receipt with an identical number is not sufficient.
        let expected_issuer = self.issued_for_ledger_id(ledger_id);
        if expected_issuer.is_none()
            || episode.envelope.canary_issuer.as_ref() != expected_issuer.as_ref()
            || expected_issuer
                .as_ref()
                .is_some_and(|issuer| episode.envelope.action_key != issuer.action_key)
        {
            self.censor(
                experiment_id,
                Some(is_treatment),
                CensorCause::MissingReceipt,
            );
            return;
        }
        // A correlation is an index, not a receipt or proof of local execution.
        // Historical conflicting/imported dispositions must not become causal
        // arm outcomes, even when the utility window itself is unconfounded.
        let Some(receipt) = episode.envelope.receipt.as_ref() else {
            self.censor(
                experiment_id,
                Some(is_treatment),
                CensorCause::MissingReceipt,
            );
            return;
        };
        if !episode.coherent_terminal_receipt()
            || receipt.receipt_id == 0
            || !receipt
                .attribution
                .as_ref()
                .is_some_and(|origin| origin.grants_local_authority())
            || matches!(
                receipt.disposition,
                ExecutionDisposition::Applied | ExecutionDisposition::Blocked
            ) && !receipt.attribution.as_ref().is_some_and(|attribution| {
                matches!(attribution,
                    crate::engine::decision_ledger::ReceiptAttribution::Local { source }
                    if expected_issuer.as_ref().is_some_and(|issuer| {
                        witnessed_canary_arm_execution(issuer, source, &receipt.detail)
                    })
                )
            })
        {
            self.censor(
                experiment_id,
                Some(is_treatment),
                CensorCause::MissingReceipt,
            );
            return;
        }
        let qos_restoration = is_treatment
            && expected_issuer
                .as_ref()
                .is_some_and(|issued| issued.family == ActuatorFamily::InteractionQos)
            && matches!(
                receipt.disposition,
                ExecutionDisposition::Reverted
                    | ExecutionDisposition::Failed
                    | ExecutionDisposition::NoOp
            );
        let lineage_valid = self.open.iter().find(|e| e.experiment_id == experiment_id)
            .is_some_and(|entry| {
                if qos_restoration {
                    entry.treatment_parent_decision_id.is_some()
                        && entry.treatment_parent_decision_id
                            == episode.envelope.hierarchy.parent.map(|id| id.0)
                        && entry.treatment_parent_decision_id != Some(episode.id.0)
                        && entry.treatment_restore_decision_id
                            .is_none_or(|prior| prior == episode.id.0)
                        && episode.envelope.proposed_cycle == receipt.observed_cycle
                        && receipt.observed_cycle > expected_issuer.as_ref().unwrap().issued_cycle
                        && receipt.observed_cycle <= expected_issuer.as_ref().unwrap().expires_cycle
                        && receipt.observed_cycle < expected_issuer.as_ref().unwrap()
                            .issued_cycle.saturating_add(expected_issuer.as_ref().unwrap().horizon_cycles)
                        && matches!(receipt.attribution.as_ref(),
                            Some(crate::engine::decision_ledger::ReceiptAttribution::Local { source })
                            if witnessed_qos_arm_restoration(expected_issuer.as_ref().unwrap(), source,
                                &receipt.detail, receipt.disposition))
                } else if is_treatment && receipt.disposition == ExecutionDisposition::Applied {
                    entry.treatment_parent_decision_id.is_none_or(|prior| prior == episode.id.0)
                        && episode.envelope.hierarchy.parent.is_none()
                        && expected_issuer.as_ref().is_some_and(|issuer| {
                            episode.envelope.proposed_cycle == issuer.issued_cycle
                                && receipt.observed_cycle == issuer.issued_cycle
                        })
                } else {
                    // A standalone Reverted is never its own Applied parent;
                    // a control (including genuine withheld) cannot have a
                    // restorative child or inherit another decision's
                    // authorization. The independent Journal enforces the
                    // same ORIGINAL-root invariant on both arm roles.
                    episode.envelope.hierarchy.parent.is_none()
                        && receipt.disposition != ExecutionDisposition::Reverted
                        && expected_issuer.as_ref().is_some_and(|issuer| {
                            episode.envelope.proposed_cycle == issuer.issued_cycle
                                && receipt.observed_cycle == issuer.issued_cycle
                        })
                }
            });
        if !lineage_valid {
            self.censor(
                experiment_id,
                Some(is_treatment),
                CensorCause::MissingReceipt,
            );
            return;
        }
        let Some(experiment) = self.open.iter_mut().find(|e| {
            e.treatment_correlation.ledger_correlation_id() == ledger_id
                || e.control_correlation.ledger_correlation_id() == ledger_id
        }) else {
            return;
        };
        if qos_restoration {
            experiment.treatment_restore_decision_id = Some(episode.id.0);
        } else if is_treatment && receipt.disposition == ExecutionDisposition::Applied {
            experiment.treatment_parent_decision_id = Some(episode.id.0);
        }
        let slot = if experiment.treatment_correlation.ledger_correlation_id() == ledger_id {
            &mut experiment.treatment_dispositions
        } else {
            &mut experiment.control_dispositions
        };
        if slot.len() >= 8 {
            return;
        }
        if !slot.contains(&receipt.disposition) {
            slot.push(receipt.disposition);
        }
    }

    /// Close one utility-window key from receipts that were observed, never
    /// from the family of the action.
    pub fn settle_from_observed_receipt(
        &mut self,
        ledger_id: u64,
        settled_cycle: u64,
        utility_micros: i64,
        extra_dispositions: &[ExecutionDisposition],
    ) -> Option<CompletedExplorationPair> {
        let (experiment_id, is_treatment, _) = self.arm_for_ledger_id(ledger_id)?;
        let index = self
            .open
            .iter()
            .position(|e| e.experiment_id == experiment_id)?;
        let correlation = if is_treatment {
            self.open[index].treatment_correlation
        } else {
            self.open[index].control_correlation
        };
        let mut dispositions = if is_treatment {
            self.open[index].treatment_dispositions.clone()
        } else {
            self.open[index].control_dispositions.clone()
        };
        for disposition in extra_dispositions {
            if dispositions.len() >= 8 {
                break;
            }
            if !dispositions.contains(disposition) {
                dispositions.push(*disposition);
            }
        }
        let needs_revert = catalogued_effect_needs_revert(
            self.open[index].family,
            self.open[index].action_class,
            self.open[index].arm,
        );
        // A generic `Reverted` in supplemental dispositions is not a signed
        // child of the original Applied DecisionId. A QoS treatment needs the
        // actual owner restore episode, not just a compatible status string.
        if is_treatment
            && needs_revert == Some(true)
            && self.open[index].treatment_restore_decision_id.is_none()
        {
            self.censor(experiment_id, Some(true), CensorCause::RevertUnobserved);
            return None;
        }
        match close_from_observed_dispositions(is_treatment, &dispositions, needs_revert) {
            ObservedArmClose::Censor(cause) => {
                let mapped = match cause {
                    ReceiptCensorCause::MissingReceipt => CensorCause::MissingReceipt,
                    ReceiptCensorCause::Blocked => CensorCause::Blocked,
                    ReceiptCensorCause::Failed => CensorCause::Failed,
                    ReceiptCensorCause::NoOp => CensorCause::NoOp,
                    ReceiptCensorCause::ControlApplied => CensorCause::ControlApplied,
                    ReceiptCensorCause::RevertUnobserved => CensorCause::RevertUnobserved,
                };
                self.censor(experiment_id, Some(is_treatment), mapped);
                None
            }
            ObservedArmClose::Terminal(terminal) => self.record_arm(
                experiment_id,
                correlation,
                settled_cycle,
                terminal,
                utility_micros,
            ),
        }
    }

    /// Both correlations of an open experiment.
    ///
    /// **Not for opening both utility windows on one cycle.** The medallion
    /// scores a system-wide objective from a `before` and an `after` summary
    /// and ignores the key entirely, so two windows opened on the same cycle
    /// share both endpoints and yield the same number — an effect of zero by
    /// construction, for an arm that may never have run. Each arm's window
    /// belongs to its own opportunity; callers get that key from the
    /// `ArmDecision` they were handed. This accessor exists for identity
    /// checks.
    pub fn correlations(
        &self,
        experiment_id: ExperimentId,
    ) -> Option<(ProbeCorrelation, ProbeCorrelation)> {
        self.open
            .iter()
            .find(|e| e.experiment_id == experiment_id)
            .map(|e| (e.treatment_correlation, e.control_correlation))
    }

    /// Drop an experiment whose arms cannot be compared on equal terms.
    ///
    /// The case this exists for: an opportunity was assigned to treatment and
    /// the pre-warm then did not actuate. Its arm is not a treatment, and
    /// forcing it to a zero-utility observation would put a measurement that
    /// never happened into the estimator.
    pub fn abandon_not_comparable(&mut self, experiment_id: ExperimentId) -> bool {
        self.censor(experiment_id, None, CensorCause::NotComparable)
    }

    /// Censor an experiment, naming the arm responsible when one is.
    ///
    /// `arm_is_treatment` is `None` when the loss belongs to the experiment
    /// rather than to one side — both windows failing to open, for instance.
    pub fn censor(
        &mut self,
        experiment_id: ExperimentId,
        arm_is_treatment: Option<bool>,
        cause: CensorCause,
    ) -> bool {
        let before = self.open.len();
        self.open.retain(|e| e.experiment_id != experiment_id);
        let dropped = before != self.open.len();
        if !dropped {
            return false;
        }
        self.benefit_verifier.invalidate("censored-experiment");
        self.metrics.pairs_censored = self.metrics.pairs_censored.saturating_add(1);
        match (cause, arm_is_treatment) {
            (CensorCause::Confounded, Some(true)) => {
                self.metrics.treatment_confounded =
                    self.metrics.treatment_confounded.saturating_add(1)
            }
            (CensorCause::Confounded, Some(false)) => {
                self.metrics.control_confounded = self.metrics.control_confounded.saturating_add(1)
            }
            (CensorCause::Incomplete, Some(true)) => {
                self.metrics.treatment_incomplete =
                    self.metrics.treatment_incomplete.saturating_add(1)
            }
            (CensorCause::Incomplete, Some(false)) => {
                self.metrics.control_incomplete = self.metrics.control_incomplete.saturating_add(1)
            }
            (CensorCause::Blocked, _) => {
                self.metrics.censored_blocked = self.metrics.censored_blocked.saturating_add(1)
            }
            (CensorCause::Failed, _) => {
                self.metrics.censored_failed = self.metrics.censored_failed.saturating_add(1)
            }
            (CensorCause::NoOp, _) => {
                self.metrics.censored_noop = self.metrics.censored_noop.saturating_add(1)
            }
            (CensorCause::MissingReceipt, _) => {
                self.metrics.censored_missing_receipt =
                    self.metrics.censored_missing_receipt.saturating_add(1)
            }
            (CensorCause::ControlApplied, _) => {
                self.metrics.censored_control_applied =
                    self.metrics.censored_control_applied.saturating_add(1)
            }
            (CensorCause::RevertUnobserved, _) => {
                self.metrics.censored_revert_unobserved =
                    self.metrics.censored_revert_unobserved.saturating_add(1)
            }
            _ => {}
        }
        if matches!(
            cause,
            CensorCause::Confounded | CensorCause::Incomplete | CensorCause::NotComparable
        ) {
            self.metrics.abandoned_not_comparable =
                self.metrics.abandoned_not_comparable.saturating_add(1);
        }
        dropped
    }

    /// Record that a prediction resolved for one arm. Diagnostic: it shows the
    /// two arms drew equivalent opportunities. Never an effect.
    pub fn note_prediction_resolved(&mut self, treatment: bool) {
        if treatment {
            self.metrics.treatment_predictions_resolved = self
                .metrics
                .treatment_predictions_resolved
                .saturating_add(1);
        } else {
            self.metrics.control_predictions_resolved =
                self.metrics.control_predictions_resolved.saturating_add(1);
        }
    }

    /// Report a settled arm. Returns a completed pair once both have landed.
    pub fn record_arm(
        &mut self,
        experiment_id: ExperimentId,
        correlation: ProbeCorrelation,
        settled_cycle: u64,
        terminal_state: ArmTerminalState,
        utility_micros: i64,
    ) -> Option<CompletedExplorationPair> {
        let Some(index) = self
            .open
            .iter()
            .position(|e| e.experiment_id == experiment_id)
        else {
            self.metrics.endpoints_late = self.metrics.endpoints_late.saturating_add(1);
            return None;
        };
        let expires = self.open[index].expires_after_cycle;
        let opened = self.open[index].opened_cycle;
        let outcome = ExplorationArmOutcome {
            correlation_id: correlation,
            arm: self.open[index].arm,
            issued_cycle: if correlation == self.open[index].treatment_correlation {
                self.open[index].treatment_issued_cycle.unwrap_or(opened)
            } else {
                self.open[index].control_issued_cycle.unwrap_or(opened)
            },
            settled_cycle,
            terminal_state,
            utility_micros,
        };
        let complete;
        {
            let e = &mut self.open[index];
            let slot = if correlation == e.treatment_correlation {
                &mut e.treatment
            } else if correlation == e.control_correlation {
                &mut e.control
            } else {
                // The experiment is open but this is not one of its two arms.
                self.metrics.endpoints_late = self.metrics.endpoints_late.saturating_add(1);
                return None;
            };
            if slot.is_some() {
                self.metrics.endpoints_duplicate =
                    self.metrics.endpoints_duplicate.saturating_add(1);
                return None;
            }
            *slot = Some(outcome);
            complete = e.is_complete();
        }
        // Counted where the arm is recorded, not where the pair completes: the
        // first arm of every experiment returns early, so counting after the
        // completeness check would have made half of them invisible.
        match terminal_state {
            ArmTerminalState::AppliedAndReverted => {
                self.metrics.arms_applied_reverted =
                    self.metrics.arms_applied_reverted.saturating_add(1)
            }
            ArmTerminalState::AppliedNoRevertNeeded => {
                self.metrics.arms_applied_no_revert =
                    self.metrics.arms_applied_no_revert.saturating_add(1)
            }
            ArmTerminalState::WithheldByHoldout => {
                self.metrics.arms_withheld = self.metrics.arms_withheld.saturating_add(1)
            }
        }
        if !complete {
            return None;
        }

        let e = self.open.swap_remove(index);
        let verification = e
            .treatment_issued_cycle
            .zip(e.control_issued_cycle)
            .and_then(|(treatment_start, control_start)| {
                let treatment = e.treatment.as_ref()?;
                let control = e.control.as_ref()?;
                let key = crate::engine::microexperiment_actions::canonical_action_key(
                    e.family,
                    e.action_class,
                    e.arm,
                )?;
                if key != e.canonical_key {
                    return None;
                }
                Some(crate::engine::sequential_benefit::BenefitObservation {
                    boot_epoch: self.boot_epoch,
                    sequence: e.experiment_id.0 as u64,
                    action_key: e.canonical_key.clone(),
                    stratum_hash: e.stratum_hash,
                    policy_version: e.policy_version,
                    horizon_cycles: u64::from(
                        crate::engine::microexperiment_actions::family_horizon_cycles(e.family)?,
                    ),
                    deadline_cycles: e.expires_after_cycle.saturating_sub(e.opened_cycle),
                    treatment_start,
                    treatment_end: treatment.settled_cycle,
                    control_start,
                    control_end: control.settled_cycle,
                    treatment_utility_micros: treatment.utility_micros,
                    control_utility_micros: control.utility_micros,
                })
            });
        let treatment = e.treatment.expect("complete");
        let control = e.control.expect("complete");
        match CompletedExplorationPair::assemble(
            e.experiment_id,
            e.family,
            e.action_class,
            e.canonical_key,
            e.policy_version,
            self.boot_epoch,
            treatment,
            control,
            expires,
            expires,
        ) {
            Ok(pair) => {
                if self.metrics.control_honoured < self.metrics.control_issued {
                    self.benefit_verifier.invalidate("control-not-honoured");
                }
                if let Some(observation) = verification {
                    self.benefit_verifier.record(observation);
                } else {
                    self.benefit_verifier
                        .invalidate("missing-assignment-metadata");
                }
                self.metrics.pairs_completed = self.metrics.pairs_completed.saturating_add(1);
                if self.closed_receipt_ids.len()
                    >= crate::engine::microexperiment_lab::MAX_CONSUMED_EXPERIMENTS
                {
                    // A forgotten exact witness must never lend confidence to
                    // a later contradictory receipt. Do not widen bounds.
                    self.closed_receipt_ids.pop_front();
                    self.benefit_verifier
                        .invalidate("closed-receipt-history-exhausted");
                }
                self.closed_receipt_ids.push_back(pair.experiment_id);
                Some(pair)
            }
            Err(error) => {
                self.benefit_verifier.invalidate("assembly-refused");
                // The contract refused something this producer built. That is a
                // defect here, and it is counted rather than retried, because a
                // retry would only produce the same refusal.
                let _: PairAssemblyError = error;
                self.metrics.assembly_refused = self.metrics.assembly_refused.saturating_add(1);
                None
            }
        }
    }

    /// Abandon experiments past their horizon. Call once per cycle.
    pub fn expire(&mut self, cycle: u64) -> u64 {
        self.boost_trial.expire(cycle);
        // Attribute the loss to the arm that never reported, so attrition can
        // be shown non-differential rather than merely counted.
        let missing: Vec<Option<bool>> = self
            .open
            .iter()
            .filter(|e| cycle > e.expires_after_cycle)
            .map(|e| match (e.treatment.is_some(), e.control.is_some()) {
                (true, false) => Some(false),
                (false, true) => Some(true),
                _ => None,
            })
            .collect();
        let before = self.open.len();
        self.open.retain(|e| cycle <= e.expires_after_cycle);
        let dropped = (before - self.open.len()) as u64;
        if dropped > 0 {
            self.benefit_verifier.invalidate("expired-experiment");
        }
        self.metrics.pairs_expired = self.metrics.pairs_expired.saturating_add(dropped);
        self.metrics.pairs_censored = self.metrics.pairs_censored.saturating_add(dropped);
        for arm in missing {
            match arm {
                Some(true) => {
                    self.metrics.treatment_incomplete =
                        self.metrics.treatment_incomplete.saturating_add(1)
                }
                Some(false) => {
                    self.metrics.control_incomplete =
                        self.metrics.control_incomplete.saturating_add(1)
                }
                None => {}
            }
        }
        dropped
    }

    /// Copy this producer's accounting onto `RuntimeMetrics`.
    ///
    /// Lives here rather than in the daemon loop: three counters were added to
    /// the lab and never reached that struct, each time because the mapping sat
    /// inline where no test could walk it.
    pub fn publish(&self, out: &mut crate::engine::types::RuntimeMetrics) {
        out.boost_trial = self.boost_trial.status();
        if out.boost_trial.enabled && !self.enabled {
            out.boost_trial.state = "canary-off".into();
        }
        out.benefit_verification = self.benefit_verifier.snapshot();
        let m = &self.metrics;
        out.canary_enabled = self.enabled;
        out.canary_eligible_seen = m.eligible_seen;
        out.canary_sampled = m.sampled;
        out.canary_refused_budget = m.refused_budget;
        out.canary_refused_family = m.refused_family;
        out.canary_refused_disabled = m.refused_disabled;
        out.canary_refused_context = m.refused_context;
        out.canary_refused_no_intent = m.refused_no_intent;
        // Published here rather than in the daemon loop, beside every other
        // canary counter, so the experiment's identity travels with the
        // numbers it produced.
        out.canary_intent = self
            .intent
            .as_ref()
            .map_or("unset", ExperimentIntent::id)
            .to_string();
        out.canary_treatment_issued = m.treatment_issued;
        out.canary_control_issued = m.control_issued;
        out.canary_control_honoured = m.control_honoured;
        out.canary_arms_applied_reverted = m.arms_applied_reverted;
        out.canary_arms_applied_no_revert = m.arms_applied_no_revert;
        out.canary_arms_withheld = m.arms_withheld;
        out.canary_pairs_completed = m.pairs_completed;
        out.canary_pairs_revoked = m.pairs_revoked;
        out.canary_pairs_expired = m.pairs_expired;
        out.canary_endpoints_late = m.endpoints_late;
        out.canary_endpoints_duplicate = m.endpoints_duplicate;
        out.canary_assembly_refused = m.assembly_refused;
        out.canary_forced_draws = m.forced_draws;
        out.canary_burst_remaining = u64::from(self.burst_remaining);
        out.canary_open_experiments = self.open.len() as u64;
        out.canary_open_high_watermark = u64::from(m.open_high_watermark);
        out.canary_observed_per_mille = self.observed_per_mille();
        out.canary_treatment_confounded = m.treatment_confounded;
        out.canary_control_confounded = m.control_confounded;
        out.canary_treatment_incomplete = m.treatment_incomplete;
        out.canary_control_incomplete = m.control_incomplete;
        out.canary_pairs_censored = m.pairs_censored;
        out.canary_censored_blocked = m.censored_blocked;
        out.canary_censored_failed = m.censored_failed;
        out.canary_censored_noop = m.censored_noop;
        out.canary_censored_missing_receipt = m.censored_missing_receipt;
        out.canary_censored_control_applied = m.censored_control_applied;
        out.canary_censored_revert_unobserved = m.censored_revert_unobserved;
    }

    /// Observed sampling rate per thousand. For a kill condition that reads
    /// what happened rather than what was configured.
    pub fn observed_per_mille(&self) -> f64 {
        if self.metrics.eligible_seen == 0 {
            return 0.0;
        }
        (self.metrics.sampled as f64) * 1_000.0 / (self.metrics.eligible_seen as f64)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn randomized_pair_publishes_incremental_utility_with_real_arm_starts() {
        let mut c = MicroCanary::new(7);
        c.declare_intent(intent_with_window(500));
        let key = "markov_prewarm:predicted_app";
        let offer = |c: &mut MicroCanary, cycle| {
            c.offer_with_stratum(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                key,
                77,
                3,
                cycle,
            )
        };
        let first = (0..100_000)
            .map(|_| offer(&mut c, 10))
            .find(|decision| !matches!(decision, ArmDecision::Proceed))
            .unwrap();
        let (id, correlation) = ids(&first);
        let first_treatment = matches!(first, ArmDecision::Treatment { .. });
        if !first_treatment {
            c.confirm_control_honoured();
        }
        assert!(c
            .record_arm(
                id,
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
        let second = offer(&mut c, 131);
        let (second_id, second_correlation) = ids(&second);
        assert_eq!(id, second_id);
        if first_treatment {
            c.confirm_control_honoured();
        }
        let pair = c
            .record_arm(
                id,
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
        assert_ne!(pair.treatment.issued_cycle, pair.control.issued_cycle);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        let status = &out.benefit_verification;
        assert_eq!(status.accepted_pairs, 1);
        assert!(status.blocker.is_empty(), "{status:?}");
        assert_eq!(status.latest.as_ref().unwrap().key.stratum_hash, 77);
        assert!(!status.user_benefit_verified);
        let mut restored: MicroCanary =
            serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        restored.publish(&mut out);
        assert_eq!(out.benefit_verification.blocker, "restored-run-unverified");
        assert_eq!(out.benefit_verification.accepted_pairs, 0);
        restored.disable();
    }

    #[test]
    fn expired_randomized_arm_invalidates_incremental_verification() {
        let mut c = declared(7);
        let first = offer_until_sampled(&mut c, 10).unwrap();
        assert!(!matches!(first, ArmDecision::Proceed));
        c.expire(10 + EXPERIMENT_HORIZON_CYCLES + 1);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.benefit_verification.blocker, "expired-experiment");
        assert!(!out.benefit_verification.user_benefit_verified);
    }

    use super::*;

    const BOOT: u64 = 0x5EED;

    fn canary() -> MicroCanary {
        declared(BOOT)
    }

    #[test]
    fn qos_producer_will_not_settle_a_reversible_treatment_without_exact_restore_parent() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
            DecisionLedger,
        };
        let (mut c, issued) = (1..=100)
            .find_map(|boot| {
                let mut c = declared(boot);
                c.arm_burst(1, 10);
                let decision = c.offer_with_stratum(
                    ActuatorFamily::InteractionQos,
                    ActionClass::InteractionForeground,
                    ExplorationArm::InteractionQosStandard,
                    "interaction_qos:foreground@standard",
                    77,
                    1,
                    10,
                );
                matches!(decision, ArmDecision::Treatment { .. })
                    .then(|| (issued_for_test(&c, &decision), c))
                    .and_then(|(issued, c)| issued.map(|issued| (c, issued)))
            })
            .expect("a seeded prospective treatment is deterministically reachable");
        let mut ledger = DecisionLedger::new();
        let mut applied = CycleDecisionEvents::default();
        applied.push(
            ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "pid:42",
                10,
                ActuatorDecisionOutcome::Applied,
                "acceleration-lease",
                "micro-canary treatment: acceleration attempted",
            )
            .with_correlation(issued.correlation.ledger_correlation_id())
            .with_canary_issuer(Some(issued.clone())),
        );
        let parent = ledger.ingest_cycle_events(&mut applied).remove(0);
        c.observe_resolved_episode(&parent);
        let mut no_real_restore = c.clone();
        assert!(no_real_restore
            .settle_from_observed_receipt(
                issued.correlation.ledger_correlation_id(),
                40,
                -350,
                &[ExecutionDisposition::Reverted],
            )
            .is_none());
        assert_eq!(no_real_restore.open_len(), 0);
        assert_eq!(no_real_restore.metrics().censored_revert_unobserved, 1);

        let make_restore = |parent: DecisionId, detail: &str, outcome| {
            ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "pid:42",
                20,
                outcome,
                "acceleration-lease",
                detail,
            )
            .with_correlation(issued.correlation.ledger_correlation_id())
            .with_canary_restoration(Some(issued.clone()), Some(parent))
        };
        let mut restore_bus = CycleDecisionEvents::default();
        restore_bus.push(make_restore(
            parent.id,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            ActuatorDecisionOutcome::Reverted,
        ));
        let child = ledger.ingest_cycle_events(&mut restore_bus).remove(0);
        assert_ne!(child.id, parent.id);
        let mut unorderable = c.clone();
        let mut same_cycle_as_close = child.clone();
        let closing_cycle = issued.issued_cycle + issued.horizon_cycles;
        same_cycle_as_close.envelope.proposed_cycle = closing_cycle;
        same_cycle_as_close
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .observed_cycle = closing_cycle;
        unorderable.observe_resolved_episode(&same_cycle_as_close);
        assert_eq!(unorderable.open_len(), 0);
        assert_eq!(unorderable.metrics().pairs_censored, 1);
        let mut forged = c.clone();
        let mut wrong_parent = child.clone();
        wrong_parent.envelope.hierarchy.parent = Some(DecisionId(parent.id.0 + 777));
        forged.observe_resolved_episode(&wrong_parent);
        assert_eq!(
            forged.open_len(),
            0,
            "foreign restoration parent cannot teach"
        );

        c.observe_resolved_episode(&child);
        assert_eq!(c.open_len(), 1);
        assert_eq!(c.open[0].treatment_parent_decision_id, Some(parent.id.0));
        assert_eq!(c.open[0].treatment_restore_decision_id, Some(child.id.0));
        assert_eq!(
            c.open[0].treatment_dispositions,
            [
                ExecutionDisposition::Applied,
                ExecutionDisposition::Reverted
            ]
        );
        assert!(
            c.settle_from_observed_receipt(
                issued.correlation.ledger_correlation_id(),
                40,
                -250,
                &[],
            )
            .is_none(),
            "one genuinely restored treatment is not an A/B pair"
        );
        assert_eq!(c.metrics().pairs_censored, 0);
        assert_eq!(
            c.open[0].treatment.as_ref().map(|o| o.utility_micros),
            Some(-250)
        );
    }

    fn issued_for_test(c: &MicroCanary, decision: &ArmDecision) -> Option<CanaryArmIssue> {
        c.issued_for_arm(decision, 10)
    }

    #[test]
    fn frozen_markov_pair_window_cannot_fit_two_disjoint_prospective_horizons() {
        let c = canary();
        assert!(!serial_arms_fit_declared_window(
            ActuatorFamily::MarkovPrewarm,
            EXPERIMENT_HORIZON_CYCLES,
        ));
        assert!(!c.can_measure_serial_pair(ActuatorFamily::MarkovPrewarm));
        assert!(serial_arms_fit_declared_window(
            ActuatorFamily::MarkovPrewarm,
            241
        ));
        assert!(c.can_measure_serial_pair(ActuatorFamily::InteractionQos));
        // With actual ordering first closes N+120 at observe tail. The
        // complementary admission at N+120 is too early, N+121 finishes
        // N+241, past the unchanged policy's N+240 deadline.
        let first = 100_u64;
        let horizon = 120_u64;
        assert_eq!(first + horizon + 1 + horizon, first + 241);
        assert!(first + 241 > first + EXPERIMENT_HORIZON_CYCLES);
    }

    #[test]
    fn refused_preaction_reservation_cancels_only_unserved_issuer_and_control_count() {
        let mut c = canary();
        c.arm_burst(3, 10);
        let first = c.offer_with_stratum(
            ActuatorFamily::InteractionQos,
            ActionClass::InteractionForeground,
            ExplorationArm::InteractionQosStandard,
            "interaction_qos:foreground@standard",
            91,
            1,
            10,
        );
        assert!(!matches!(first, ArmDecision::Proceed));
        assert_eq!(c.issued_at_cycle(10).len(), 1);
        assert!(c.cancel_unserved_arm(&first, 10));
        assert!(c.issued_at_cycle(10).is_empty());
        assert!(!c.cancel_unserved_arm(&first, 10));
        assert_eq!(c.open_len(), 0);
        assert_eq!(c.metrics().control_issued, 0);
        assert_eq!(c.metrics().control_honoured, 0);
        assert_eq!(c.metrics().treatment_issued, 0);
        assert_eq!(c.metrics().pairs_censored, 1);
        assert_eq!(c.metrics().abandoned_not_comparable, 1);

        // A successful first arm is historical after cycle 11; cancellation
        // of only its new complement cannot retract that original issuance.
        let accepted = c.offer_with_stratum(
            ActuatorFamily::InteractionQos,
            ActionClass::InteractionForeground,
            ExplorationArm::InteractionQosStandard,
            "interaction_qos:foreground@standard",
            91,
            1,
            11,
        );
        assert!(!matches!(accepted, ArmDecision::Proceed));
        let original = c.issued_for_arm(&accepted, 11).unwrap();
        if !original.treatment {
            c.confirm_control_honoured();
        }
        let complement = c.offer_with_stratum(
            ActuatorFamily::InteractionQos,
            ActionClass::InteractionForeground,
            ExplorationArm::InteractionQosStandard,
            "interaction_qos:foreground@standard",
            91,
            1,
            12,
        );
        assert_ne!(
            original.treatment,
            matches!(complement, ArmDecision::Treatment { .. })
        );
        assert!(c.cancel_unserved_arm(&complement, 12));
        assert!(c.issued_at_cycle(12).is_empty());
        assert_eq!(c.metrics().control_issued, c.metrics().control_honoured);
        assert_eq!(
            c.metrics().treatment_issued + c.metrics().control_issued,
            1,
            "only the originally served arm counts as issued"
        );
    }

    /// An enabled producer that has said what it tests. Every test below one
    /// of these is about something other than the declaration itself.
    fn declared(boot: u64) -> MicroCanary {
        let mut c = MicroCanary::new(boot);
        c.declare_intent(ExperimentIntent::standing().expect("standing declaration"));
        c
    }

    /// Offer until one opportunity is sampled, or give up. Deterministic: the
    /// stream is seeded from the boot epoch.
    fn offer_until_sampled(c: &mut MicroCanary, cycle: u64) -> Option<ArmDecision> {
        for _ in 0..100_000 {
            match c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                cycle,
            ) {
                ArmDecision::Proceed => continue,
                other => return Some(other),
            }
        }
        None
    }

    fn ids(d: &ArmDecision) -> (ExperimentId, ProbeCorrelation) {
        match d {
            ArmDecision::Treatment {
                experiment_id,
                correlation,
            }
            | ArmDecision::WithholdAsControl {
                experiment_id,
                correlation,
            } => (*experiment_id, *correlation),
            ArmDecision::Proceed => panic!("not sampled"),
        }
    }

    /// Drive one experiment to completion from whichever arm came first.
    fn complete_one(c: &mut MicroCanary, cycle: u64) -> Option<CompletedExplorationPair> {
        let first = offer_until_sampled(c, cycle)?;
        let (id, corr) = ids(&first);
        let first_state = match first {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        // Utility by role, never by order: which arm came first is random, so a
        // test that pays the first arm 100 asserts a coin flip.
        let first_utility = if matches!(first, ArmDecision::Treatment { .. }) {
            100
        } else {
            40
        };
        assert!(c
            .record_arm(id, corr, cycle + 1, first_state, first_utility)
            .is_none());
        let second = c.complementary_arm(id).expect("complementary arm");
        let (_, corr2) = ids(&second);
        let second_state = match second {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        let second_utility = if matches!(second, ArmDecision::Treatment { .. }) {
            100
        } else {
            40
        };
        c.record_arm(id, corr2, cycle + 2, second_state, second_utility)
    }

    /// A declaration with a window of the caller's choosing, for the tests
    /// that care what the window does rather than what it says.
    fn intent_with_window(cycles: u64) -> ExperimentIntent {
        ExperimentIntent::declare(
            "withheld-actuation-test",
            "withholding an eligible actuation changes system utility",
            "markov prewarm, cache only",
            ExpectedEffect::Increase,
            "medallion system utility, micros",
            "the paired control arm",
            cycles,
            0.95,
            &["safety.rs veto", "the operator kill switch"],
            &["memory_pressure", "user_presence"],
        )
        .expect("a complete declaration")
    }

    // ── 0. an experiment must say what it tests ─────────────────────────────

    /// Test A. A producer that cannot say what it is testing may not withhold
    /// anything, however enabled it is.
    #[test]
    fn a_canary_without_a_declared_experiment_cannot_run() {
        let mut c = MicroCanary::new(BOOT);
        assert!(c.is_enabled(), "enabled — and still it may not draw");
        assert!(c.intent().is_none());
        for cycle in 0..50_000u64 {
            assert_eq!(
                c.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app@cache_only",
                    1,
                    cycle,
                ),
                ArmDecision::Proceed,
                "an experiment that never said what it tests may not take an \
                 action away from the machine"
            );
        }
        let m = c.metrics();
        assert_eq!(m.sampled, 0);
        assert_eq!(m.control_issued, 0, "nothing was withheld");
        assert_eq!(m.treatment_issued, 0);
        assert_eq!(
            m.refused_no_intent, 50_000,
            "and the refusal is counted, not silent"
        );
        assert_eq!(c.open_len(), 0);

        // The published string says which of the two "unset"s this is: the
        // experiment never declared, not the operator never asked.
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.canary_intent, "unset");
        assert_eq!(out.canary_refused_no_intent, 50_000);

        // The same producer, once it says what it tests, draws.
        c.declare_intent(ExperimentIntent::standing().expect("standing declaration"));
        assert!(
            offer_until_sampled(&mut c, 1).is_some(),
            "a declared experiment may draw"
        );
        c.publish(&mut out);
        assert_eq!(out.canary_intent, "withheld-actuation-v1");
    }

    /// The standing declaration has to hold to the same rule it enforces.
    #[test]
    fn the_standing_declaration_is_complete() {
        let standing = ExperimentIntent::standing().expect("standing declaration");
        assert_eq!(standing.validate(), Ok(()));
        assert_eq!(
            standing.observation_window_cycles(),
            EXPERIMENT_HORIZON_CYCLES
        );
    }

    /// Each field is load-bearing: an incomplete declaration cannot be built,
    /// and cannot be smuggled past `declare` through a file either.
    #[test]
    fn an_incomplete_declaration_is_refused() {
        assert_eq!(
            ExperimentIntent::declare(
                "",
                "h",
                "a",
                ExpectedEffect::Increase,
                "m",
                "b",
                10,
                0.9,
                &["bound"],
                &["var"],
            ),
            Err("an experiment needs an id")
        );
        for (window, confidence, bounds, variables, expected) in [
            (
                0,
                0.9,
                &["bound"][..],
                &["var"][..],
                "an experiment needs a window to be observed over",
            ),
            (
                10,
                0.0,
                &["bound"][..],
                &["var"][..],
                "confidence required must sit in (0, 1]",
            ),
            (
                10,
                1.5,
                &["bound"][..],
                &["var"][..],
                "confidence required must sit in (0, 1]",
            ),
            (
                10,
                0.9,
                &[][..],
                &["var"][..],
                "an experiment that names no safety bound is not bounded",
            ),
            (
                10,
                0.9,
                &["bound"][..],
                &[""][..],
                "an experiment needs the variables that could explain its effect",
            ),
        ] {
            assert_eq!(
                ExperimentIntent::declare(
                    "id",
                    "h",
                    "a",
                    ExpectedEffect::Increase,
                    "m",
                    "b",
                    window,
                    confidence,
                    bounds,
                    variables,
                ),
                Err(expected)
            );
        }
        // And the same rule survives a round trip through JSON, which is the
        // path `declare` cannot guard.
        let raw = serde_json::to_string(&intent_with_window(30)).expect("serialise");
        let holed = raw.replace(
            "\"hypothesis\":\"withholding an eligible actuation changes system utility\"",
            "\"hypothesis\":\"\"",
        );
        assert_ne!(raw, holed, "the hypothesis field is where it was expected");
        let from_disk: ExperimentIntent = serde_json::from_str(&holed).expect("deserialise");
        assert_eq!(
            from_disk.validate(),
            Err("an experiment needs a hypothesis"),
            "a declaration read from disk is held to the rule it was built under"
        );
    }

    /// Test K. Neither a horizon that passes nor a prediction that resolves is
    /// an intervention: nothing was applied and nothing was withheld, so
    /// neither may be counted as one, and neither may reach the estimator.
    #[test]
    fn a_timeout_or_a_passive_prediction_is_not_an_executed_intervention() {
        let mut c = MicroCanary::new(BOOT);
        // A window shorter than the shipped horizon, so what expires the
        // experiment is demonstrably the declared window and not a constant.
        c.declare_intent(intent_with_window(30));
        let decision = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, _) = ids(&decision);

        // Whether a prediction came true is not something the action under
        // test can change, so it is a diagnostic and never an outcome.
        c.note_prediction_resolved(true);
        c.note_prediction_resolved(false);

        assert_eq!(c.expire(40), 0, "inside the window it declared, it stands");
        assert_eq!(
            c.expire(41),
            1,
            "and it lapses at the window the experiment declared, not at the \
             shipped horizon"
        );
        assert!(c.complementary_arm(id).is_none(), "the experiment is gone");

        let m = c.metrics();
        assert_eq!(m.treatment_predictions_resolved, 1);
        assert_eq!(m.control_predictions_resolved, 1);
        assert_eq!(m.pairs_expired, 1);
        assert_eq!(
            m.pairs_censored, 1,
            "a lapsed experiment is censored, never an observation of zero"
        );
        assert_eq!(
            m.arms_applied_reverted + m.arms_applied_no_revert + m.arms_withheld,
            0,
            "a horizon passing and a prediction resolving executed no \
             intervention between them"
        );
        assert_eq!(m.pairs_completed, 0);
        assert_eq!(m.control_honoured, 0, "nothing was confirmed withheld");
    }

    // ── 1. assignment ───────────────────────────────────────────────────────

    #[test]
    fn an_assignment_mints_identity_before_choosing_the_arm() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        assert_eq!(id.boot_epoch(), BOOT, "identity carries the boot");
        assert_ne!(corr.0, 0);
        assert_eq!(c.open_len(), 1);
        // Whichever arm it chose, the complement is the other one.
        let other = c.complementary_arm(id).expect("complement");
        assert_ne!(
            std::mem::discriminant(&d),
            std::mem::discriminant(&other),
            "the two arms must differ"
        );
    }

    #[test]
    fn a_completed_pair_carries_two_distinct_correlations() {
        let mut c = canary();
        let pair = complete_one(&mut c, 10).expect("pair completes");
        assert_ne!(
            pair.treatment.correlation_id, pair.control.correlation_id,
            "one assignment counted twice is not a controlled comparison"
        );
        assert_eq!(pair.experiment_id.boot_epoch(), BOOT);
        assert_eq!(c.metrics().pairs_completed, 1);
        assert_eq!(c.metrics().assembly_refused, 0);
        assert_eq!(c.open_len(), 0, "a completed experiment frees its slot");
    }

    // ── 2. expiry ───────────────────────────────────────────────────────────

    #[test]
    fn an_experiment_past_its_horizon_is_abandoned_and_frees_its_slot() {
        let mut c = canary();
        offer_until_sampled(&mut c, 10).expect("sampled");
        assert_eq!(c.open_len(), 1);
        assert_eq!(c.expire(10 + EXPERIMENT_HORIZON_CYCLES), 0, "not yet");
        assert_eq!(c.expire(11 + EXPERIMENT_HORIZON_CYCLES), 1);
        assert_eq!(c.open_len(), 0);
        assert_eq!(c.metrics().pairs_expired, 1);
    }

    // ── 3. restart ──────────────────────────────────────────────────────────

    #[test]
    fn a_restart_cannot_reuse_a_previous_boots_identity() {
        let mut a = declared(7);
        let da = offer_until_sampled(&mut a, 1).expect("sampled");
        let (ida, _) = ids(&da);
        let mut b = declared(8);
        let db = offer_until_sampled(&mut b, 1).expect("sampled");
        let (idb, _) = ids(&db);
        assert_ne!(ida, idb, "identity must not repeat across boots");
        assert_eq!(ida.boot_epoch(), 7);
        assert_eq!(idb.boot_epoch(), 8);
        // And an arm from the old boot cannot land on the new one.
        let (_, corra) = ids(&da);
        assert!(b
            .record_arm(ida, corra, 5, ArmTerminalState::WithheldByHoldout, 0)
            .is_none());
        assert_eq!(b.metrics().endpoints_late, 1);
    }

    // ── 4. duplicate endpoint ───────────────────────────────────────────────

    #[test]
    fn the_same_arm_reporting_twice_pays_once() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        let state = match d {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        assert!(c.record_arm(id, corr, 11, state, 5).is_none());
        assert!(c.record_arm(id, corr, 12, state, 5).is_none());
        assert_eq!(c.metrics().endpoints_duplicate, 1);
        assert_eq!(c.metrics().pairs_completed, 0);
    }

    // ── 5. late endpoint ────────────────────────────────────────────────────

    #[test]
    fn an_endpoint_for_an_abandoned_experiment_closes_nothing() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        c.expire(11 + EXPERIMENT_HORIZON_CYCLES);
        assert!(c
            .record_arm(id, corr, 400, ArmTerminalState::WithheldByHoldout, 9)
            .is_none());
        assert_eq!(c.metrics().endpoints_late, 1);
        assert_eq!(c.metrics().pairs_completed, 0);
    }

    // ── 6. canonical key reuse ──────────────────────────────────────────────

    #[test]
    fn two_experiments_on_the_same_key_never_share_identity() {
        let mut c = canary();
        let first = complete_one(&mut c, 10).expect("first pair");
        let second = complete_one(&mut c, 100).expect("second pair");
        assert_eq!(
            first.canonical_key, second.canonical_key,
            "same key by design"
        );
        assert_ne!(
            first.experiment_id, second.experiment_id,
            "reusing a key must not reuse an experiment"
        );
        assert_ne!(
            first.treatment.correlation_id,
            second.treatment.correlation_id
        );
        assert_ne!(first.control.correlation_id, second.control.correlation_id);
    }

    // ── 7. budget ───────────────────────────────────────────────────────────

    #[test]
    fn the_budget_caps_open_experiments_per_family_and_globally() {
        let mut c = canary();
        offer_until_sampled(&mut c, 10).expect("first sampled");
        assert_eq!(c.open_len(), 1);
        // The open experiment's own key claims one more opportunity, for its
        // complement — that is the pair, not a second experiment.
        let complement = c.offer(
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            "markov_prewarm:predicted_app@cache_only",
            3,
            11,
        );
        assert_ne!(complement, ArmDecision::Proceed, "the complement is served");
        assert_eq!(c.open_len(), 1, "still one experiment, now with both arms");
        // MarkovPrewarm allows one open experiment. Every further draw — the
        // complement included, once served — is refused for budget, never
        // silently admitted.
        for _ in 0..20_000 {
            let d = c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                11,
            );
            assert_eq!(d, ArmDecision::Proceed, "no second open experiment");
        }
        assert_eq!(c.open_len(), 1);
        assert!(
            c.metrics().refused_budget > 0,
            "budget refusals must be visible, not silent"
        );
        assert!(c.open_len() <= MAX_OPEN_GLOBAL);
    }

    #[test]
    fn the_sampling_rate_stays_at_or_under_one_percent() {
        // Draws are counted even when the budget refuses them, so a full budget
        // cannot silently raise the rate of everything that follows.
        let mut c = canary();
        for i in 0..200_000u64 {
            c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                i,
            );
            c.expire(i + EXPERIMENT_HORIZON_CYCLES + 1);
        }
        let rate = c.observed_per_mille();
        assert!(
            rate <= MARKOV_SAMPLE_PER_MILLE as f64 * 1.25,
            "observed {rate:.2}‰ over the 10‰ ceiling"
        );
    }

    // ── 8. starvation ───────────────────────────────────────────────────────

    #[test]
    fn a_blocked_family_never_starves_the_others() {
        // Boost is not enabled, so it must pass through untouched however long
        // an enabled family holds its slot. InteractionQos is enabled now as a
        // bootstrap, so it is no longer the example of a blocked family.
        let mut c = canary();
        offer_until_sampled(&mut c, 10).expect("markov holds its slot");
        for family in [ActuatorFamily::Boost] {
            for _ in 0..1_000 {
                assert_eq!(
                    c.offer(
                        family,
                        ActionClass::BoostBackground,
                        ExplorationArm::BoostOmission,
                        "boost:background@omission",
                        3,
                        11,
                    ),
                    ArmDecision::Proceed,
                    "a family that is not enabled is never withheld"
                );
            }
        }
        assert!(c.metrics().refused_family > 0);
        assert_eq!(c.open_len(), 1, "and no slot was taken from Markov");
    }

    // ── 9. kill switch ──────────────────────────────────────────────────────

    #[test]
    fn the_kill_switch_stops_sampling_and_lets_open_work_drain() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        c.disable();
        assert!(!c.is_enabled());
        for _ in 0..50_000 {
            assert_eq!(
                c.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app@cache_only",
                    3,
                    11,
                ),
                ArmDecision::Proceed
            );
        }
        assert_eq!(c.metrics().sampled, 1, "no new draw after the switch");
        // The experiment already withheld still completes: killing the switch
        // must not strand an arm that was already taken from the machine.
        let state = match d {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        assert!(c.record_arm(id, corr, 11, state, 1).is_none());
        let other = c.complementary_arm(id).expect("complement still available");
        let (_, corr2) = ids(&other);
        let state2 = match other {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        assert!(c.record_arm(id, corr2, 12, state2, 1).is_some());
    }

    #[test]
    fn an_issued_control_that_was_never_honoured_is_visible() {
        // The one failure no other counter would show: the caller is told to
        // withhold, goes ahead anyway, and the pair's control arm is not a
        // control. Issuing and honouring are counted separately so the gap
        // between them is readable.
        let mut c = canary();
        let mut issued_controls = 0;
        for cycle in 0..40_000u64 {
            if let ArmDecision::WithholdAsControl { .. } = c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                cycle,
            ) {
                issued_controls += 1;
                if issued_controls > 1 {
                    // Deliberately do not confirm this one.
                    break;
                }
                c.confirm_control_honoured();
            }
            c.expire(cycle + EXPERIMENT_HORIZON_CYCLES + 1);
        }
        assert!(issued_controls >= 2, "the draw must reach two controls");
        assert_eq!(c.metrics().control_issued, issued_controls);
        assert_eq!(
            c.metrics().control_honoured,
            issued_controls - 1,
            "the unhonoured control shows as a gap, not as silence"
        );
    }

    #[test]
    fn terminal_states_and_the_open_watermark_are_counted() {
        let mut c = canary();
        let pair = complete_one(&mut c, 10).expect("pair");
        let m = c.metrics();
        assert_eq!(m.arms_withheld, 1, "exactly one control arm settled");
        assert_eq!(
            m.arms_applied_reverted + m.arms_applied_no_revert,
            1,
            "and exactly one treatment arm"
        );
        assert!(m.open_high_watermark >= 1, "the peak is remembered");
        assert_eq!(m.pairs_completed, 1);
        assert_eq!(
            pair.control.terminal_state,
            ArmTerminalState::WithheldByHoldout
        );
    }

    #[test]
    fn every_canary_counter_reaches_runtime_metrics() {
        // The same walk that caught three counters stopping short of
        // `RuntimeMetrics` in the lab. Drive one full experiment so nothing is
        // zero by accident, then require each field to arrive.
        let mut c = canary();
        complete_one(&mut c, 10).expect("pair");
        c.confirm_control_honoured();
        c.offer(
            ActuatorFamily::Boost,
            ActionClass::BoostBackground,
            ExplorationArm::BoostOmission,
            "boost:background@omission",
            3,
            11,
        );
        c.offer_with_stratum(
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            "markov_prewarm:predicted_app@cache_only",
            0,
            3,
            12,
        );
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);

        assert!(out.canary_enabled);
        assert_eq!(out.canary_eligible_seen, c.metrics().eligible_seen);
        assert_eq!(out.canary_sampled, 1);
        assert_eq!(out.canary_refused_family, 1);
        assert_eq!(out.canary_refused_context, 1);
        assert_eq!(out.canary_control_honoured, 1);
        assert_eq!(out.canary_arms_withheld, 1);
        assert_eq!(
            out.canary_arms_applied_reverted + out.canary_arms_applied_no_revert,
            1
        );
        assert_eq!(out.canary_pairs_completed, 1);
        assert_eq!(out.canary_assembly_refused, 0);
        assert_eq!(out.canary_pairs_censored, 0);
        assert_eq!(out.canary_censored_blocked, 0);
        assert_eq!(out.canary_censored_failed, 0);
        assert_eq!(out.canary_censored_noop, 0);
        assert_eq!(out.canary_censored_missing_receipt, 0);
        assert_eq!(out.canary_censored_control_applied, 0);
        assert_eq!(out.canary_censored_revert_unobserved, 0);
        assert_eq!(out.canary_treatment_confounded, 0);
        assert_eq!(out.canary_control_incomplete, 0);
        assert!(out.canary_open_high_watermark >= 1);
        assert!(out.canary_observed_per_mille > 0.0);
        assert_eq!(
            out.canary_treatment_issued + out.canary_control_issued,
            1,
            "one arm was handed out for the one experiment"
        );
    }

    #[test]
    fn a_disabled_producer_is_indistinguishable_from_not_having_one() {
        // The property the whole pre-B baseline rests on. If a wired-but-off
        // canary differed from no canary at all, every comparison against the
        // baseline would be measuring the wiring instead of B.
        let mut c = MicroCanary::new_disabled(BOOT);
        assert!(!c.is_enabled());
        for cycle in 0..100_000u64 {
            assert_eq!(
                c.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app@cache_only",
                    1,
                    cycle,
                ),
                ArmDecision::Proceed,
                "a disabled producer never asks for anything to be withheld"
            );
        }
        let m = c.metrics();
        assert_eq!(m.sampled, 0);
        assert_eq!(
            m.control_issued, 0,
            "no action was withheld from the machine"
        );
        assert_eq!(m.control_honoured, 0);
        assert_eq!(m.treatment_issued, 0);
        assert_eq!(m.pairs_completed, 0);
        assert_eq!(c.open_len(), 0);
        assert_eq!(m.refused_disabled, 100_000, "and the refusals are visible");

        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert!(!out.canary_enabled);
        assert_eq!(out.canary_control_issued, 0);
        assert_eq!(out.canary_observed_per_mille, 0.0);
    }

    #[test]
    fn enabling_is_the_only_thing_that_starts_it() {
        let mut c = MicroCanary::new_disabled(BOOT);
        c.declare_intent(ExperimentIntent::standing().expect("standing declaration"));
        assert!(offer_until_sampled(&mut c, 1).is_none(), "off means off");
        c.enable();
        assert!(
            offer_until_sampled(&mut c, 1).is_some(),
            "and on means the draw resumes"
        );
    }

    // ── The four measurement invariants ─────────────────────────────────────

    #[test]
    fn invariant_1_the_arm_is_assigned_before_anything_could_act() {
        // `offer` returns the assignment and takes no action itself. The caller
        // cannot have emitted a pre-warm before it knows which arm it is in,
        // because the answer is what tells it whether to emit one.
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, _) = ids(&d);
        assert_eq!(c.open_len(), 1, "the experiment exists at assignment time");
        assert!(
            c.correlations(id).is_some(),
            "both correlations are minted up front, before either arm runs"
        );
        assert_eq!(c.metrics().arms_withheld, 0, "and nothing has settled yet");
    }

    #[test]
    fn invariant_2_both_arms_are_measured_on_the_same_yardstick() {
        // Same objective and horizon for both arms, so the yardstick is
        // identical — but each window opens at its own arm's opportunity, so
        // the two measure different intervals. What this test pins is that the
        // keys are distinct and both namespaced, so neither arm can silently
        // reuse the other's window. That the intervals differ is pinned by
        // `the_complement_is_served_at_its_own_later_opportunity`.
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, _) = ids(&d);
        let (t, k) = c.correlations(id).expect("both correlations");
        assert_ne!(t.ledger_correlation_id(), k.ledger_correlation_id());
        assert_eq!(
            c.arm_for_ledger_id(t.ledger_correlation_id()),
            Some((id, true, ActuatorFamily::MarkovPrewarm))
        );
        assert_eq!(
            c.arm_for_ledger_id(k.ledger_correlation_id()),
            Some((id, false, ActuatorFamily::MarkovPrewarm))
        );
        assert_eq!(
            c.arm_for_ledger_id(999_999),
            None,
            "a foreign key matches nothing"
        );
    }

    #[test]
    fn invariant_3_a_treatment_that_never_actuated_is_abandoned_not_zeroed() {
        // The trap this closes: an opportunity assigned to treatment whose
        // pre-warm then did not run. Its arm is not a treatment. Recording it
        // as a zero-utility observation would put a measurement that never
        // happened into the estimator.
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, _) = ids(&d);
        assert!(c.abandon_not_comparable(id));
        assert_eq!(c.open_len(), 0);
        assert_eq!(c.metrics().abandoned_not_comparable, 1);
        assert_eq!(c.metrics().pairs_completed, 0, "and no pair was produced");
        assert!(!c.abandon_not_comparable(id), "abandoning twice is a no-op");
    }

    #[test]
    fn invariant_4_a_pair_closes_only_when_both_sides_have_a_terminal_observation() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        let state = match d {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        assert!(
            c.record_arm(id, corr, 11, state, 500).is_none(),
            "one side is not a pair"
        );
        assert_eq!(c.metrics().pairs_completed, 0);
        let other = c.complementary_arm(id).expect("complement");
        let (_, corr2) = ids(&other);
        let state2 = match other {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedNoRevertNeeded,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        assert!(
            c.record_arm(id, corr2, 12, state2, 200).is_some(),
            "both sides terminal: now it is comparable"
        );
    }

    #[test]
    fn prediction_resolution_is_diagnostic_and_never_the_effect() {
        // hit/miss shows the arms drew equivalent opportunities. It contributes
        // nothing to the effect, which is utility_treatment - utility_control.
        let mut c = canary();
        c.note_prediction_resolved(true);
        c.note_prediction_resolved(false);
        let m = c.metrics();
        assert_eq!(m.treatment_predictions_resolved, 1);
        assert_eq!(m.control_predictions_resolved, 1);
        assert_eq!(m.pairs_completed, 0, "diagnostics close no pair");

        let pair = complete_one(&mut c, 10).expect("pair");
        assert_eq!(
            pair.effect_micros(),
            60,
            "the effect is the utility difference, nothing else"
        );
    }

    #[test]
    fn a_confounded_arm_is_censored_by_arm_and_never_becomes_a_zero() {
        // Not measuring is correct. Measuring zero is a lie. And if one arm
        // loses more windows than the other, excluding them quietly would bias
        // the effect: the surviving treatments would be the ones that went
        // well. So the loss is named, and named by arm.
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, _) = ids(&d);
        let was_treatment = matches!(d, ArmDecision::Treatment { .. });

        assert!(c.censor(id, Some(was_treatment), CensorCause::Confounded));

        let m = c.metrics();
        assert_eq!(m.pairs_censored, 1, "the pair left the estimator");
        assert_eq!(m.pairs_completed, 0, "it contributed no effect");
        if was_treatment {
            assert_eq!(m.treatment_confounded, 1);
            assert_eq!(m.control_confounded, 0);
        } else {
            assert_eq!(m.control_confounded, 1);
            assert_eq!(m.treatment_confounded, 0);
        }
        // The utility counters are untouched: nothing was recorded as zero.
        assert_eq!(m.arms_withheld, 0);
        assert_eq!(m.arms_applied_reverted + m.arms_applied_no_revert, 0);
        assert_eq!(c.open_len(), 0);
        assert!(
            !c.censor(id, Some(was_treatment), CensorCause::Confounded),
            "censoring twice is a no-op"
        );
    }

    #[test]
    fn an_expired_experiment_names_the_arm_that_never_reported() {
        let mut c = canary();
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        let first_is_treatment = matches!(d, ArmDecision::Treatment { .. });
        let state = if first_is_treatment {
            ArmTerminalState::AppliedNoRevertNeeded
        } else {
            ArmTerminalState::WithheldByHoldout
        };
        // One side reports; the other never does.
        assert!(c.record_arm(id, corr, 11, state, 77).is_none());
        c.expire(11 + EXPERIMENT_HORIZON_CYCLES);

        let m = c.metrics();
        assert_eq!(m.pairs_expired, 1);
        assert_eq!(m.pairs_censored, 1);
        if first_is_treatment {
            assert_eq!(m.control_incomplete, 1, "the control never reported");
            assert_eq!(m.treatment_incomplete, 0);
        } else {
            assert_eq!(m.treatment_incomplete, 1);
            assert_eq!(m.control_incomplete, 0);
        }
        assert_eq!(m.pairs_completed, 0);
    }

    #[test]
    fn attrition_can_be_shown_non_differential() {
        // The property the counters exist to support: with censoring split by
        // arm, a reader can compare the two sides instead of taking a single
        // aggregate on trust.
        let mut c = canary();
        for seq in 0..6u64 {
            let d = offer_until_sampled(&mut c, seq * 100 + 1);
            let Some(d) = d else { break };
            let (id, _) = ids(&d);
            c.censor(id, Some(seq % 2 == 0), CensorCause::Confounded);
        }
        let m = c.metrics();
        assert_eq!(
            m.treatment_confounded + m.control_confounded,
            m.pairs_censored,
            "every censored pair is attributable to a side"
        );
        assert_eq!(m.pairs_completed, 0);
    }

    // ── InteractionQos bootstrap ────────────────────────────────────────────

    fn term(d: &ArmDecision) -> ArmTerminalState {
        match d {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedAndReverted,
            _ => ArmTerminalState::WithheldByHoldout,
        }
    }

    fn offer_qos(c: &mut MicroCanary, cycle: u64) -> ArmDecision {
        c.offer(
            ActuatorFamily::InteractionQos,
            ActionClass::InteractionForeground,
            ExplorationArm::InteractionQosStandard,
            "interaction_qos:foreground@standard",
            1,
            cycle,
        )
    }

    #[test]
    fn a_qos_opportunity_reaches_the_producer_and_is_counted() {
        // The gap this closes: the family was enabled while nothing ever asked
        // the canary about it, so production ran 24 real activations against
        // `canary_eligible_seen = 0`.
        let mut c = canary();
        for cycle in 0..500u64 {
            offer_qos(&mut c, cycle);
        }
        assert_eq!(
            c.metrics().eligible_seen,
            500,
            "every offered opportunity is counted, sampled or not"
        );
        assert_eq!(c.metrics().refused_family, 0, "QoS is an enabled family");
    }

    #[test]
    fn qos_is_sampled_at_half_the_markov_rate() {
        // 5‰ against 10‰. The split between Treatment and Withhold happens
        // *inside* the sampled set — it does not add a second 5‰ on top.
        assert_eq!(INTERACTION_QOS_SAMPLE_PER_MILLE, 5);
        assert_eq!(MARKOV_SAMPLE_PER_MILLE, 10);

        let mut c = canary();
        for cycle in 0..300_000u64 {
            offer_qos(&mut c, cycle);
            c.expire(cycle + EXPERIMENT_HORIZON_CYCLES + 1);
        }
        let rate = c.observed_per_mille();
        assert!(
            rate <= INTERACTION_QOS_SAMPLE_PER_MILLE as f64 * 1.25,
            "observed {rate:.2}‰ over the 5‰ ceiling"
        );
        let m = c.metrics();
        assert_eq!(
            m.treatment_issued + m.control_issued,
            m.sampled,
            "the arms partition the sampled set; Withhold is not additional exposure"
        );
    }

    #[test]
    fn an_unsampled_qos_opportunity_behaves_exactly_as_production() {
        let mut c = canary();
        let mut proceeded = 0u64;
        for cycle in 0..2_000u64 {
            if matches!(offer_qos(&mut c, cycle), ArmDecision::Proceed) {
                proceeded += 1;
            }
        }
        assert!(
            proceeded >= 1_900,
            "the overwhelming majority must be untouched: {proceeded}/2000"
        );
    }

    #[test]
    fn a_disabled_canary_never_withholds_a_qos_acceleration() {
        let mut c = MicroCanary::new_disabled(BOOT);
        for cycle in 0..50_000u64 {
            assert_eq!(offer_qos(&mut c, cycle), ArmDecision::Proceed);
        }
        assert_eq!(c.metrics().control_issued, 0);
        assert_eq!(c.metrics().sampled, 0);
        assert_eq!(c.metrics().refused_disabled, 50_000);
    }

    #[test]
    fn a_qos_experiment_carries_its_family_through_to_the_pair() {
        // Family identity must survive the whole chain, or the lab cannot tell
        // protocol evidence from Markov authority.
        let mut c = canary();
        let mut decision = None;
        let mut sampled_at = 0u64;
        for cycle in 0..100_000u64 {
            match offer_qos(&mut c, cycle) {
                ArmDecision::Proceed => continue,
                other => {
                    decision = Some(other);
                    sampled_at = cycle;
                    break;
                }
            }
        }
        let d = decision.expect("QoS is sampled eventually");
        let (id, corr) = ids(&d);
        let (_, _, family) = c
            .arm_for_ledger_id(corr.ledger_correlation_id())
            .expect("the arm is findable by its window key");
        assert_eq!(family, ActuatorFamily::InteractionQos);

        let first_state = match d {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedAndReverted,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        let first_u = if matches!(d, ArmDecision::Treatment { .. }) {
            100
        } else {
            40
        };
        assert!(c
            .record_arm(id, corr, sampled_at + 1, first_state, first_u)
            .is_none());

        let other = c.complementary_arm(id).expect("complement");
        let (_, corr2) = ids(&other);
        let second_state = match other {
            ArmDecision::Treatment { .. } => ArmTerminalState::AppliedAndReverted,
            _ => ArmTerminalState::WithheldByHoldout,
        };
        let second_u = if matches!(other, ArmDecision::Treatment { .. }) {
            100
        } else {
            40
        };
        let pair = c
            .record_arm(id, corr2, sampled_at + 2, second_state, second_u)
            .expect("the pair completes");
        assert_eq!(pair.family, ActuatorFamily::InteractionQos);
        assert_eq!(pair.effect_micros(), 60);
        assert_eq!(
            pair.treatment.terminal_state,
            ArmTerminalState::AppliedAndReverted,
            "a QoS acceleration is applied and released, not left standing"
        );
    }

    #[test]
    fn boost_is_still_refused_by_the_producer() {
        let mut c = canary();
        for cycle in 0..5_000u64 {
            assert_eq!(
                c.offer(
                    ActuatorFamily::Boost,
                    ActionClass::BoostBackground,
                    ExplorationArm::BoostOmission,
                    "boost:background@omission",
                    1,
                    cycle,
                ),
                ArmDecision::Proceed
            );
        }
        assert_eq!(c.metrics().refused_family, 5_000);
        assert_eq!(c.metrics().sampled, 0);
    }

    // ── an experiment is two opportunities ──────────────────────────────────

    #[test]
    fn one_opportunity_cannot_complete_a_pair() {
        // The defect this pins: both arms were served at a single opportunity
        // and both utility windows opened on the same cycle. The medallion
        // scores a system-wide objective, so the two arms subtracted one
        // delta from itself — zero effect by construction — and the arm
        // labelled Treatment described an action that never ran.
        let mut c = canary();
        c.arm_burst(1, 0);
        let first = offer_qos(&mut c, 0);
        assert_ne!(first, ArmDecision::Proceed, "the opportunity is sampled");
        let (id, corr) = ids(&first);

        // Only the served arm exists so far. Its complement has no window,
        // because it has had no opportunity.
        assert!(
            c.record_arm(id, corr, 1, term(&first), 100).is_none(),
            "one arm cannot close a pair"
        );
        assert_eq!(c.metrics().pairs_completed, 0);
    }

    #[test]
    fn the_complement_is_served_at_its_own_later_opportunity() {
        let mut c = canary();
        c.arm_burst(1, 0);
        let first = offer_qos(&mut c, 0);
        let (id, corr_a) = ids(&first);
        assert!(c.record_arm(id, corr_a, 1, term(&first), 100).is_none());

        // A later opportunity for the same key is claimed by the waiting
        // experiment, not by a new draw.
        let sampled_before = c.metrics().sampled;
        let second = offer_qos(&mut c, 40);
        assert_ne!(second, ArmDecision::Proceed, "the complement is served");
        assert_eq!(
            c.metrics().sampled,
            sampled_before,
            "serving a complement is not a new draw"
        );
        assert_eq!(c.metrics().forced_draws, 1, "and it spends no burst");

        let (id2, corr_b) = ids(&second);
        assert_eq!(id2, id, "same experiment");
        assert_ne!(corr_a, corr_b, "different arm");
        assert!(
            matches!(first, ArmDecision::Treatment { .. })
                != matches!(second, ArmDecision::Treatment { .. }),
            "one arm is the treatment and the other is the control"
        );

        let pair = c
            .record_arm(id, corr_b, 41, term(&second), 40)
            .expect("now the pair completes");
        assert_eq!(pair.family, ActuatorFamily::InteractionQos);
        // The two arms settled at different cycles, which is the whole point:
        // each measures the interval after its own opportunity.
        assert_ne!(
            pair.treatment.settled_cycle, pair.control.settled_cycle,
            "the arms must be measured over different intervals"
        );
        assert_eq!(pair.effect_micros(), 60);
    }

    #[test]
    fn issuance_survives_abandoned_experiment_until_cycle_tail_without_reconstruction() {
        let mut c = canary();
        c.arm_burst(1, 10);
        let first = offer_qos(&mut c, 10);
        assert_ne!(first, ArmDecision::Proceed);
        let witness = c.issued_for_arm(&first, 10).expect("issued witness");
        assert_eq!(c.issued_at_cycle(10), vec![witness.clone()]);
        let (id, _) = ids(&first);
        assert!(c.abandon_not_comparable(id));
        assert!(c.issued_for_arm(&first, 10).is_none());
        assert_eq!(c.issued_at_cycle(10), vec![witness]);
        assert!(c.issued_at_cycle(11).is_empty());
    }

    #[test]
    fn a_pending_complement_outranks_a_new_draw_but_not_the_kill_switch() {
        let mut c = canary();
        c.arm_burst(1, 0);
        let first = offer_qos(&mut c, 0);
        assert_ne!(first, ArmDecision::Proceed);
        c.disable();
        for cycle in 1..500u64 {
            assert_eq!(
                offer_qos(&mut c, cycle),
                ArmDecision::Proceed,
                "a disabled canary serves nothing, complement included"
            );
        }
    }

    #[test]
    fn a_complement_is_only_served_for_its_own_family_and_key() {
        let mut c = canary();
        c.arm_burst(1, 0);
        let first = offer_qos(&mut c, 0);
        assert_ne!(first, ArmDecision::Proceed);
        // Same family, different action: not this experiment's other half.
        assert_eq!(
            c.offer(
                ActuatorFamily::InteractionQos,
                ActionClass::InteractionForeground,
                ExplorationArm::InteractionQosStandard,
                "interaction_qos:foreground@other",
                1,
                1,
            ),
            ArmDecision::Proceed
        );
        // Different family entirely.
        assert_eq!(
            c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "interaction_qos:foreground@standard",
                1,
                1,
            ),
            ArmDecision::Proceed
        );
    }

    #[test]
    fn a_complement_is_served_once_and_not_again() {
        let mut c = canary();
        c.arm_burst(1, 0);
        assert_ne!(offer_qos(&mut c, 0), ArmDecision::Proceed);
        assert_ne!(offer_qos(&mut c, 1), ArmDecision::Proceed, "complement");
        for cycle in 2..2_000u64 {
            assert_eq!(
                offer_qos(&mut c, cycle),
                ArmDecision::Proceed,
                "a fully-served experiment claims no further opportunity"
            );
        }
        assert_eq!(
            c.open_len(),
            1,
            "still open, waiting for both arms to settle"
        );
    }

    // ── bounded burst ───────────────────────────────────────────────────────

    #[test]
    fn a_burst_forces_the_draw_and_nothing_else() {
        let mut c = canary();
        c.arm_burst(4, 0);
        let mut opened = 0u64;
        for cycle in 0..4u64 {
            // Each experiment must close before the next can open, because the
            // burst does not lift MAX_OPEN_PER_FAMILY.
            match offer_qos(&mut c, cycle * 10) {
                ArmDecision::Proceed => {}
                d => {
                    opened += 1;
                    let (id, corr) = ids(&d);
                    c.record_arm(id, corr, cycle * 10 + 1, term(&d), 100);
                    let other = c.complementary_arm(id).expect("complement");
                    let (_, corr2) = ids(&other);
                    c.record_arm(id, corr2, cycle * 10 + 2, term(&other), 40);
                }
            }
        }
        assert_eq!(opened, 4, "all four forced draws opened");
        assert_eq!(c.metrics().forced_draws, 4);
        assert_eq!(c.burst_remaining(), 0, "the burst is spent, not standing");

        // And afterwards the lottery is back. 2000 more opportunities at 5‰
        // expect about 10 draws — the test is that none of them are *forced*,
        // and that the rate is the declared one rather than the burst's.
        let before = c.metrics().sampled;
        for cycle in 100..2_100u64 {
            if !matches!(offer_qos(&mut c, cycle), ArmDecision::Proceed) {
                c.expire(cycle + EXPERIMENT_HORIZON_CYCLES + 1);
            }
        }
        assert_eq!(
            c.metrics().forced_draws,
            4,
            "the burst did not become a permanent rate"
        );
        let after = c.metrics().sampled - before;
        assert!(
            after < 40,
            "post-burst sampling is back near 5‰, got {after} of 2000"
        );
    }

    #[test]
    fn a_burst_does_not_choose_the_arm() {
        // The whole validity of the evidence rests on this: forcing *whether*
        // an opportunity is an experiment must not touch *which* arm it gets.
        let mut treatments_first = 0u32;
        for seed in 0..200u64 {
            let mut c = declared(BOOT + seed);
            c.arm_burst(1, 0);
            let d = offer_qos(&mut c, 0);
            if matches!(d, ArmDecision::Treatment { .. }) {
                treatments_first += 1;
            }
        }
        assert!(
            (60..=140).contains(&treatments_first),
            "arm assignment is still a coin flip: {treatments_first}/200 treatment-first"
        );
    }

    #[test]
    fn a_burst_is_bounded_and_cannot_be_asked_for_more() {
        let mut c = canary();
        assert_eq!(c.arm_burst(10_000, 0), MAX_BURST_DRAWS);
        assert_eq!(c.burst_remaining(), MAX_BURST_DRAWS);
    }

    #[test]
    fn an_unused_burst_lapses_on_its_own() {
        let mut c = canary();
        c.arm_burst(8, 0);
        // Nothing offered until well past the TTL.
        let late = BURST_TTL_CYCLES + 1;
        let mut forced = 0u64;
        for cycle in late..late + 200 {
            if !matches!(offer_qos(&mut c, cycle), ArmDecision::Proceed) {
                forced += 1;
                c.expire(cycle + EXPERIMENT_HORIZON_CYCLES + 1);
            }
        }
        assert_eq!(
            c.metrics().forced_draws,
            0,
            "an expired burst forces nothing"
        );
        assert!(forced <= 2, "only the lottery remained: {forced}");
    }

    #[test]
    fn a_burst_does_not_survive_the_kill_switch() {
        let mut c = canary();
        c.arm_burst(24, 0);
        c.disable();
        assert_eq!(c.burst_remaining(), 0);
        for cycle in 0..1_000u64 {
            assert_eq!(offer_qos(&mut c, cycle), ArmDecision::Proceed);
        }
        assert_eq!(c.metrics().forced_draws, 0);
    }

    #[test]
    fn a_burst_does_not_enable_a_family() {
        let mut c = canary();
        c.arm_burst(24, 0);
        for cycle in 0..500u64 {
            assert_eq!(
                c.offer(
                    ActuatorFamily::Boost,
                    ActionClass::BoostBackground,
                    ExplorationArm::BoostOmission,
                    "boost:background@omission",
                    1,
                    cycle,
                ),
                ArmDecision::Proceed
            );
        }
        assert_eq!(c.metrics().forced_draws, 0);
        assert_eq!(c.burst_remaining(), MAX_BURST_DRAWS, "nothing was spent");
    }

    #[test]
    fn a_forced_draw_the_budget_refuses_is_not_charged() {
        let mut c = canary();
        c.arm_burst(2, 0);
        // First offer opens an experiment and holds the family's only slot.
        assert!(!matches!(offer_qos(&mut c, 0), ArmDecision::Proceed));
        assert_eq!(c.burst_remaining(), 1);
        // A second *different* opportunity is forced but the budget is full.
        // (The same key would be served the first experiment's complement,
        // which is a pair completing, not a new experiment.)
        assert_eq!(
            c.offer(
                ActuatorFamily::InteractionQos,
                ActionClass::InteractionForeground,
                ExplorationArm::InteractionQosStandard,
                "interaction_qos:foreground@other",
                1,
                1,
            ),
            ArmDecision::Proceed
        );
        assert_eq!(
            c.burst_remaining(),
            1,
            "a draw that produced no experiment must not spend the burst"
        );
        assert_eq!(c.metrics().refused_budget, 1);
    }

    // ── 10. contractual reachability ────────────────────────────────────────

    #[test]
    fn the_enabled_configuration_can_actually_produce_the_evidence_it_owes() {
        // The test that would have caught both earlier designs: Shadow owed a
        // control endpoint no Shadow producer could emit, and hypothesis C
        // leaned on a scheduler that had minted six correlations in its whole
        // history. Assert the producer can reach every terminal state the
        // contract requires of it.
        let mut c = canary();
        let pair = complete_one(&mut c, 10).expect("the enabled family completes a pair");
        assert!(matches!(
            pair.treatment.terminal_state,
            ArmTerminalState::AppliedAndReverted | ArmTerminalState::AppliedNoRevertNeeded
        ));
        assert_eq!(
            pair.control.terminal_state,
            ArmTerminalState::WithheldByHoldout,
            "a control must come from a deliberate holdout"
        );
        assert_eq!(pair.effect_micros(), 60, "100 treatment - 40 control");
    }

    #[test]
    fn canary_enablement_never_replaces_the_shared_pair_gate() {
        assert!(pair_gate_allows_offer(true, "ready"));
        assert!(!pair_gate_allows_offer(false, "ready"));
        for blocker in [
            "",
            "operator-opt-in-required",
            "privacy-signal-stale",
            "continuity-protected",
            "budget-unavailable",
            "media-active",
        ] {
            assert!(!pair_gate_allows_offer(true, blocker), "{blocker}");
        }
    }

    #[test]
    fn complement_requires_the_same_context_stratum() {
        let mut c = canary();
        c.arm_burst(1, 0);
        let first = c.offer_with_stratum(
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            "markov_prewarm:predicted_app@cache_only",
            11,
            3,
            1,
        );
        assert_ne!(first, ArmDecision::Proceed);
        let wrong_context = c.offer_with_stratum(
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            "markov_prewarm:predicted_app@cache_only",
            22,
            3,
            2,
        );
        assert_eq!(wrong_context, ArmDecision::Proceed);
        let complement = c.offer_with_stratum(
            ActuatorFamily::MarkovPrewarm,
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            "markov_prewarm:predicted_app@cache_only",
            11,
            3,
            3,
        );
        assert_ne!(complement, ArmDecision::Proceed);
    }

    #[test]
    fn treatment_window_requires_a_real_mutation() {
        let decision = ArmDecision::Treatment {
            experiment_id: ExperimentId::new(1, 1).unwrap(),
            correlation: ProbeCorrelation(1),
        };
        assert!(!arm_has_comparable_window(&decision, false));
        assert!(arm_has_comparable_window(&decision, true));
    }

    fn markov_treatment_meta(
        correlation: ProbeCorrelation,
    ) -> crate::engine::exploration_scheduler::ExplorationMetadata {
        crate::engine::exploration_scheduler::ExplorationMetadata {
            correlation,
            family: ActuatorFamily::MarkovPrewarm,
            key: crate::engine::exploration_scheduler::ExplorationKey {
                family: ActuatorFamily::MarkovPrewarm,
                mode: crate::engine::exploration_scheduler::ExplorationMode::Treatment,
                arm: ExplorationArm::MarkovCacheOnly,
                action_class: ActionClass::MarkovPredictedApp,
                context: crate::engine::exploration_scheduler::ExplorationContext::General,
            },
            arm: ExplorationArm::MarkovCacheOnly,
            treatment: true,
            committed: true,
            cancelled: None,
        }
    }

    fn ingest_applied(
        ledger: &mut crate::engine::decision_ledger::DecisionLedger,
        correlation: ProbeCorrelation,
        metadata: crate::engine::exploration_scheduler::ExplorationMetadata,
        issued: CanaryArmIssue,
    ) -> crate::engine::decision_ledger::ResolvedDecisionEpisode {
        let mut events = crate::engine::decision_ledger::CycleDecisionEvents::default();
        events.push(
            crate::engine::decision_ledger::ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "target",
                issued.issued_cycle,
                crate::engine::decision_ledger::ActuatorDecisionOutcome::Applied,
                "focus-markov",
                "coalition_members=1 cache_bytes=4096 conflict_skips=0",
            )
            .with_exploration(metadata)
            .with_canary_issuer(Some(issued)),
        );
        let mut episodes = ledger.ingest_cycle_events(&mut events);
        assert_eq!(episodes.len(), 1, "{correlation:?} must settle");
        let _ = correlation;
        episodes.pop().expect("episode")
    }

    #[test]
    fn a_resolved_episode_closes_the_arm_from_its_receipt() {
        let mut c = canary();
        c.arm_burst(8, 1);
        let mut decision = None;
        for cycle in 1..200u64 {
            match c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app",
                3,
                cycle,
            ) {
                ArmDecision::Treatment {
                    experiment_id,
                    correlation,
                } => {
                    decision = Some((experiment_id, correlation));
                    break;
                }
                _ => continue,
            }
        }
        let (_id, correlation) = decision.expect("treatment sampled");
        let issued = c
            .issued_for_ledger_id(correlation.ledger_correlation_id())
            .unwrap();
        let mut ledger = crate::engine::decision_ledger::DecisionLedger::new();
        let episode = ingest_applied(
            &mut ledger,
            correlation,
            markov_treatment_meta(correlation),
            issued,
        );
        assert_eq!(
            episode.envelope.canary_issuer.as_ref(),
            c.issued_for_ledger_id(correlation.ledger_correlation_id())
                .as_ref(),
            "the fixture must transport the original typed witness: {episode:?}"
        );
        assert_eq!(
            episode.envelope.action_key,
            c.issued_for_ledger_id(correlation.ledger_correlation_id())
                .unwrap()
                .action_key,
            "the fixture must preserve the exact issuer action key"
        );
        let mut conflicting = c.clone();
        let mut contradictory = episode.clone();
        contradictory.envelope.id = crate::engine::decision_ledger::DecisionId(episode.id.0 + 41);
        conflicting.observe_resolved_episode(&contradictory);
        assert_eq!(conflicting.metrics().pairs_censored, 1);
        assert_eq!(conflicting.metrics().arms_applied_no_revert, 0);
        let mut wrong_terminal = c.clone();
        let mut forged_lifecycle = episode.clone();
        forged_lifecycle.envelope.lifecycle =
            crate::engine::decision_ledger::DecisionLifecycle::Failed;
        wrong_terminal.observe_resolved_episode(&forged_lifecycle);
        assert_eq!(wrong_terminal.metrics().pairs_censored, 1);
        assert_eq!(wrong_terminal.metrics().arms_applied_no_revert, 0);
        let mut premature = c.clone();
        let mut premature_settlement = episode.clone();
        premature_settlement.settled_cycle =
            episode.envelope.receipt.as_ref().unwrap().observed_cycle - 1;
        premature.observe_resolved_episode(&premature_settlement);
        assert_eq!(premature.metrics().pairs_censored, 1);
        c.observe_resolved_episode(&episode);
        let pair = c.settle_from_observed_receipt(
            correlation.ledger_correlation_id(),
            episode.settled_cycle,
            12,
            &[],
        );
        assert!(pair.is_none(), "one arm does not complete a pair");
        let m = c.metrics();
        assert_eq!(m.arms_applied_no_revert, 1);
        assert_eq!(
            m.arms_applied_reverted, 0,
            "Markov must not inherit a QoS terminal"
        );
        assert_eq!(m.pairs_censored, 0);
        assert_eq!(m.pairs_completed, 0);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.canary_arms_applied_no_revert, 1);
        assert_eq!(out.canary_censored_revert_unobserved, 0);
    }

    #[test]
    fn safety_blocked_with_matching_typed_control_issuer_is_not_a_withheld_arm() {
        let mut canary = canary();
        canary.arm_burst(8, 1);
        let control = (1..200_u64)
            .find_map(|cycle| {
                match canary.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app",
                    3,
                    cycle,
                ) {
                    ArmDecision::WithholdAsControl { correlation, .. } => Some(correlation),
                    _ => None,
                }
            })
            .expect("the independent control opportunity exists");
        let issued = canary
            .issued_for_ledger_id(control.ledger_correlation_id())
            .unwrap();
        let mut decisions = crate::engine::decision_ledger::DecisionLedger::new();
        let mut events = crate::engine::decision_ledger::CycleDecisionEvents::default();
        events.push(
            crate::engine::decision_ledger::ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "target",
                issued.issued_cycle,
                crate::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                "focus-markov",
                "protected process: safety blocked",
            )
            .with_correlation(control.ledger_correlation_id())
            .with_canary_issuer(Some(issued)),
        );
        let episode = decisions.ingest_cycle_events(&mut events).remove(0);
        assert!(
            episode.envelope.receipt.is_some(),
            "a local Blocked receipt exists"
        );
        canary.observe_resolved_episode(&episode);
        assert_eq!(canary.metrics().pairs_censored, 1);
        assert!(canary
            .settle_from_observed_receipt(
                control.ledger_correlation_id(),
                episode.settled_cycle,
                -20_000,
                &[],
            )
            .is_none());
        assert_eq!(canary.metrics().pairs_completed, 0);
        assert_eq!(
            canary.metrics().arms_withheld,
            0,
            "matching token and Blocked are not a deliberately retained control"
        );
    }

    #[test]
    fn genuinely_withheld_control_with_a_foreign_parent_is_not_a_root_arm() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
            DecisionLedger,
        };
        let mut canary = canary();
        canary.arm_burst(8, 1);
        let correlation = (1..200_u64)
            .find_map(|cycle| {
                match canary.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app",
                    3,
                    cycle,
                ) {
                    ArmDecision::WithholdAsControl { correlation, .. } => Some(correlation),
                    _ => None,
                }
            })
            .expect("issued deliberate withheld control");
        let issued = canary
            .issued_for_ledger_id(correlation.ledger_correlation_id())
            .unwrap();
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "app:opaque",
                issued.issued_cycle,
                ActuatorDecisionOutcome::Blocked,
                "focus-markov",
                "micro-canary deliberate control: admitted prewarm withheld",
            )
            .with_correlation(correlation.ledger_correlation_id())
            .with_canary_issuer(Some(issued)),
        );
        let mut episode = ledger.ingest_cycle_events(&mut events).remove(0);
        assert!(episode.envelope.receipt.is_some());
        episode.envelope.hierarchy.parent = Some(DecisionId(1_234));
        canary.observe_resolved_episode(&episode);
        assert_eq!(canary.metrics().pairs_censored, 1);
        assert_eq!(canary.metrics().arms_withheld, 0);
        assert!(canary
            .settle_from_observed_receipt(
                correlation.ledger_correlation_id(),
                episode.settled_cycle,
                100,
                &[],
            )
            .is_none());
        assert_eq!(canary.metrics().pairs_completed, 0);
    }

    #[test]
    fn coincident_local_correlation_never_substitutes_for_exact_issuer() {
        for wrong_issuer in [false, true] {
            let mut c = canary();
            c.arm_burst(8, 1);
            let correlation = (1..200)
                .find_map(|cycle| {
                    match c.offer(
                        ActuatorFamily::MarkovPrewarm,
                        ActionClass::MarkovPredictedApp,
                        ExplorationArm::MarkovCacheOnly,
                        "markov_prewarm:predicted_app",
                        3,
                        cycle,
                    ) {
                        ArmDecision::Treatment { correlation, .. } => Some(correlation),
                        _ => None,
                    }
                })
                .expect("authorized treatment");
            let issuer = c
                .issued_for_ledger_id(correlation.ledger_correlation_id())
                .unwrap();
            let mut ledger = crate::engine::decision_ledger::DecisionLedger::new();
            let mut episode = ingest_applied(
                &mut ledger,
                correlation,
                markov_treatment_meta(correlation),
                issuer.clone(),
            );
            assert_eq!(episode.envelope.canary_issuer.as_ref(), Some(&issuer));
            if wrong_issuer {
                let mut altered = issuer.clone();
                altered.stratum_hash += 1;
                episode.envelope.canary_issuer = Some(altered);
            } else {
                episode.envelope.canary_issuer = None;
            }
            c.observe_resolved_episode(&episode);
            assert!(c
                .settle_from_observed_receipt(
                    correlation.ledger_correlation_id(),
                    episode.settled_cycle,
                    -80_000,
                    &[],
                )
                .is_none());
            assert_eq!(c.metrics().pairs_censored, 1);
            assert_eq!(c.metrics().arms_applied_no_revert, 0);
            assert_eq!(c.metrics().pairs_completed, 0);
        }
    }

    #[test]
    fn conflicting_and_imported_correlated_receipts_censor_before_legacy_pair_closure() {
        for conflict in [false, true] {
            let mut c = canary();
            c.arm_burst(8, 1);
            let correlation = (1..200)
                .find_map(|cycle| {
                    match c.offer(
                        ActuatorFamily::MarkovPrewarm,
                        ActionClass::MarkovPredictedApp,
                        ExplorationArm::MarkovCacheOnly,
                        "markov_prewarm:predicted_app",
                        3,
                        cycle,
                    ) {
                        ArmDecision::Treatment { correlation, .. } => Some(correlation),
                        _ => None,
                    }
                })
                .expect("sampled treatment");
            let mut ledger = crate::engine::decision_ledger::DecisionLedger::new();
            let issued = c
                .issued_for_ledger_id(correlation.ledger_correlation_id())
                .unwrap();
            let mut episode = ingest_applied(
                &mut ledger,
                correlation,
                markov_treatment_meta(correlation),
                issued,
            );
            if conflict {
                episode.envelope.empirical_conflict = true;
            } else {
                episode.envelope.receipt.as_mut().unwrap().attribution =
                    Some(crate::engine::decision_ledger::ReceiptAttribution::Imported);
            }
            c.observe_resolved_episode(&episode);
            assert!(c
                .settle_from_observed_receipt(
                    correlation.ledger_correlation_id(),
                    episode.settled_cycle,
                    10,
                    &[],
                )
                .is_none());
            assert_eq!(c.metrics().pairs_censored, 1);
            assert_eq!(c.metrics().pairs_completed, 0);
            assert_eq!(c.metrics().arms_applied_no_revert, 0);
        }
    }

    #[test]
    fn qos_applied_without_revert_is_censored_not_credited() {
        let mut c = canary();
        c.arm_burst(32, 1);
        let mut treatment = None;
        for cycle in 1..400u64 {
            match offer_qos(&mut c, cycle) {
                ArmDecision::Treatment {
                    experiment_id,
                    correlation,
                } => {
                    treatment = Some((experiment_id, correlation));
                    break;
                }
                _ => continue,
            }
        }
        let (_id, correlation) = treatment.expect("qos treatment");
        assert!(c
            .settle_from_observed_receipt(
                correlation.ledger_correlation_id(),
                40,
                1,
                &[ExecutionDisposition::Applied],
            )
            .is_none());
        let m = c.metrics();
        assert_eq!(m.censored_revert_unobserved, 1);
        assert_eq!(m.arms_applied_reverted, 0);
        assert_eq!(m.arms_applied_no_revert, 0);
        assert_eq!(m.pairs_completed, 0);
        assert_eq!(m.abandoned_not_comparable, 0);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.canary_censored_revert_unobserved, 1);
    }

    #[test]
    fn blocked_failed_and_noop_each_have_their_own_censor_counter() {
        let cases = [
            ExecutionDisposition::Blocked,
            ExecutionDisposition::Failed,
            ExecutionDisposition::NoOp,
        ];
        for disposition in cases {
            let mut c = canary();
            c.arm_burst(8, 1);
            let mut treatment = None;
            for cycle in 1..200u64 {
                match c.offer(
                    ActuatorFamily::MarkovPrewarm,
                    ActionClass::MarkovPredictedApp,
                    ExplorationArm::MarkovCacheOnly,
                    "markov_prewarm:predicted_app@cache_only",
                    3,
                    cycle,
                ) {
                    ArmDecision::Treatment { correlation, .. } => {
                        treatment = Some(correlation);
                        break;
                    }
                    _ => continue,
                }
            }
            let correlation = treatment.expect("treatment");
            c.settle_from_observed_receipt(
                correlation.ledger_correlation_id(),
                9,
                0,
                &[disposition],
            );
            let m = c.metrics();
            match disposition {
                ExecutionDisposition::Blocked => assert_eq!(m.censored_blocked, 1),
                ExecutionDisposition::Failed => assert_eq!(m.censored_failed, 1),
                ExecutionDisposition::NoOp => assert_eq!(m.censored_noop, 1),
                _ => unreachable!(),
            }
            assert_eq!(m.pairs_completed, 0);
            assert_eq!(m.arms_applied_no_revert + m.arms_applied_reverted, 0);
        }
        let mut out = crate::engine::types::RuntimeMetrics::default();
        let mut c = canary();
        c.metrics.censored_blocked = 1;
        c.metrics.censored_failed = 2;
        c.metrics.censored_noop = 3;
        c.publish(&mut out);
        assert_eq!(out.canary_censored_blocked, 1);
        assert_eq!(out.canary_censored_failed, 2);
        assert_eq!(out.canary_censored_noop, 3);
    }

    #[test]
    fn missing_receipt_censors_and_does_not_fabricate_a_terminal() {
        let mut c = canary();
        c.arm_burst(8, 1);
        let mut treatment = None;
        for cycle in 1..200u64 {
            match c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                cycle,
            ) {
                ArmDecision::Treatment { correlation, .. } => {
                    treatment = Some(correlation);
                    break;
                }
                _ => continue,
            }
        }
        let correlation = treatment.expect("treatment");
        c.settle_from_observed_receipt(correlation.ledger_correlation_id(), 9, 0, &[]);
        let m = c.metrics();
        assert_eq!(m.censored_missing_receipt, 1);
        assert_eq!(m.arms_applied_no_revert + m.arms_applied_reverted, 0);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.canary_censored_missing_receipt, 1);
    }

    #[test]
    fn control_with_an_applied_receipt_is_censored_not_credited() {
        let mut c = canary();
        c.arm_burst(8, 1);
        let mut control = None;
        for cycle in 1..200u64 {
            match c.offer(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                3,
                cycle,
            ) {
                ArmDecision::WithholdAsControl { correlation, .. } => {
                    control = Some(correlation);
                    break;
                }
                _ => continue,
            }
        }
        let correlation = control.expect("control");
        c.settle_from_observed_receipt(
            correlation.ledger_correlation_id(),
            9,
            0,
            &[ExecutionDisposition::Applied],
        );
        let m = c.metrics();
        assert_eq!(m.censored_control_applied, 1);
        assert_eq!(m.arms_withheld, 0);
        assert_eq!(m.pairs_completed, 0);
        let mut out = crate::engine::types::RuntimeMetrics::default();
        c.publish(&mut out);
        assert_eq!(out.canary_censored_control_applied, 1);
    }

    #[test]
    fn a_censored_arm_does_not_complete_or_penalize_a_pair() {
        let mut c = canary();
        c.arm_burst(8, 1);
        let d = offer_until_sampled(&mut c, 10).expect("sampled");
        let (id, corr) = ids(&d);
        assert!(c
            .settle_from_observed_receipt(
                corr.ledger_correlation_id(),
                11,
                0,
                &[ExecutionDisposition::Blocked],
            )
            .is_none());
        assert_eq!(c.open_len(), 0);
        assert_eq!(c.metrics().pairs_completed, 0);
        assert_eq!(c.metrics().assembly_refused, 0);
        assert!(
            !c.censor(id, Some(true), CensorCause::Blocked),
            "already gone; censoring is not a second penalty"
        );
    }

    #[test]
    fn closed_journal_revocation_poison_sequential_verifier_exactly_once() {
        let mut canary = MicroCanary::new(778);
        let revoked = ExperimentId::new(778, 21).unwrap();
        let unrelated = ExperimentId::new(778, 22).unwrap();
        canary.closed_receipt_ids.push_back(revoked);
        canary.closed_receipt_ids.push_back(unrelated);
        assert!(canary.revoke_closed_pair_receipt(revoked));
        assert!(!canary.revoke_closed_pair_receipt(revoked));
        assert_eq!(canary.closed_receipt_ids.len(), 1);
        assert_eq!(canary.closed_receipt_ids.front(), Some(&unrelated));
        assert_eq!(canary.metrics().pairs_revoked, 1);
        let mut runtime = crate::engine::types::RuntimeMetrics::default();
        canary.publish(&mut runtime);
        assert_eq!(runtime.canary_pairs_revoked, 1);
        assert_eq!(
            canary.benefit_verifier.blocker(),
            Some("late-journal-revocation")
        );
    }
}
