//! Publish only measured, authenticated Gold outcomes from retained owners.
use super::causal_saga::{AuthenticatedAnchor, CausalSaga, Digest, SagaStage};
use super::causal_saga_consumption::{snapshot_path, AnchorCas};
use super::causal_saga_learning::advance_verified_commitment;
use super::causal_saga_receipt::{SpotlightCompletionEvidence, SpotlightVolumeState};
use super::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, DecisionLedger, ObservedOutcome,
    ResolvedDecisionEpisode,
};
use super::proof_chain::sha256;
use super::telemetry_medallion::{
    ResolvedActuatorEvidence, TelemetryMedallion, WORLD_AXIS_LATENCY,
};
use super::unified_cognitive_learning::{
    authoritative_actuator_gold, LearningEpisode, RlcdOutcomeFeedback,
};
use std::path::Path;

pub struct VerifiedOutcome {
    episode: LearningEpisode,
    anchor: AuthenticatedAnchor,
    evidence: Digest,
}

/// Check the counterfactual equation independently of the medallion producer.
/// IEEE-754 binary64 evaluation order is fixed: subtraction, then clamp.
/// A forged hash does not excuse an inconsistent equation.
fn counterfactual_is_exact(raw: f64, baseline: f64, claimed: f64) -> bool {
    raw.is_finite()
        && baseline.is_finite()
        && claimed.is_finite()
        && (-1.0..=1.0).contains(&raw)
        && (-0.25..=0.25).contains(&baseline)
        && claimed.to_bits() == (raw - baseline).clamp(-1.0, 1.0).to_bits()
}

