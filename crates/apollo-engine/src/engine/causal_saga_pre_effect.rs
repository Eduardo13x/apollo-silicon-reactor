//! Pre-effect producer from original typed cognitive inputs. No execution.
use super::action_types::RootAction;
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaStage};
use super::causal_saga_consumption::ConsumeError;
use super::causal_saga_learning::{
    advance_verified_commitment, provision, TrustedAnchorProvisioning,
};
use super::cognitive_contract::{ActionNomination, CognitiveDecisionContext};
use super::cognitive_model::{MaterializationDisposition, MaterializationOutcome};
use super::proof_chain::sha256;
use super::unified_cognitive_heads::UnifiedPlan;
use super::world_state::WorldStateSnapshot;
use std::path::Path;

pub struct OriginalPreEffect<'a> {
    pub observation: &'a WorldStateSnapshot,
    pub nomination: &'a ActionNomination,
    pub plan: &'a UnifiedPlan,
    pub materialization: &'a MaterializationOutcome,
    pub context: &'a CognitiveDecisionContext,
    pub action: &'a RootAction,
}

/// Independent retained-input authority must verify the actual original
/// observation, nomination, plan and projection, not reconstructed summaries.
/// Returns evidence commitments in stage order, or None on any mismatch.
pub trait OriginalPreEffectVerifier {
    fn verify_originals(&self, inputs: &OriginalPreEffect<'_>) -> Option<[Digest; 4]>;
}

/// Retained inputs from the live publisher and planner, separate from the
/// projection being checked. Replays the deterministic projection.
pub struct RetainedInputVerifier<'a> {
    pub observation: &'a WorldStateSnapshot,
    pub nominations: &'a [ActionNomination],
    pub plan: &'a UnifiedPlan,
}

impl OriginalPreEffectVerifier for RetainedInputVerifier<'_> {
    fn verify_originals(&self, inputs: &OriginalPreEffect<'_>) -> Option<[Digest; 4]> {
        let proposal = inputs.materialization.proposal_id;
        let nomination = self.nominations.get(proposal.sequence as usize)?;
        if self.observation != inputs.observation
            || nomination != inputs.nomination
            || self.plan != inputs.plan
            || !super::causal_saga_plan_verifier::verifies(self.nominations, self.plan)
        {
            return None;
        }
        let replay = super::cognitive_model::CognitiveCore::materialize_unified_report(self.plan);
        let outcome = replay
            .outcomes
            .get(inputs.materialization.decision_index as usize)?;
        if outcome != inputs.materialization || !replay.reconciles(self.plan.decisions.len()) {
            return None;
        }
        let mut actions = replay
            .actions
            .iter()
            .zip(&replay.action_proposals)
            .filter(|(_, id)| **id == proposal);
        let (action, _) = actions.next()?;
        if actions.next().is_some() || action.canonical_bytes() != inputs.action.canonical_bytes() {
            return None;
        }
        let decision = self.plan.decisions.get(outcome.decision_index as usize)?;
        let observation = digest(b"apollo-retained-observation-v1", self.observation)?;
        let nomination = digest(b"apollo-retained-nomination-v2", &(proposal, nomination))?;
        let decision = digest(
            b"apollo-retained-decision-v2",
            &(
                inputs.context,
                // Commits every terminal, recommendation, rejected candidate,
                // budget, support origin, floor statistic, and planned action:
                // selecting just one winning decision is insufficient.
                self.plan,
                decision,
            ),
        )?;
        let materialization = digest(
            b"apollo-retained-projection-v2",
            &(
                proposal,
                outcome,
                sha256(&action.canonical_bytes()),
                action.canonical_bytes(),
            ),
        )?;
        Some([observation, nomination, decision, materialization])
    }
}

fn digest<T: serde::Serialize>(domain: &[u8], value: &T) -> Option<Digest> {
    // A full typed APCB frame replaces historical JSON in the actual
    // pre-effect producer, not an audit-only certificate attached afterward.
    // Domain v2 explicitly segregates old JSON-derived saga identities.
    let bytes = super::canonical_binary::encode(value).ok()?;
    super::canonical_binary::verify_original(value, &bytes).ok()?;
    let mut payload = b"apollo-pre-effect-digest-binary-v2\0".to_vec();
    payload.extend_from_slice(&(domain.len() as u32).to_be_bytes());
    payload.extend_from_slice(domain);
    payload.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    payload.extend_from_slice(&bytes);
    Some(sha256(&payload))
}

