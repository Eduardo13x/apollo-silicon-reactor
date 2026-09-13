//! `JaneliaRuntime` — four stages, each fluent in exactly one vocabulary.
//!
//! The whole point of this module is the seam between Apollo's semantics and
//! the measured *MaleCNS* connectome. Biological provenance and Apollo's
//! interpretation of it must never mix, so the path from an opportunity to a
//! reading is split into four separately-named, separately-callable pieces:
//!
//! | Stage | Item | Speaks |
//! | --- | --- | --- |
//! | 1. Apollo's semantic state | [`JaneliaOpportunity`] (unchanged, J1) | Apollo only |
//! | 2. Adaptation | [`adapt`] → [`JaneliaStimulus`] | **both**, and nothing else does |
//! | 3. Real connectome | [`excite`] → [`JaneliaResponse`] | the graph only |
//! | 4. Interpretation | [`interpret`] → [`JaneliaInterpretation`] | the readout only |
//!
//! The separation is enforced by the signatures, not by convention:
//!
//! - [`excite`] takes a [`JaneliaStimulus`] and nothing else. It cannot see
//!   pressure, thrashing, a pid or an action class; it forwards raw channels to
//!   [`malecns_circuit::encode`] unchanged, with the real weights over the real
//!   graph.
//! - [`interpret`] takes circuit responses and nothing else. It has no access
//!   to the opportunity, so it *cannot* silently absorb Apollo semantics the
//!   connectome never received — anything Apollo-shaped in its output got there
//!   through the 33,596 measured edges or not at all.
//!
//! [`adapt`] is the one place that knows both vocabularies. It is the explicit
//! interface the design calls for; there is no shim hidden anywhere else.
//!
//! # What this runtime does *not* do
//!
//! It does not replace [`crate::engine::associative_survival`]. That module
//! still owns the *learned* readout over the same graph, and this one reuses
//! its winner-take-all population ([`associative_survival::winners`]) rather
//! than growing a second one. It does not train, persist, or act: nothing here
//! is reachable from `execute_actions` or `ActionAccumulator`, and that zero is
//! a guardrail, not an oversight.

use serde::{Deserialize, Serialize};

use crate::engine::associative_survival::{self, ACTIVE};
use crate::engine::decision_ledger::DecisionId;
use crate::engine::janelia_opportunity::JaneliaOpportunity;
use crate::engine::janelia_proposal::{JaneliaProvenance, JaneliaShadowProposal};
use crate::engine::malecns_circuit::{self, MBON_COUNT};
use crate::engine::telemetry_medallion::WorldStateDelta;
use crate::engine::types::RootAction;

// ── Stage 2: adaptation ─────────────────────────────────────────────────────

/// Number of raw input channels handed to the circuit.
pub const STIMULUS_CHANNELS: usize = 10;

/// Index of the channel carrying which action class is under consideration.
/// Named because [`JaneliaStimulus::without_action`] has to reach it; the
/// meaning of every other index lives in [`adapt`] and nowhere else.
const ACTION_CHANNEL: usize = STIMULUS_CHANNELS - 1;

/// The circuit's raw input vector. Deliberately opaque: a channel has an index
/// and a number, and past this type nothing knows what any of them meant.
///
/// Constructible only by [`adapt`], so a stimulus can never be assembled by
/// hand to steer a reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JaneliaStimulus([f32; STIMULUS_CHANNELS]);

impl JaneliaStimulus {
    /// The raw channels, in the fixed order [`adapt`] writes them.
    pub fn channels(&self) -> &[f32] {
        &self.0
    }

    /// The same stimulus with the action channel silenced — the counterfactual
    /// "this context, with no action under consideration".
    ///
    /// `0.0` is the circuit's own neutral: [`malecns_circuit::encode`] expands
    /// each channel into a balanced ON/OFF projection-neuron pair, so a zero
    /// contributes an even 0.5/0.5 rather than a guessed value.
    pub fn without_action(mut self) -> Self {
        self.0[ACTION_CHANNEL] = 0.0;
        self
    }
}

/// **Stage 2.** Map Apollo's semantic state onto the circuit's raw channels.
///
/// This is the only function in the campaign that names an `ActionContext`
/// field and a circuit channel in the same breath. Two rules govern it:
///
/// - **Scale is borrowed, never invented.** `thrashing_score` is divided by
///   `50_000.0` and `wss_mb` by `1024.0` because that is exactly how
///   [`WorldStateDelta::between`] and `swap_gb` already express those two
///   quantities. `encode` bounds each channel by `x / (1 + |x|)`, which is
///   scale-sensitive, so feeding a raw 45,000 would saturate the channel and
///   erase every distinction inside it.
/// - **Absence is neutral, not zero-the-value.** An unpublished optional signal
///   becomes `0.0`, which the ON/OFF expansion turns into a balanced pair —
///   the channel contributes nothing instead of asserting a low reading.
///
/// Non-finite semantics are *not* repaired here. They flow through and
/// [`malecns_circuit::encode`] rejects them, so the runtime fails closed with
/// no reading rather than interpreting a clamped substitute.
pub fn adapt(opportunity: &JaneliaOpportunity) -> JaneliaStimulus {
    let context = opportunity.context();
    JaneliaStimulus([
        context.pressure as f32,
        context.swap_gb as f32,
        (context.thrashing_score / 50_000.0) as f32,
        context.p_oom_30s.unwrap_or(0.0) as f32,
        context.p_jank_60s.unwrap_or(0.0) as f32,
        context.hot_page_fraction.unwrap_or(0.0) as f32,
        (context.wss_mb.unwrap_or(0.0) / 1024.0) as f32,
        context.learned_yield.unwrap_or(0.0) as f32,
        context.imagined_margin.unwrap_or(0.0) as f32,
        // The action class, as an opposing polarity rather than a label: the
        // two classes in Janelia's scope are the only values this can take.
        if matches!(opportunity.candidate(), RootAction::FreezeProcess { .. }) {
            1.0
        } else {
            -1.0
        },
    ])
}