/// Independently check scalar equations and interval/identity invariants
/// against the actual retained Gold (not a digest supplied by a caller).
fn verify_retained_gold_arithmetic(gold: &ResolvedActuatorEvidence) -> bool {
    let latency = if gold.net_state_delta.is_observed(WORLD_AXIS_LATENCY) {
        (-gold.net_state_delta.latency).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    counterfactual_is_exact(
        gold.raw_utility_delta,
        gold.counterfactual_delta,
        gold.net_utility_delta,
    ) && gold.net_state_delta.is_finite()
        && gold.issued_cycle > 0
        && gold.resolved_cycle >= gold.issued_cycle
        && gold.horizon_cycles > 0
        && gold.quality.is_finite()
        && (0.0..=1.0).contains(&gold.quality)
        && gold.utility.apollo_utility.is_finite()
        && super::causal_saga_utility_verifier::verifies(
            gold.family,
            gold.net_state_delta,
            gold.utility,
        )
        && gold.perceptual_latency_improvement.to_bits() == latency.to_bits()
}

/// Independently derive executor-observed Spotlight truth. This confirms a
/// post-command mdutil readback, *not* improved host utility or causal credit.
fn verified_spotlight_completion(
    evidence: &SpotlightCompletionEvidence,
    enabled: bool,
    correlation: u64,
    detail: &str,
) -> bool {
    if evidence.schema != "spotlight-completion-v2"
        || !evidence.effect_verified
        || evidence.correlation_id == 0
        || evidence.correlation_id != correlation
        || evidence.requested_enabled != enabled
        || !evidence.command_succeeded
        || evidence.command_exit_code != Some(0)
        || !evidence.observation_complete
        || evidence.observation_exit_code != Some(0)
        || evidence.volumes.is_empty()
        || evidence.volumes.len() > 256
        || evidence.diagnostic.len() > 2048
        || detail
            != format!(
                "spotlight_receipt_persisted=true;effect_verified=true;correlation={correlation}"
            )
    {
        return false;
    }
    let mut volumes = std::collections::HashSet::new();
    evidence.volumes.iter().all(|volume| {
        !volume.volume.is_empty()
            && volume.volume.len() <= 512
            && volumes.insert(volume.volume.as_str())
            && matches!(
                (&volume.state, enabled),
                (SpotlightVolumeState::Enabled, true) | (SpotlightVolumeState::Disabled, false)
            )
    })
}
impl VerifiedOutcome {
    pub fn anchor(&self) -> &AuthenticatedAnchor {
        &self.anchor
    }
    pub fn evidence(&self) -> Digest {
        self.evidence
    }
    pub fn verifies(&self, episode: &LearningEpisode, anchor: &AuthenticatedAnchor) -> bool {
        &self.anchor == anchor
            && anchor.stage == SagaStage::Outcome
            && matches!((self.episode.commitment_bytes(), episode.commitment_bytes()),
                (Ok(expected), Ok(actual)) if expected == actual)
    }
}

pub fn publish_outcome<S: AnchorCas>(
    directory: &Path,
    store: &S,
    ledger: &DecisionLedger,
    medallion: &TelemetryMedallion,
    episode: &LearningEpisode,
    key: &Digest,
) -> Result<VerifiedOutcome, &'static str> {
    let id = episode.decision_id;
    let row = ledger
        .retained_learning_record(id)
        .ok_or("missing retained ledger record")?;
    let measured = ledger
        .learning_outcome(id)
        .ok_or("missing measured outcome")?;
    measured.validate()?;
    let gold = medallion
        .learning_evidence_for_decision(id)
        .ok_or("missing retained Gold")?;
    let context = row
        .envelope
        .cognitive_context
        .as_ref()
        .ok_or("missing cognitive context")?;
    let proposal = context.proposal_id().ok_or("missing proposal")?;
    let identity = super::causal_saga_pre_effect::proposal_saga_identity(&proposal)
        .ok_or("invalid proposal")?;
    if context.identity != episode.identity {
        return Err("episode identity differs from retained context");
    }
    let mut original = row.to_unified_learning_episode()?;
    if !row.coherent_terminal_receipt()
        || measured.action_id() != gold.id
        || !verify_retained_gold_arithmetic(gold)
        || gold.action_key != row.envelope.action_key
        || gold.target != row.envelope.target
        || !authoritative_actuator_gold(
            original.gate,
            original.attribution,
            medallion.evidence_trains_learners(gold),
            gold.objective,
            gold.utility.apollo_utility,
            gold.confounder_count,
            gold.context_before.valid,
        )
    {
        return Err("unverified Gold lineage");
    }
    original.finalize_with_actuator_evidence(gold, true)?;
    original.attach_rlcd_feedback(RlcdOutcomeFeedback {
        objective: gold.objective,
        horizon_cycles: gold.horizon_cycles,
        pressure_before: gold.context_before.memory_pressure as f32,
        effective: gold.effective,
        utility: gold.utility.apollo_utility as f32,
        quality: gold.quality as f32,
    })?;
    if !original.verifies_original_frame(&episode.commitment_bytes()?) {
        return Err("episode differs from retained inputs");
    }
    let current = store
        .load(&identity)
        .map_err(|_| "authority unavailable")?
        .ok_or("missing anchor")?;
    let (_, events) = super::causal_saga_journal::recover(
        &snapshot_path(directory, &current),
        identity,
        current.initial,
        &current,
        key,
    )
    .map_err(|_| "invalid saga journal")?;
    let mut prefix = CausalSaga::new(identity, current.initial).map_err(|_| "invalid saga")?;
    let mut executed = None;
    for event in &events {
        prefix.accept(event).map_err(|_| "invalid saga prefix")?;
        if event.stage == SagaStage::Executed {
            executed = Some(prefix.anchor(key).map_err(|_| "invalid execution anchor")?);
            break;
        }
    }
    let executed = executed.ok_or("missing execution stage")?;
    if context.committed_action_digest() != Some(executed.output) {
        return Err("action digest mismatch");
    }
    let receipt = super::causal_saga_receipt::recover_receipt(directory, &executed, key)
        .map_err(|_| "invalid authenticated receipt")?;
    let offset = b"apollo-executor-receipt-v1\0".len() + 96 + 8;
    let frame = receipt.get(offset..).ok_or("invalid receipt frame")?;
    let ledger_receipt = row
        .envelope
        .receipt
        .as_ref()
        .ok_or("missing ledger receipt")?;
    if let super::cognitive_contract::UnifiedIntent::Spotlight(ref intent) = episode.proposed {
        // Historic spotlight-worker-completion-v1 tuples prove only that a
        // command terminated. Never reinterpret them as independently observed
        // successful indexing, even when their old HMAC/hash verifies.
        let evidence =
            super::causal_saga_receipt::recover_spotlight_completion(directory, &executed, key)
                .map_err(|_| "legacy Spotlight receipt insufficient")?;
        if super::canonical_binary::encode(&evidence).is_err()
            || super::canonical_binary::encode(&evidence)
                .map_err(|_| "noncanonical receipt payload")?
                != frame
        {
            return Err("noncanonical Spotlight observation receipt");
        }
        if !row.envelope.ledger_correlation.is_some_and(|correlation| {
            verified_spotlight_completion(
                &evidence,
                intent.enabled,
                correlation,
                &ledger_receipt.detail,
            )
        }) || measured.measurement_window().opened_cycle < ledger_receipt.observed_cycle
            || measured.measurement_window().closed_cycle <= ledger_receipt.observed_cycle
        {
            return Err("asynchronous observed-effect receipt mismatch");
        }
    } else {
        let event: ActuatorDecisionEvent = super::canonical_binary_decode::decode(frame)
            .map_err(|_| "invalid binary receipt event")?;
        if event.outcome != ActuatorDecisionOutcome::Applied
            || event.asynchronous_command
            || event.proposal.action_key != row.envelope.action_key
            || event.proposal.target != row.envelope.target
            || event.proposal.unified_intent.as_ref() != Some(&episode.proposed)
            || ledger_receipt.attribution.as_ref() != Some(&event.attribution)
            || ledger_receipt.detail != event.detail
        {
            return Err("receipt ledger mismatch");
        }
    }
    // Commit the complete retained evidence and the authenticated receipt
    // bytes, not merely a hash or a JSON view of their derived fields.
    // The APCB version marker unambiguously separates this binary envelope
    // from historical (insufficient) JSON payloads under the v2 saga domain.
    let bytes = super::canonical_binary::encode(&(
        row,
        measured,
        gold,
        sha256(&receipt),
        &receipt,
        episode.commitment_bytes()?,
    ))
    .map_err(|_| "outcome encoding failed")?;
    // A second implementation must reconstruct the *typed* entire Outcome.
    // Merely scanning the grammar or trusting a recomputed digest is not enough.
    let recovered: (
        ResolvedDecisionEpisode,
        ObservedOutcome,
        ResolvedActuatorEvidence,
        Digest,
        Vec<u8>,
        Vec<u8>,
    ) = super::canonical_binary_decode::decode(&bytes)
        .map_err(|_| "outcome binary typed replay failed")?;
    if recovered.0 != *row
        || recovered.1 != *measured
        || recovered.2 != *gold
        || recovered.3 != sha256(&receipt)
        || recovered.4 != receipt
        || !original.verifies_original_frame(&recovered.5)
    {
        return Err("outcome typed original bytes do not match");
    }
    let mut payload = b"apollo-retained-gold-outcome-v2\0".to_vec();
    payload.extend_from_slice(&bytes);
    let commitment = sha256(&payload);
    persist_retained_outcome(
        directory,
        identity,
        row,
        measured,
        gold,
        sha256(&receipt),
        &receipt,
        &episode.commitment_bytes()?,
        ledger.retained_attribution_cohort(id),
        key,
    )
    .map_err(|_| "outcome originals not retained")?;
    let evidence = sha256(&receipt);
    let anchor = match current.stage {
        SagaStage::Executed => advance_verified_commitment(
            directory,
            store,
            &current,
            SagaStage::Outcome,
            commitment,
            evidence,
            key,
        )
        .map_err(|_| "outcome CAS failed")?,
        SagaStage::Outcome
            if current.output == commitment
                && events.last().is_some_and(|e| e.evidence == evidence) =>
        {
            current
        }
        SagaStage::Learned
            if events.iter().any(|e| {
                e.stage == SagaStage::Outcome && e.output == commitment && e.evidence == evidence
            }) && events.last().is_some_and(|e| {
                e.stage == SagaStage::Learned && e.input == commitment && e.evidence == commitment
            }) =>
        {
            current
        }
        _ => return Err("outcome anchor mismatch"),
    };
    Ok(VerifiedOutcome {
        episode: original,
        anchor,
        evidence: commitment,
    })
}