/// Shared versioned identity contract for producer and dispatcher.
pub fn proposal_saga_identity(proposal: &super::cognitive_contract::ProposalId) -> Option<Digest> {
    digest(b"apollo-pre-effect-identity-v1", proposal)
}

/// All structural and independent verification occurs before provisioning.
/// Partial publication on CAS failure is not authorization to execute.
pub fn produce_pre_effect<S: TrustedAnchorProvisioning>(
    directory: &Path,
    store: &S,
    inputs: OriginalPreEffect<'_>,
    verifier: &impl OriginalPreEffectVerifier,
    key: &Digest,
) -> Result<AuthenticatedAnchor, ConsumeError<S::Error>> {
    let m = inputs.materialization;
    let n = inputs.nomination;
    let c = inputs.context;
    let plan = inputs.plan;
    let d = plan
        .decisions
        .get(m.decision_index as usize)
        .ok_or(ConsumeError::InvalidIntent)?;
    if inputs.observation.identity != plan.identity.world
        || n.identity != plan.identity
        || c.identity != plan.identity
        || m.proposal_id.identity != plan.identity
        || d.proposal_id != m.proposal_id
        || c.proposal_id() != Some(m.proposal_id)
        || n.intent != d.intent
        || n.source != d.source
        || n.expected != d.expected
        || m.intent != d.intent
        || c.intent != d.intent
        || c.expected != d.expected
        || c.support != d.support
        || m.input_revision != plan.identity.world.revision
        || m.disposition != MaterializationDisposition::Materialized
        || c.materialization_id() != Some(m.materialization_id)
        || !d.certificate().permits_projection(d, plan.identity)
        || !super::causal_saga_decision_verifier::verifies_apply(d, plan.identity)
        || !c.verifies_materialized_action(inputs.action)
        || c.execution_id().is_some()
    {
        return Err(ConsumeError::InvalidIntent);
    }
    let evidence = verifier
        .verify_originals(&inputs)
        .ok_or(ConsumeError::InvalidIntent)?;
    if evidence.iter().any(|e| *e == [0; 32]) {
        return Err(ConsumeError::InvalidIntent);
    }
    let identity = proposal_saga_identity(&m.proposal_id).ok_or(ConsumeError::InvalidIntent)?;
    let observation =
        digest(b"apollo-observation-v1", inputs.observation).ok_or(ConsumeError::InvalidIntent)?;
    // Independent evidence binds full original nomination and decision; the
    // stage outputs additionally bind their exact shared typed identity/intent.
    let proposal = digest(
        b"apollo-proposal-v1",
        &(m.proposal_id, &n.intent, &n.expected),
    )
    .ok_or(ConsumeError::InvalidIntent)?;
    let decision = digest(b"apollo-decision-v1", c).ok_or(ConsumeError::InvalidIntent)?;
    let action = sha256(&inputs.action.canonical_bytes());
    let mut anchor = provision(
        directory,
        store,
        identity,
        observation,
        observation,
        evidence[0],
        key,
    )?;
    for (stage, output, proof) in [
        (SagaStage::Proposed, proposal, evidence[1]),
        (SagaStage::Decided, decision, evidence[2]),
        (SagaStage::Materialized, action, evidence[3]),
    ] {
        anchor = advance_verified_commitment(directory, store, &anchor, stage, output, proof, key)?;
    }
    Ok(anchor)
}

const RETAINED_PRE_EFFECT_DOMAIN: &str = "apollo-retained-pre-effect-v1";
const RETAINED_PRE_EFFECT_SUFFIX: &str = ".pre.apcb";
const MAX_RETAINED_NOMINATIONS: usize = super::unified_cognitive_heads::MAX_ACTION_NOMINATIONS;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RetainedPreEffectFrame {
    domain: String,
    identity: Digest,
    observation: WorldStateSnapshot,
    nominations: Vec<ActionNomination>,
    plan: UnifiedPlan,
    context: CognitiveDecisionContext,
    action: RootAction,
    proposal: super::cognitive_contract::ProposalId,
    decision_index: u32,
}