// ── Stage 3: the real connectome ────────────────────────────────────────────

/// The circuit's readout: one activation per MBON cell of the measured
/// *MaleCNS v1.0* right ALPN→KC→MBON pathway.
///
/// Constructible only by [`excite`] — a response is something the graph
/// produced, never something a caller asserted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JaneliaResponse([f32; MBON_COUNT]);

impl JaneliaResponse {
    /// The raw MBON activations.
    pub fn cells(&self) -> &[f32; MBON_COUNT] {
        &self.0
    }
}

/// **Stage 3.** Run the stimulus through the measured graph.
///
/// An unchanged call into [`malecns_circuit::encode`] — real weights, real
/// topology, no Apollo-specific knowledge on either side of it. `None` when the
/// asset failed to load or a channel is non-finite; there is no fallback
/// topology and no defaulted response.
pub fn excite(stimulus: &JaneliaStimulus) -> Option<JaneliaResponse> {
    malecns_circuit::encode(stimulus.channels()).map(JaneliaResponse)
}

// ── Stage 4: interpretation ─────────────────────────────────────────────────

/// What the readout expresses about the action it was shown.
///
/// Deliberately *not* a `RootAction` class. Naming a class would mean reading
/// it back off the opportunity, and the interpretation stage cannot see the
/// opportunity — that is the separation this module exists to enforce. Every
/// opportunity in Janelia's scope is an intervention Apollo already chose, so
/// endorse-or-withhold is the axis on which the two are comparable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum JaneliaRecommendation {
    /// Considering the action re-patterned the readout: the circuit expresses
    /// an association between this context and this action.
    Intervene,
    /// The readout population is unchanged by the action. The circuit expresses
    /// nothing about it, so nothing is endorsed.
    Hold,
}

/// Stage 4's output, and the whole runtime's. Constructible only by
/// [`interpret`]: a favourable reading cannot be assembled by hand.
///
/// J3 wraps this — unchanged — in `JaneliaShadowProposal` alongside provenance,
/// timestamps and the ledger's `DecisionId`. Those belong to the proposal, not
/// to the reading, and none of them exist yet at this stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JaneliaInterpretation {
    recommendation: JaneliaRecommendation,
    confidence: f64,
    expected_effect: WorldStateDelta,
}

impl JaneliaInterpretation {
    /// Endorse or withhold.
    pub fn recommendation(&self) -> JaneliaRecommendation {
        self.recommendation
    }

    /// How much of the readout population the action moved, in `0..=1`.
    ///
    /// This is a measure of the circuit's own commitment, **not** a calibrated
    /// probability, and nothing may treat it as one. J6 scores it as a Brier
    /// forecast against whether the recommendation agreed with Apollo, and
    /// scores the predicted pressure delta against the realised
    /// `ObservedOutcome` for the same decision; this number still only says
    /// how strongly the graph distinguished the case.
    pub fn confidence(&self) -> f64 {
        self.confidence
    }

    /// The world change the readout predicts if the action is taken.
    pub fn expected_effect(&self) -> WorldStateDelta {
        self.expected_effect
    }
}