const RETAINED_OUTCOME_DOMAIN: &str = "apollo-retained-gold-outcome-originals-v1";
const RETAINED_OUTCOME_SUFFIX: &str = ".outcome.apcb";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct RetainedOutcomeFrame {
    domain: String,
    identity: Digest,
    row: ResolvedDecisionEpisode,
    measured: ObservedOutcome,
    gold: ResolvedActuatorEvidence,
    receipt_digest: Digest,
    receipt: Vec<u8>,
    episode_bytes: Vec<u8>,
    cohort: Option<super::causal_saga_attribution::RetainedAttributionCohort>,
}

fn outcome_directory_ok(directory: &Path) -> std::io::Result<()> {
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
                "unsafe retained outcome directory",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe retained outcome directory",
            ));
        }
    }
    Ok(())
}

fn retained_outcome_path(directory: &Path, identity: &Digest) -> std::path::PathBuf {
    directory.join(format!(
        "{}{RETAINED_OUTCOME_SUFFIX}",
        super::proof_chain::hex_digest(identity)
    ))
}

fn persist_retained_outcome(
    directory: &Path,
    identity: Digest,
    row: &ResolvedDecisionEpisode,
    measured: &ObservedOutcome,
    gold: &ResolvedActuatorEvidence,
    receipt_digest: Digest,
    receipt: &[u8],
    episode_bytes: &[u8],
    cohort: Option<&super::causal_saga_attribution::RetainedAttributionCohort>,
    key: &Digest,
) -> std::io::Result<()> {
    outcome_directory_ok(directory)?;
    let frame = RetainedOutcomeFrame {
        domain: RETAINED_OUTCOME_DOMAIN.to_string(),
        identity,
        row: row.clone(),
        measured: measured.clone(),
        gold: gold.clone(),
        receipt_digest,
        receipt: receipt.to_vec(),
        episode_bytes: episode_bytes.to_vec(),
        cohort: cohort.cloned(),
    };
    let body = super::canonical_binary::encode(&frame)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    match super::canonical_binary_decode::decode::<RetainedOutcomeFrame>(&body) {
        Ok(decoded)
            if decoded.domain == RETAINED_OUTCOME_DOMAIN && decoded.identity == identity => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained outcome domain rejected",
            ));
        }
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
    let mut bytes = body.clone();
    bytes.extend_from_slice(&super::causal_saga::hmac(key, &body));
    let target = retained_outcome_path(directory, &identity);
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    use std::io::Write;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|error| error.error)?;
    std::fs::File::open(directory)?.sync_all()
}