fn retained_directory_ok(directory: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe retained pre-effect directory",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe retained pre-effect directory",
            ));
        }
    }
    Ok(())
}

fn retained_pre_effect_path(directory: &Path, identity: &Digest) -> std::path::PathBuf {
    directory.join(format!(
        "{}{RETAINED_PRE_EFFECT_SUFFIX}",
        super::proof_chain::hex_digest(identity)
    ))
}

/// Persist the original observation, nominations, plan, context and action
/// used by pre-effect verification. HMAC authenticates the local APCB frame.
/// It is not rollback-resistant external authority and not a production proof.
pub fn persist_retained_pre_effect(
    directory: &Path,
    observation: &WorldStateSnapshot,
    nominations: &[ActionNomination],
    plan: &UnifiedPlan,
    context: &CognitiveDecisionContext,
    action: &RootAction,
    materialization: &MaterializationOutcome,
    key: &Digest,
) -> std::io::Result<()> {
    retained_directory_ok(directory)?;
    if nominations.len() > MAX_RETAINED_NOMINATIONS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "retained nomination capacity exceeded",
        ));
    }
    let identity = proposal_saga_identity(&materialization.proposal_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained pre-effect identity rejected",
        )
    })?;
    let frame = RetainedPreEffectFrame {
        domain: RETAINED_PRE_EFFECT_DOMAIN.to_string(),
        identity,
        observation: observation.clone(),
        nominations: nominations.to_vec(),
        plan: plan.clone(),
        context: context.clone(),
        action: action.clone(),
        proposal: materialization.proposal_id,
        decision_index: materialization.decision_index,
    };
    let body = super::canonical_binary::encode(&frame)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    match super::canonical_binary_decode::decode::<RetainedPreEffectFrame>(&body) {
        Ok(decoded)
            if decoded.domain == RETAINED_PRE_EFFECT_DOMAIN && decoded.identity == identity =>
        {
            ()
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained pre-effect domain rejected",
            ));
        }
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
    let mut bytes = body.clone();
    bytes.extend_from_slice(&super::causal_saga::hmac(key, &body));
    let target = retained_pre_effect_path(directory, &identity);
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    use std::io::Write;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|error| error.error)?;
    std::fs::File::open(directory)?.sync_all()
}

fn load_retained_pre_effect(path: &Path, key: &Digest) -> std::io::Result<RetainedPreEffectFrame> {
    let bytes = std::fs::read(path)?;
    if bytes.first() == Some(&b'{') || bytes.len() < 32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "historic JSON pre-effect originals are not saga authority",
        ));
    }
    let (body, tag) = bytes.split_at(bytes.len() - 32);
    if super::causal_saga::hmac(key, body).as_slice() != tag {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained pre-effect authentication failed",
        ));
    }
    let frame = super::canonical_binary_decode::decode::<RetainedPreEffectFrame>(body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if frame.domain != RETAINED_PRE_EFFECT_DOMAIN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unknown retained pre-effect domain",
        ));
    }
    Ok(frame)
}

/// Independently replay retained originals. Success is local reasoning replay,
/// not a demonstrated production observation/effect/learning trace.
pub fn verify_retained_pre_effect_file(path: &Path, key: &Digest) -> std::io::Result<()> {
    let frame = load_retained_pre_effect(path, key)?;
    let expected = proposal_saga_identity(&frame.proposal).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained pre-effect identity rejected",
        )
    })?;
    if frame.identity != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained pre-effect identity mismatch",
        ));
    }
    let replay = super::cognitive_model::CognitiveCore::materialize_unified_report(&frame.plan);
    let materialization = replay
        .outcomes
        .get(frame.decision_index as usize)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained projection replay missing",
            )
        })?;
    if materialization.proposal_id != frame.proposal {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained projection identity mismatch",
        ));
    }
    let nomination = frame
        .nominations
        .get(frame.proposal.sequence as usize)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained nomination missing",
            )
        })?;
    let originals = RetainedInputVerifier {
        observation: &frame.observation,
        nominations: &frame.nominations,
        plan: &frame.plan,
    };
    let tuple = OriginalPreEffect {
        observation: &frame.observation,
        nomination,
        plan: &frame.plan,
        materialization,
        context: &frame.context,
        action: &frame.action,
    };
    if originals.verify_originals(&tuple).is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained pre-effect originals failed independent replay",
        ));
    }
    Ok(())
}