/// **Stage 4.** Read the circuit, and only the circuit.
///
/// `response` is the graph's answer for the full stimulus; `reference` is its
/// answer for the same stimulus with the action channel silenced. Both are
/// circuit outputs, so this function never touches Apollo's vocabulary. Two
/// contrasts come out of that pair:
///
/// - **Which cells won.** The [`ACTIVE`]-cell winner-take-all population
///   ([`associative_survival::winners`], the same readout the learned forecaster
///   uses). If considering the action leaves the winning population identical,
///   the circuit has expressed nothing about it — [`JaneliaRecommendation::Hold`],
///   on an identity test rather than a tuned threshold. Any displacement is
///   [`JaneliaRecommendation::Intervene`], and the fraction displaced is the
///   confidence.
/// - **How much they fired.** The normalised difference in total readout
///   activity, in `-1..=1`. The neutral stimulus drives this population to
///   exactly zero, so total activity measures how far a context sits from
///   carrying no information at all.
///
/// ponytail: the effect is a single scalar applied to `pressure` alone. The
/// graph produces one contrast; spreading it across the other seven dimensions
/// of [`WorldStateDelta`] would be inventing structure it never expressed.
/// J6 scores this pressure prediction against the realised window; a wider
/// mapping waits on that measurement, it is not assumed here.
pub fn interpret(response: &JaneliaResponse, reference: &JaneliaResponse) -> JaneliaInterpretation {
    let displaced = {
        let with = associative_survival::winners(&response.0);
        let without = associative_survival::winners(&reference.0);
        with.iter().filter(|cell| !without.contains(cell)).count()
    };
    let confidence = displaced as f64 / ACTIVE as f64;
    let recommendation = if displaced == 0 {
        JaneliaRecommendation::Hold
    } else {
        JaneliaRecommendation::Intervene
    };

    let total: f64 = response.0.iter().map(|cell| f64::from(*cell)).sum();
    let base: f64 = reference.0.iter().map(|cell| f64::from(*cell)).sum();
    let contrast = if total + base > 0.0 {
        (total - base) / (total + base)
    } else {
        0.0
    };
    let expected_effect = match recommendation {
        JaneliaRecommendation::Hold => WorldStateDelta::default(),
        // A driven readout predicts relief, so the sign is negative: lower
        // pressure is the improvement direction for this dimension.
        JaneliaRecommendation::Intervene => WorldStateDelta {
            pressure: -contrast.clamp(0.0, 1.0),
            ..WorldStateDelta::default()
        },
    };

    JaneliaInterpretation {
        recommendation,
        confidence,
        expected_effect,
    }
}

// ── The runtime tying the four together ─────────────────────────────────────

/// Composes the four stages. Two public entry points and no authority: a
/// reading ([`Self::evaluate`]), and that same reading bound to a decision and
/// stamped with provenance ([`Self::propose`]).
#[derive(Debug, Clone, Copy)]
pub struct JaneliaRuntime {
    /// Whether the measured asset loaded. Checked before any work so a missing
    /// connectome costs nothing and, more importantly, can never be mistaken
    /// for a reading of zero.
    connectome_available: bool,
    /// When this runtime — and so the graph behind it — was constructed, on
    /// the caller's monotonic clock. Stamped once, into every proposal.
    load_timestamp: u64,
}

impl JaneliaRuntime {
    /// Loading the measured graph is idempotent (a `OnceLock`). Doing it here
    /// means this runtime does not depend on an `AssociativeSurvival` having
    /// been constructed first to make the connectome available.
    ///
    /// `loaded_at_ms` is a reading of the caller's monotonic clock in
    /// milliseconds — the same clock `AssociativeSurvival::observe` already
    /// takes as `now`, and the same one [`Self::propose`] expects. There is
    /// deliberately no `Default`: a runtime that defaulted its load timestamp
    /// to zero would put a lie in the provenance of every proposal it made.
    pub fn new(loaded_at_ms: u64) -> Self {
        Self {
            connectome_available: malecns_circuit::initialize(),
            load_timestamp: loaded_at_ms,
        }
    }

    /// Stage 1 in, stage 4 out.
    ///
    /// `None` is a real answer and the only fail-closed one: the graph is
    /// missing, or the opportunity's semantics could not be expressed as finite
    /// channels. Nothing downstream ever receives a substituted reading.
    pub fn evaluate(&mut self, opportunity: &JaneliaOpportunity) -> Option<JaneliaInterpretation> {
        self.read(opportunity)
            .map(|(_stimulus, interpretation)| interpretation)
    }

    /// The same reading, bound to the decision it was made about and stamped
    /// with provenance — the record the ledger stores.
    ///
    /// This is where the campaign's vocabularies meet and stop: `decision_id`
    /// comes from the ledger, `now_ms` from the caller's clock, the dataset and
    /// hash from compiled constants, and the reading from the graph. None of
    /// them reach [`interpret`], which still sees nothing but MBON activations.
    ///
    /// `None` whenever [`Self::evaluate`] is `None`. A proposal is never
    /// manufactured around a missing reading.
    pub fn propose(
        &mut self,
        opportunity: &JaneliaOpportunity,
        decision_id: DecisionId,
        now_ms: u64,
    ) -> Option<JaneliaShadowProposal> {
        let (stimulus, interpretation) = self.read(opportunity)?;
        Some(JaneliaShadowProposal::record(
            opportunity,
            decision_id,
            &stimulus,
            &interpretation,
            JaneliaProvenance::stamp(self.load_timestamp, now_ms),
        ))
    }

    /// The four stages, returning what the circuit was shown alongside what it
    /// said. Private because the pair only exists to let [`Self::propose`]
    /// record the stimulus without adapting it twice.
    fn read(
        &self,
        opportunity: &JaneliaOpportunity,
    ) -> Option<(JaneliaStimulus, JaneliaInterpretation)> {
        if !self.connectome_available {
            return None;
        }
        let stimulus = adapt(opportunity);
        let response = excite(&stimulus)?;
        let reference = excite(&stimulus.without_action())?;
        Some((stimulus, interpret(&response, &reference)))
    }
}
