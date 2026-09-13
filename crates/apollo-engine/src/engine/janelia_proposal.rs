//! `JaneliaShadowProposal` — what the circuit said, and everything needed to
//! find out later whether it was right.
//!
//! A reading on its own is a number. [`crate::engine::janelia_runtime`] stops
//! at that number deliberately: its interpretation stage may not know a
//! `DecisionId`, a clock or a dataset name, because knowing them would let
//! Apollo's vocabulary leak back into a stage that must only read the graph.
//! Everything that turns the number into a record therefore lives here.
//!
//! # Why provenance, and not just the number
//!
//! J4 has to decide whether a proposal may be scored against an outcome at
//! all. Every one of its fail-closed reasons is a question about provenance,
//! not about the reading:
//!
//! - *Did the world change under it?* — [`JaneliaShadowProposal::context_revision`]
//! - *Did the clock go backwards?* — [`JaneliaProvenance::event_timestamp`]
//! - *Which graph produced it?* — [`JaneliaProvenance::circuit_hash`]
//! - *Which build interpreted it?* — [`JaneliaProvenance::runtime_version`]
//!
//! A proposal that cannot answer those earns no credit. Recording them at the
//! moment of the reading is the only point at which they are knowable.
//!
//! # Authority
//!
//! [`JaneliaAuthority`] has exactly one variant. This is a type-level
//! guarantee rather than a convention or a runtime check: no code anywhere —
//! in this crate or outside it — can construct a proposal that claims more
//! than [`JaneliaAuthority::Shadow`], because no such value exists to
//! construct. Deserialisation cannot forge one either; a JSON authority of
//! anything but `"shadow"` fails to parse. Adding a second variant is not part
//! of this campaign, and doing so would silently retire this guarantee.
//!
//! ```compile_fail,E0599
//! use apollo_engine::engine::janelia_proposal::JaneliaAuthority;
//! let _ = JaneliaAuthority::Canary;
//! ```

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::DecisionId;
use crate::engine::janelia_opportunity::JaneliaOpportunity;
use crate::engine::janelia_runtime::{
    JaneliaInterpretation, JaneliaRecommendation, JaneliaStimulus,
};
use crate::engine::malecns_circuit::{CIRCUIT_SHA256, DATASET};
use crate::engine::telemetry_medallion::WorldStateDelta;
use crate::engine::types::RootAction;
use crate::engine::world_state::WorldIdentity;

/// How much authority a Janelia reading carries. Exactly one variant exists.
///
/// See the module docs: the single variant *is* the guarantee, and a second
/// one added "for future use" would end it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum JaneliaAuthority {
    /// Observes, records, and does nothing else. Nothing in `execute_actions`
    /// or `ActionAccumulator` may read a value carrying this.
    #[default]
    Shadow,
}

/// Which graph, which build, and when — recorded at the reading.
///
/// Fields are private and there is no public constructor: provenance is
/// something [`crate::engine::janelia_runtime::JaneliaRuntime`] stamps from
/// compiled constants and the caller's clock, never something a caller
/// asserts. A record that could claim a dataset it did not read would make
/// every later evaluation worthless.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct JaneliaProvenance {
    dataset: String,
    circuit_hash: String,
    load_timestamp: u64,
    event_timestamp: u64,
    runtime_version: String,
}