pub fn verify_retained_outcome_file(path: &Path, key: &Digest) -> std::io::Result<()> {
    let bytes = std::fs::read(path)?;
    if bytes.first() == Some(&b'{') || bytes.len() < 32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "historic JSON outcome originals are not saga authority",
        ));
    }
    let (body, tag) = bytes.split_at(bytes.len() - 32);
    if super::causal_saga::hmac(key, body).as_slice() != tag {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained outcome authentication failed",
        ));
    }
    let frame = super::canonical_binary_decode::decode::<RetainedOutcomeFrame>(body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if frame.domain != RETAINED_OUTCOME_DOMAIN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unknown retained outcome domain",
        ));
    }
    if !frame.row.coherent_terminal_receipt()
        || !verify_retained_gold_arithmetic(&frame.gold)
        || frame.measured.action_id() != frame.gold.id
        || frame.gold.action_key != frame.row.envelope.action_key
        || frame.gold.target != frame.row.envelope.target
        || sha256(&frame.receipt) != frame.receipt_digest
        || frame.episode_bytes.is_empty()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained outcome originals failed independent replay",
        ));
    }
    let observed = frame
        .row
        .envelope
        .observed_outcome
        .as_ref()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained outcome missing observed measurement",
            )
        })?;
    let attributed = frame
        .row
        .envelope
        .attributed_outcome
        .as_ref()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "retained outcome missing attribution",
            )
        })?;
    let cohort = frame.cohort.as_ref().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained outcome missing attribution cohort",
        )
    })?;
    super::causal_saga_attribution::verify(observed, cohort, attributed).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained outcome attribution failed independent replay",
        )
    })?;
    Ok(())
}