pub fn classify_retained_pre_effects(directory: &Path, key: &Digest) -> String {
    if retained_directory_ok(directory).is_err() {
        return "invalid:retained-pre-effect-directory".to_owned();
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return "invalid:retained-pre-effect-directory".to_owned(),
    };
    let mut seen = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !name.ends_with(RETAINED_PRE_EFFECT_SUFFIX) {
            continue;
        }
        seen = seen.saturating_add(1);
        if verify_retained_pre_effect_file(&path, key).is_err() {
            return format!("invalid:retained-pre-effect-replay-failed:{name}");
        }
    }
    if seen == 0 {
        "not-demonstrable:retained-pre-effect-originals-missing".to_owned()
    } else {
        "verified:retained-pre-effect-originals-independent-replay-ok".to_owned()
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::engine::{
        capability_graph::CapabilityGraph,
        causal_saga_consumption::AnchorCas,
        cognitive_contract::{
            BoundedProbability, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale,
            NominationSource, OutcomeDirection, ProcessIntent, SignalFamily, UnifiedIntent,
        },
        cognitive_model::CognitiveCore,
        rsi::GenerationId,
        telemetry_medallion::{ActuatorObjective, EvidenceTier},
        unified_cognitive_heads::{HeadFactors, UnifiedHeads},
        unified_cognitive_state::{RegionInput, UnifiedState, UnifiedStateInputs},
        world_state::{FeatureStore, WorldIdentity},
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct InMemoryAuthority(Mutex<Option<AuthenticatedAnchor>>);
    impl AnchorCas for InMemoryAuthority {
        type Error = ();
        fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, ()> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .filter(|anchor| &anchor.identity == identity))
        }
        fn compare_exchange(
            &self,
            previous: &AuthenticatedAnchor,
            next: &AuthenticatedAnchor,
        ) -> Result<bool, ()> {
            let mut state = self.0.lock().unwrap();
            if state.as_ref() != Some(previous) {
                return Ok(false);
            }
            *state = Some(*next);
            Ok(true)
        }
    }
    impl TrustedAnchorProvisioning for InMemoryAuthority {
        fn insert_if_absent(&self, anchor: &AuthenticatedAnchor) -> Result<bool, ()> {
            let mut state = self.0.lock().unwrap();
            if state.is_some() {
                return Ok(false);
            }
            *state = Some(*anchor);
            Ok(true)
        }
    }

    #[test]
    fn real_plan_nomination_and_projection_cas_consumes_exact_originals() {
        let world = WorldIdentity {
            daemon_epoch: 11,
            revision: 12,
            workload_id: 13,
            capability_revision: 14,
            thermal_revision: 15,
            process_revision: 16,
            session_revision: 17,
            kill_switch: false,
            sleeping: false,
        };
        let identity = CognitiveIdentity::try_new(world, GenerationId(1)).unwrap();
        let observation = WorldStateSnapshot::new(
            world,
            12,
            FeatureStore::try_new(12, vec![0.5, 0.25]).unwrap(),
        )
        .unwrap();
        let capabilities = CapabilityGraph::try_new(14, "controlled", vec![]).unwrap();
        let state = UnifiedState::encode(
            &observation,
            &capabilities,
            UnifiedStateInputs {
                generation: identity.generation,
                scheduling: RegionInput::fresh(vec![0.9]),
                visual: RegionInput::fresh(vec![0.9]),
                ..UnifiedStateInputs::default()
            },
        )
        .unwrap();
        let target = CognitiveProcessTarget::try_new(42, "controlled".into(), 100, 5).unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target,
            rationale: IntentRationale {
                reason: "controlled-input".into(),
                decision_reason: crate::engine::audit_types::DecisionReason::CausalInference,
            },
        });
        let expected = ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 3,
        };
        let nomination = ActionNomination::try_new_scored(
            identity,
            NominationSource::NativeTargeting,
            EvidenceOrigin {
                episode: 18,
                signal_family: SignalFamily::Causal,
                producer: ExpertId::Native,
                correlation_group: 19,
            },
            intent,
            expected,
            BoundedProbability::try_new(0.98).unwrap(),
            BoundedProbability::try_new(0.98).unwrap(),
            BoundedProbability::try_new(0.01).unwrap(),
            EvidenceTier::Gold,
        )
        .unwrap();
        let heads = UnifiedHeads::new();
        let plan = heads.plan_with_nomination_authorities(
            &state,
            HeadFactors::empty(),
            vec![nomination.clone()],
            &[BoundedProbability::try_new(1.0).unwrap()],
        );
        assert_eq!(
            plan.decisions.len(),
            1,
            "controlled nomination must be Apply"
        );
        assert!(super::super::causal_saga_plan_verifier::verifies(
            &[nomination.clone()],
            &plan,
        ));
        let report = CognitiveCore::materialize_unified_report(&plan);
        assert_eq!(
            report.actions.len(),
            1,
            "controlled Apply must produce an exact RootAction"
        );
        let action = &report.actions[0];
        let projected = &report.outcomes[0];
        let decision = &plan.decisions[0];
        let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
            plan.identity,
            decision.intent.clone(),
            decision.support.clone(),
            decision.expected.clone(),
            decision.probability,
            decision.confidence,
            Some(decision.proposal_id),
        )
        .unwrap();
        context.stamp_materialization(projected.materialization_id, projected.terminal_reason);
        assert!(context.bind_materialized_action(action));
        let nominations = [nomination.clone()];
        let originals = RetainedInputVerifier {
            observation: &observation,
            nominations: &nominations,
            plan: &plan,
        };
        let tuple = OriginalPreEffect {
            observation: &observation,
            nomination: &nomination,
            plan: &plan,
            materialization: projected,
            context: &context,
            action,
        };
        let proof = originals
            .verify_originals(&tuple)
            .expect("original replay verifies");
        assert!(proof.iter().all(|value| *value != [0; 32]));
        let directory = tempfile::tempdir().unwrap();
        let authority = InMemoryAuthority::default();
        let key = [8; 32];
        let anchor = produce_pre_effect(directory.path(), &authority, tuple, &originals, &key)
            .expect("actual pre-effect producer publishes through authenticated CAS");
        assert_eq!(anchor.stage, SagaStage::Materialized);
        assert_eq!(anchor.output, sha256(&action.canonical_bytes()));
        assert_eq!(authority.load(&anchor.identity).unwrap(), Some(anchor));
        let recovered = super::super::causal_saga_journal::recover(
            &super::super::causal_saga_consumption::snapshot_path(directory.path(), &anchor),
            anchor.identity,
            anchor.initial,
            &anchor,
            &key,
        );
        assert!(
            recovered.is_ok(),
            "independent durable replay recovers all stages"
        );

        let mut forged_nomination = nomination.clone();
        forged_nomination.confidence = BoundedProbability::try_new(0.97).unwrap();
        let forged = OriginalPreEffect {
            observation: &observation,
            nomination: &forged_nomination,
            plan: &plan,
            materialization: projected,
            context: &context,
            action,
        };
        assert!(originals.verify_originals(&forged).is_none());
        assert!(
            produce_pre_effect(directory.path(), &authority, forged, &originals, &key).is_err(),
            "rehashing a false original may not advance or replace CAS"
        );
        assert_eq!(authority.load(&anchor.identity).unwrap(), Some(anchor));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        persist_retained_pre_effect(
            directory.path(),
            &observation,
            &nominations,
            &plan,
            &context,
            action,
            projected,
            &key,
        )
        .expect("persist originals");
        assert_eq!(
            classify_retained_pre_effects(directory.path(), &key),
            "verified:retained-pre-effect-originals-independent-replay-ok"
        );
        let identity = proposal_saga_identity(&projected.proposal_id).unwrap();
        let path = retained_pre_effect_path(directory.path(), &identity);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        assert!(verify_retained_pre_effect_file(&path, &key).is_err());
        std::fs::write(&path, br#"{"domain":"json"}"#).unwrap();
        assert!(verify_retained_pre_effect_file(&path, &key).is_err());
    }
}