impl JaneliaProvenance {
    /// Stamp provenance for one reading. Both timestamps are readings of the
    /// **caller's** monotonic clock in milliseconds — the same clock
    /// `AssociativeSurvival::observe` already takes as `now` — so a proposal
    /// and an outcome measured in the same cycle are on one timescale.
    pub(crate) fn stamp(load_timestamp: u64, event_timestamp: u64) -> Self {
        Self {
            dataset: DATASET.to_string(),
            circuit_hash: CIRCUIT_SHA256.to_string(),
            load_timestamp,
            event_timestamp,
            runtime_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// The measured dataset the reading came from.
    pub fn dataset(&self) -> &str {
        &self.dataset
    }

    /// SHA-256 of the connectome asset that produced the reading.
    pub fn circuit_hash(&self) -> &str {
        &self.circuit_hash
    }

    /// When the runtime holding that graph was constructed.
    pub fn load_timestamp(&self) -> u64 {
        self.load_timestamp
    }

    /// When this particular reading was taken.
    pub fn event_timestamp(&self) -> u64 {
        self.event_timestamp
    }

    /// The build whose interpretation stage read the graph.
    pub fn runtime_version(&self) -> &str {
        &self.runtime_version
    }

    /// Whether every field was actually stamped, rather than left at a
    /// placeholder. Only [`Self::stamp`] constructs a provenance in
    /// production, and it always fills every field from a real constant or a
    /// real clock reading — so this exists for J4's fail-closed check at
    /// evaluation, guarding against a hand-edited or truncated disk record
    /// the way [`crate::engine::decision_ledger::ObservedOutcome::validate`]
    /// guards its own restored fields.
    pub fn is_complete(&self) -> bool {
        !self.dataset.is_empty()
            && !self.circuit_hash.is_empty()
            && !self.runtime_version.is_empty()
            && self.load_timestamp > 0
            && self.event_timestamp > 0
    }

    /// In-crate test construction of an incomplete record. `cfg(test)` and
    /// `pub(crate)` together, matching
    /// [`crate::engine::telemetry_medallion::TelemetryOutcomeSample::for_test`]:
    /// present for unit tests, absent from the daemon binary, invisible to an
    /// integration test or any other crate.
    #[cfg(test)]
    pub(crate) fn incomplete_for_test(event_timestamp: u64) -> Self {
        Self {
            dataset: String::new(),
            circuit_hash: CIRCUIT_SHA256.to_string(),
            load_timestamp: 1,
            event_timestamp,
            runtime_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// One shadow reading, bound to the decision it was made about.
///
/// Constructed only by [`crate::engine::janelia_runtime::JaneliaRuntime::propose`].
/// The fields are private for the same reason [`crate::engine::decision_ledger::ObservedOutcome`]'s
/// are: a favourable record that could be assembled by hand is not evidence of
/// anything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JaneliaShadowProposal {
    decision_id: DecisionId,
    opportunity_id: u64,
    recommendation: JaneliaRecommendation,
    confidence: f64,
    expected_effect: WorldStateDelta,
    context_revision: WorldIdentity,
    janelia_snapshot: [f32; crate::engine::janelia_runtime::STIMULUS_CHANNELS],
    provenance: JaneliaProvenance,
    authority: JaneliaAuthority,
}

impl JaneliaShadowProposal {
    /// Bind a reading to a decision. Crate-private so the only route to a
    /// proposal is through the runtime that actually read the graph.
    pub(crate) fn record(
        opportunity: &JaneliaOpportunity,
        decision_id: DecisionId,
        stimulus: &JaneliaStimulus,
        interpretation: &JaneliaInterpretation,
        provenance: JaneliaProvenance,
    ) -> Self {
        let mut janelia_snapshot = [0.0f32; crate::engine::janelia_runtime::STIMULUS_CHANNELS];
        janelia_snapshot.copy_from_slice(stimulus.channels());
        Self {
            decision_id,
            opportunity_id: fingerprint(opportunity.candidate(), opportunity.identity()),
            recommendation: interpretation.recommendation(),
            confidence: interpretation.confidence(),
            expected_effect: interpretation.expected_effect(),
            context_revision: opportunity.identity(),
            janelia_snapshot,
            provenance,
            authority: JaneliaAuthority::Shadow,
        }
    }

    /// The ledger decision this proposal is about.
    pub fn decision_id(&self) -> DecisionId {
        self.decision_id
    }

    /// A stable fingerprint of the candidate and world this reading was made
    /// about. Recomputable, never allocated — see [`fingerprint`].
    pub fn opportunity_id(&self) -> u64 {
        self.opportunity_id
    }

    /// Endorse or withhold, as the circuit expressed it.
    pub fn recommendation(&self) -> JaneliaRecommendation {
        self.recommendation
    }

    /// The circuit's own commitment in `0..=1`. Not a calibrated probability.
    /// J6 scores it as a Brier forecast against whether the recommendation
    /// agreed with Apollo; this field is still the graph's own displacement
    /// fraction, not a probability the circuit claimed.
    pub fn confidence(&self) -> f64 {
        self.confidence
    }

    /// The world change the reading predicts if the action is taken.
    pub fn expected_effect(&self) -> WorldStateDelta {
        self.expected_effect
    }

    /// The [`WorldIdentity`] the decision was made under. J4 refuses to
    /// evaluate a proposal whose world moved beneath it.
    pub fn context_revision(&self) -> WorldIdentity {
        self.context_revision
    }

    /// Exactly what the circuit was shown, channel for channel.
    pub fn janelia_snapshot(&self) -> &[f32] {
        &self.janelia_snapshot
    }

    /// Which graph, which build, and when.
    pub fn provenance(&self) -> &JaneliaProvenance {
        &self.provenance
    }

    /// When this proposal was formed, on the caller's monotonic clock.
    ///
    /// One stored reading, deliberately not a second field: the proposal is
    /// formed at the instant the circuit is read, so a separate clock here
    /// could only ever agree with [`JaneliaProvenance::event_timestamp`] or be
    /// wrong. J4 compares this against the outcome's clock, not against the
    /// provenance's.
    pub fn monotonic_timestamp(&self) -> u64 {
        self.provenance.event_timestamp
    }

    /// Always [`JaneliaAuthority::Shadow`] — there is no other value.
    pub fn authority(&self) -> JaneliaAuthority {
        self.authority
    }

    /// In-crate test construction, bypassing the runtime's four stages.
    /// J4's fail-closed tests correlate a proposal with an outcome; they do
    /// not need to re-derive one from a stimulus, so this builds one
    /// directly from the fields evaluation actually reads. `cfg(test)` +
    /// `pub(crate)`, same convention as [`JaneliaProvenance::incomplete_for_test`].
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_test(
        decision_id: DecisionId,
        recommendation: JaneliaRecommendation,
        confidence: f64,
        expected_effect: WorldStateDelta,
        context_revision: WorldIdentity,
        provenance: JaneliaProvenance,
    ) -> Self {
        Self {
            decision_id,
            opportunity_id: 0,
            recommendation,
            confidence,
            expected_effect,
            context_revision,
            janelia_snapshot: [0.0; crate::engine::janelia_runtime::STIMULUS_CHANNELS],
            provenance,
            authority: JaneliaAuthority::Shadow,
        }
    }
}

/// FNV-1a over the candidate's identity and the world it was decided in.
///
/// Two in-scope candidates in one cycle get different fingerprints (different
/// pids), and the same candidate in a later cycle gets a different one (the
/// identity's revision moved). It is derived rather than allocated so it needs
/// no counter, no lock and no persistence, and so a restored proposal's
/// fingerprint still means what it meant when it was written. FNV-1a is the
/// convention already used for this in `gpu_imagination.rs` and
/// `data_medallion.rs`; `DefaultHasher` is not, because its output is not
/// stable across toolchains and this value is persisted.
fn fingerprint(candidate: &RootAction, identity: WorldIdentity) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };

    mix(candidate.action_class().as_bytes());
    let pid = candidate.identity_fields().map_or(0, |fields| fields.0);
    mix(&pid.to_le_bytes());

    for value in [
        identity.daemon_epoch,
        identity.revision,
        identity.workload_id,
        identity.capability_revision,
        identity.session_revision,
    ] {
        mix(&value.to_le_bytes());
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;

    fn freeze(pid: u32) -> RootAction {
        RootAction::freeze(pid, "candidate", "r", DecisionReason::PressureContext)
    }

    fn identity() -> WorldIdentity {
        WorldIdentity {
            daemon_epoch: 3,
            revision: 11,
            workload_id: 2,
            capability_revision: 1,
            session_revision: 4,
            ..WorldIdentity::default()
        }
    }

    /// The fingerprint has to separate the things J5 counts separately: two
    /// candidates in one cycle, and the same candidate across cycles.
    #[test]
    fn the_fingerprint_separates_candidates_and_cycles() {
        let base = fingerprint(&freeze(41), identity());
        assert_eq!(
            base,
            fingerprint(&freeze(41), identity()),
            "the same candidate in the same world must fingerprint identically"
        );
        assert_ne!(
            base,
            fingerprint(&freeze(42), identity()),
            "a different pid is a different opportunity"
        );
        assert_ne!(
            base,
            fingerprint(
                &freeze(41),
                WorldIdentity {
                    revision: 12,
                    ..identity()
                }
            ),
            "a moved world revision is a different opportunity"
        );
        assert_ne!(
            base,
            fingerprint(
                &RootAction::throttle(41, "candidate", true, "r", DecisionReason::PressureContext),
                identity()
            ),
            "a different action class on the same pid is a different opportunity"
        );
    }

    /// Serialised provenance must round-trip, and an authority level that does
    /// not exist must not deserialise into one that does.
    #[test]
    fn an_authority_level_that_does_not_exist_cannot_be_deserialised() {
        let json = serde_json::to_string(&JaneliaAuthority::Shadow).expect("authority serialises");
        assert_eq!(json, "\"shadow\"");
        assert!(
            serde_json::from_str::<JaneliaAuthority>("\"execute\"").is_err(),
            "no authority level beyond Shadow may be constructed, even from disk"
        );
    }
}