pub fn classify_retained_outcomes(directory: &Path, key: &Digest) -> String {
    if outcome_directory_ok(directory).is_err() {
        return "invalid:retained-outcome-directory".to_owned();
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return "invalid:retained-outcome-directory".to_owned(),
    };
    let mut seen = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !name.ends_with(RETAINED_OUTCOME_SUFFIX) {
            continue;
        }
        seen = seen.saturating_add(1);
        if verify_retained_outcome_file(&path, key).is_err() {
            return format!("invalid:retained-outcome-replay-failed:{name}");
        }
    }
    if seen == 0 {
        "not-demonstrable:retained-outcome-originals-missing".to_owned()
    } else {
        "verified:retained-outcome-originals-independent-replay-ok".to_owned()
    }
}

#[cfg(test)]
mod binary_outcome_math_tests {
    use super::counterfactual_is_exact;

    #[test]
    fn falsified_counterfactual_fails_even_after_rehash() {
        assert!(counterfactual_is_exact(0.25, 0.05, 0.20));
        assert!(counterfactual_is_exact(0.9, -0.25, 1.0));
        assert!(!counterfactual_is_exact(0.25, 0.05, 0.21));
        assert!(!counterfactual_is_exact(f64::NAN, 0.0, 0.0));
        assert!(!counterfactual_is_exact(0.3, 0.26, 0.04));
        assert!(!counterfactual_is_exact(0.3, 0.0, -0.3));
    }

    #[test]
    fn retained_outcome_json_is_not_authority() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let path = dir.path().join("deadbeef.outcome.apcb");
        std::fs::write(&path, br#"{"gold":true}"#).expect("write json");
        assert!(super::verify_retained_outcome_file(&path, &[3; 32]).is_err());
        assert_eq!(
            super::classify_retained_outcomes(dir.path(), &[3; 32]),
            "invalid:retained-outcome-replay-failed:deadbeef.outcome.apcb"
        );
    }
}

#[cfg(test)]
mod spotlight_evidence_tests {
    use super::super::causal_saga_receipt::SpotlightVolumeObservation;
    use super::*;

    #[test]
    fn rederived_spotlight_result_rejects_forged_success_and_legacy_tuples() {
        let mut evidence = SpotlightCompletionEvidence {
            schema: "spotlight-completion-v2".into(),
            correlation_id: 44,
            requested_enabled: true,
            command_exit_code: Some(0),
            command_succeeded: true,
            observation_exit_code: Some(0),
            volumes: vec![SpotlightVolumeObservation {
                volume: "/".into(),
                state: SpotlightVolumeState::Enabled,
            }],
            observation_complete: true,
            effect_verified: true,
            diagnostic: String::new(),
        };
        let detail = "spotlight_receipt_persisted=true;effect_verified=true;correlation=44";
        assert!(verified_spotlight_completion(&evidence, true, 44, detail));
        evidence.volumes[0].state = SpotlightVolumeState::Unknown;
        assert!(!verified_spotlight_completion(&evidence, true, 44, detail));
        evidence.volumes[0].state = SpotlightVolumeState::Enabled;
        evidence.command_exit_code = None;
        assert!(!verified_spotlight_completion(&evidence, true, 44, detail));
        evidence.command_exit_code = Some(0);
        assert!(!verified_spotlight_completion(&evidence, true, 45, detail));
        evidence.schema = "spotlight-worker-completion-v1".into();
        assert!(!verified_spotlight_completion(&evidence, true, 44, detail));
    }
}
