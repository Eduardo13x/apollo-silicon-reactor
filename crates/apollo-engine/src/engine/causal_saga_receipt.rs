//! Bind synchronous executor evidence to a consumed saga action.
//! An execution receipt is not a measured utility outcome.
use super::action_types::RootAction;
use super::actuation_broker::{ActuationBroker, ActuationRequest, BrokerExecution, BrokerMode};
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaError, SagaStage};
use super::causal_saga_consumption::EffectPermit;
use super::decision_ledger::ActuatorDecisionOutcome;
use super::execute_actions::decision_event_for_root_action;
use super::proof_chain::sha256;

/// Independently observed state for one mdutil-reported volume. Unknown is
/// retained explicitly: it is evidence of an observation attempt, never proof.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum SpotlightVolumeState {
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SpotlightVolumeObservation {
    pub volume: String,
    pub state: SpotlightVolumeState,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SpotlightCompletionEvidence {
    pub schema: String,
    pub correlation_id: u64,
    pub requested_enabled: bool,
    pub command_exit_code: Option<i32>,
    pub command_succeeded: bool,
    pub observation_exit_code: Option<i32>,
    pub volumes: Vec<SpotlightVolumeObservation>,
    pub observation_complete: bool,
    /// True only when command success and every independently observed volume
    /// agree. This is executor evidence, not a learned utility/outcome label.
    pub effect_verified: bool,
    pub diagnostic: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundExecutionReceipt {
    anchor_head: Digest,
    action: Digest,
    evidence: Digest,
    original: Vec<u8>,
    anchor: AuthenticatedAnchor,
}

impl BoundExecutionReceipt {
    pub fn evidence_digest(&self) -> Digest {
        self.evidence
    }
}

/// Independently reconstruct the expected typed event and check the actual
/// executor trace. No dry-run, pending, or ambiguous result is promoted.
pub(crate) fn verify_evidence(
    anchor: &AuthenticatedAnchor,
    action: &RootAction,
    execution: &BrokerExecution,
) -> Result<BoundExecutionReceipt, SagaError> {
    let digest = sha256(&action.canonical_bytes());
    if anchor.stage != SagaStage::Executed
        || anchor.output != digest
        || execution.mode != BrokerMode::InProcessRoot
        || execution.requests != 1
        || execution.rejected != 0
        || execution.outcomes.failures != 0
    {
        return Err(SagaError::InvalidEvidence);
    }
    let events = execution.outcomes.decision_events.as_slice();
    let traces = &execution.outcomes.audit_traces;
    if events.len() != 1 || traces.len() != 1 {
        return Err(SagaError::InvalidEvidence);
    }
    let event = &events[0];
    let trace = &traces[0];
    let expected =
        decision_event_for_root_action(action, ActuatorDecisionOutcome::Applied, String::new());
    if event.outcome != ActuatorDecisionOutcome::Applied
        || event.asynchronous_command
        || event.attribution != expected.attribution
        || event.proposal.action_key != expected.proposal.action_key
        || event.proposal.target != expected.proposal.target
        || event.proposal.unified_intent != expected.proposal.unified_intent
        || expected.proposal.unified_intent.is_none()
        || !trace.applied
        || trace.block_reason.is_some()
        || sha256(&trace.intended_action.canonical_bytes()) != digest
    {
        return Err(SagaError::InvalidEvidence);
    }
    let bytes = super::canonical_binary::encode(event).map_err(|_| SagaError::InvalidEvidence)?;
    if super::canonical_binary_decode::decode::<super::decision_ledger::ActuatorDecisionEvent>(
        &bytes,
    )
    .ok()
    .as_ref()
        != Some(event)
    {
        return Err(SagaError::InvalidEvidence);
    }
    let mut payload = b"apollo-executor-receipt-v1\0".to_vec();
    payload.extend_from_slice(&anchor.identity);
    payload.extend_from_slice(&anchor.head);
    payload.extend_from_slice(&digest);
    payload.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    payload.extend_from_slice(&bytes);
    Ok(BoundExecutionReceipt {
        anchor_head: anchor.head,
        action: digest,
        evidence: sha256(&payload),
        original: payload,
        anchor: *anchor,
    })
}

/// Called by the worker after the authorized command and independent status
/// query have both terminated. Persist command and observed-effect evidence
/// separately; never collapse a successful command exit into effect success.
pub(crate) fn persist_spotlight_completion(
    directory: &std::path::Path,
    anchor: &AuthenticatedAnchor,
    action: &RootAction,
    evidence: &SpotlightCompletionEvidence,
    key: &Digest,
) -> std::io::Result<()> {
    let digest = sha256(&action.canonical_bytes());
    let RootAction::ToggleSpotlight { enabled, .. } = action else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid Spotlight action",
        ));
    };
    let all_volumes_match = !evidence.volumes.is_empty()
        && evidence.volumes.iter().all(|volume| {
            matches!(
                (&volume.state, enabled),
                (SpotlightVolumeState::Enabled, true) | (SpotlightVolumeState::Disabled, false)
            )
        });
    let derived_verified = evidence.command_succeeded
        && evidence.observation_exit_code == Some(0)
        && evidence.observation_complete
        && all_volumes_match;
    let volume_data_valid = !evidence.volumes.is_empty()
        && evidence.volumes.len() <= 256
        && evidence
            .volumes
            .iter()
            .all(|volume| !volume.volume.is_empty() && volume.volume.len() <= 512)
        && evidence.volumes.iter().enumerate().all(|(index, volume)| {
            evidence.volumes[..index]
                .iter()
                .all(|previous| previous.volume != volume.volume)
        });
    if evidence.schema != "spotlight-completion-v2"
        || evidence.correlation_id == 0
        || evidence.requested_enabled != *enabled
        || evidence.command_succeeded != (evidence.command_exit_code == Some(0))
        || (evidence.observation_complete
            != (evidence.observation_exit_code == Some(0)
                && volume_data_valid
                && evidence
                    .volumes
                    .iter()
                    .all(|volume| volume.state != SpotlightVolumeState::Unknown)))
        || evidence.diagnostic.len() > 2048
        || evidence.effect_verified != derived_verified
        || (evidence.observation_exit_code == Some(0) && !volume_data_valid)
        || anchor.stage != SagaStage::Executed
        || anchor.output != digest
        || !anchor.verifies(key)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid Spotlight completion",
        ));
    }
    let bytes = super::canonical_binary::encode(evidence)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if super::canonical_binary_decode::decode::<SpotlightCompletionEvidence>(&bytes)
        .ok()
        .as_ref()
        != Some(evidence)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Spotlight binary typed replay failed",
        ));
    }
    let mut payload = b"apollo-executor-receipt-v1\0".to_vec();
    payload.extend_from_slice(&anchor.identity);
    payload.extend_from_slice(&anchor.head);
    payload.extend_from_slice(&digest);
    payload.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    payload.extend_from_slice(&bytes);
    persist_receipt(
        directory,
        &BoundExecutionReceipt {
            anchor_head: anchor.head,
            action: digest,
            evidence: sha256(&payload),
            original: payload,
            anchor: *anchor,
        },
        key,
    )
}

const MAX_RECEIPT_BYTES: usize = 65536;

fn receipt_path(directory: &std::path::Path, anchor: &AuthenticatedAnchor) -> std::path::PathBuf {
    let name: String = anchor.head.iter().map(|b| format!("{b:02x}")).collect();
    directory.join(format!("{name}.receipt"))
}

/// Authenticate exact original bytes; never reconstruct an event by serialization
/// during recovery. This is an execution receipt, not an Outcome transition.
pub fn recover_receipt(
    directory: &std::path::Path,
    anchor: &AuthenticatedAnchor,
    key: &Digest,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid saga receipt");
    if anchor.stage != SagaStage::Executed || !anchor.verifies(key) {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(receipt_path(directory, anchor))?
        .take((MAX_RECEIPT_BYTES + 33) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() < 32 || bytes.len() > MAX_RECEIPT_BYTES + 32 {
        return Err(invalid());
    }
    let tag = bytes.split_off(bytes.len() - 32);
    let expected = super::causal_saga::hmac(key, &bytes);
    if tag
        .iter()
        .zip(expected.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        != 0
    {
        return Err(invalid());
    }
    let mut prefix = b"apollo-executor-receipt-v1\0".to_vec();
    prefix.extend_from_slice(&anchor.identity);
    prefix.extend_from_slice(&anchor.head);
    prefix.extend_from_slice(&anchor.output);
    let rest = bytes.strip_prefix(prefix.as_slice()).ok_or_else(invalid)?;
    if rest.len() < 8
        || u64::from_be_bytes(rest[..8].try_into().map_err(|_| invalid())?)
            != (rest.len() - 8) as u64
    {
        return Err(invalid());
    }
    // Historical JSON receipts under this HMAC domain are authenticated
    // *commands* but lack the current binary structural proof obligations.
    // They cannot be promoted as executed/observed evidence.
    super::canonical_binary::verify(&rest[8..]).map_err(|_| invalid())?;
    Ok(bytes)
}

/// Typed, human-inspectable recovery path for the asynchronous Spotlight
/// receipt. Authentication and exact-byte checks happen before typed parsing.
pub(crate) fn recover_spotlight_completion(
    directory: &std::path::Path,
    anchor: &AuthenticatedAnchor,
    key: &Digest,
) -> std::io::Result<SpotlightCompletionEvidence> {
    let invalid =
        || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid Spotlight receipt");
    let bytes = recover_receipt(directory, anchor, key)?;
    let offset = b"apollo-executor-receipt-v1\0".len() + 32 + 32 + 32;
    let payload = bytes.get(offset + 8..).ok_or_else(invalid)?;
    let evidence: SpotlightCompletionEvidence =
        super::canonical_binary_decode::decode(payload).map_err(|_| invalid())?;
    if evidence.schema != "spotlight-completion-v2" || evidence.correlation_id == 0 {
        return Err(invalid());
    }
    Ok(evidence)
}

pub fn persist_receipt(
    directory: &std::path::Path,
    receipt: &BoundExecutionReceipt,
    key: &Digest,
) -> std::io::Result<()> {
    use std::io::Write;
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid saga receipt");
    if !receipt.anchor.verifies(key)
        || receipt.anchor.stage != SagaStage::Executed
        || receipt.original.len() > MAX_RECEIPT_BYTES
        || sha256(&receipt.original) != receipt.evidence
    {
        return Err(invalid());
    }
    let path = receipt_path(directory, &receipt.anchor);
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(&receipt.original)?;
    temp.write_all(&super::causal_saga::hmac(key, &receipt.original))?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(&path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if recover_receipt(directory, &receipt.anchor, key)? != receipt.original {
                return Err(invalid());
            }
        }
        Err(e) => return Err(e.error),
    }
    std::fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// The only production constructor invokes the real controlled broker.
/// Return the execution even when evidence is insufficient; never retry an
/// effect just because its receipt could not be bound.
pub fn execute_and_bind(
    broker: ActuationBroker,
    permit: EffectPermit,
    action: RootAction,
    request: ActuationRequest<'_>,
) -> Result<(BrokerExecution, Result<BoundExecutionReceipt, SagaError>), SagaError> {
    execute_and_bind_with_trial(broker, permit, action, request, |_| None)
}

pub fn execute_and_bind_with_trial(
    broker: ActuationBroker,
    permit: EffectPermit,
    action: RootAction,
    request: ActuationRequest<'_>,
    trial: impl FnMut(&RootAction) -> Option<super::boost_trial::BoostAssignment>,
) -> Result<(BrokerExecution, Result<BoundExecutionReceipt, SagaError>), SagaError> {
    execute_and_bind_with_restore(broker, permit, action, request, trial, None)
}

pub fn execute_and_bind_with_restore(
    broker: ActuationBroker,
    permit: EffectPermit,
    action: RootAction,
    request: ActuationRequest<'_>,
    trial: impl FnMut(&RootAction) -> Option<super::boost_trial::BoostAssignment>,
    restore_authority: Option<(&std::path::Path, &Digest)>,
) -> Result<(BrokerExecution, Result<BoundExecutionReceipt, SagaError>), SagaError> {
    let anchor = *permit.anchor();
    let execution = broker.execute_permitted_with_restore(
        permit,
        action.clone(),
        request,
        trial,
        restore_authority,
    )?;
    let receipt = verify_evidence(&anchor, &action, &execution);
    Ok((execution, receipt))
}

/// Verify a receipt against independently retained executor evidence.
/// This checks consistency, not provenance of arbitrary caller-supplied data.
pub fn verifies_receipt(
    receipt: &BoundExecutionReceipt,
    anchor: &AuthenticatedAnchor,
    action: &RootAction,
    execution: &BrokerExecution,
) -> bool {
    verify_evidence(anchor, action, execution).is_ok_and(|expected| expected == *receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spotlight_action(enabled: bool) -> RootAction {
        RootAction::ToggleSpotlight {
            enabled,
            reason: "test".into(),
            decision_reason: super::super::audit_types::DecisionReason::PressureContext,
        }
    }

    fn spotlight_evidence(
        enabled: bool,
        volumes: Vec<SpotlightVolumeObservation>,
    ) -> SpotlightCompletionEvidence {
        let complete = !volumes.is_empty()
            && volumes
                .iter()
                .all(|volume| volume.state != SpotlightVolumeState::Unknown);
        let all_match = !volumes.is_empty()
            && volumes.iter().all(|volume| {
                matches!(
                    (&volume.state, enabled),
                    (SpotlightVolumeState::Enabled, true) | (SpotlightVolumeState::Disabled, false)
                )
            });
        SpotlightCompletionEvidence {
            schema: "spotlight-completion-v2".into(),
            correlation_id: 41,
            requested_enabled: enabled,
            command_exit_code: Some(0),
            command_succeeded: true,
            observation_exit_code: Some(0),
            volumes,
            observation_complete: complete,
            effect_verified: complete && all_match,
            diagnostic: "controlled-test".into(),
        }
    }

    #[test]
    fn exact_receipt_bytes_roundtrip_and_tampering_fails() {
        let action = RootAction::ToggleSpotlight {
            enabled: true,
            reason: "test".into(),
            decision_reason: super::super::audit_types::DecisionReason::PressureContext,
        };
        let permit = EffectPermit::test_for_action(&action);
        let anchor = *permit.anchor();
        let mut original = b"apollo-executor-receipt-v1\0".to_vec();
        original.extend_from_slice(&anchor.identity);
        original.extend_from_slice(&anchor.head);
        original.extend_from_slice(&anchor.output);
        let sample = super::super::canonical_binary::encode(&spotlight_evidence(
            true,
            vec![SpotlightVolumeObservation {
                volume: "/".into(),
                state: SpotlightVolumeState::Enabled,
            }],
        ))
        .unwrap();
        original.extend_from_slice(&(sample.len() as u64).to_be_bytes());
        original.extend_from_slice(&sample);
        let receipt = BoundExecutionReceipt {
            anchor_head: anchor.head,
            action: anchor.output,
            evidence: sha256(&original),
            original: original.clone(),
            anchor,
        };
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        persist_receipt(dir.path(), &receipt, &key).unwrap();
        persist_receipt(dir.path(), &receipt, &key).unwrap();
        assert_eq!(
            recover_receipt(dir.path(), &anchor, &key).unwrap(),
            original
        );
        assert!(recover_receipt(dir.path(), &anchor, &[7; 32]).is_err());
        let path = receipt_path(dir.path(), &anchor);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(path, bytes).unwrap();
        assert!(recover_receipt(dir.path(), &anchor, &key).is_err());
    }
    #[test]
    fn missing_and_simulated_executor_evidence_cannot_bind() {
        let action = RootAction::ToggleSpotlight {
            enabled: true,
            reason: "test".into(),
            decision_reason: super::super::audit_types::DecisionReason::PressureContext,
        };
        let permit = EffectPermit::test_for_action(&action);
        let mut execution = BrokerExecution {
            outcomes: Default::default(),
            requests: 1,
            rejected: 0,
            mode: BrokerMode::DryRun,
        };
        assert!(verify_evidence(permit.anchor(), &action, &execution).is_err());
        execution.mode = BrokerMode::InProcessRoot;
        assert!(verify_evidence(permit.anchor(), &action, &execution).is_err());
        execution
            .outcomes
            .decision_events
            .push(decision_event_for_root_action(
                &action,
                ActuatorDecisionOutcome::Applied,
                "forged".into(),
            ));
        assert!(verify_evidence(permit.anchor(), &action, &execution).is_err());
    }

    #[test]
    fn spotlight_receipt_retains_legible_per_volume_evidence_and_correlation() {
        let action = spotlight_action(true);
        let permit = EffectPermit::test_for_action(&action);
        let anchor = *permit.anchor();
        let evidence = spotlight_evidence(
            true,
            vec![
                SpotlightVolumeObservation {
                    volume: "/".into(),
                    state: SpotlightVolumeState::Enabled,
                },
                SpotlightVolumeObservation {
                    volume: "/System/Volumes/Data".into(),
                    state: SpotlightVolumeState::Enabled,
                },
            ],
        );
        let directory = tempfile::tempdir().unwrap();
        // EffectPermit::test_for_action signs its anchor under this test key.
        // Do not relax real receipt validation for a mismatched test fixture.
        let key = [8; 32];
        persist_spotlight_completion(directory.path(), &anchor, &action, &evidence, &key).unwrap();
        let recovered = recover_spotlight_completion(directory.path(), &anchor, &key).unwrap();
        assert_eq!(recovered, evidence);
        assert_eq!(recovered.correlation_id, 41);
        assert!(recovered.command_succeeded);
        assert!(recovered.effect_verified);
        assert_eq!(recovered.volumes[1].volume, "/System/Volumes/Data");
    }

    #[test]
    fn spotlight_receipt_preserves_mismatch_and_unknown_without_promoting_effect() {
        let action = spotlight_action(true);
        let permit = EffectPermit::test_for_action(&action);
        let anchor = *permit.anchor();
        let mismatch = spotlight_evidence(
            true,
            vec![
                SpotlightVolumeObservation {
                    volume: "/".into(),
                    state: SpotlightVolumeState::Enabled,
                },
                SpotlightVolumeObservation {
                    volume: "/System/Volumes/Data".into(),
                    state: SpotlightVolumeState::Disabled,
                },
            ],
        );
        assert!(!mismatch.effect_verified);
        let directory = tempfile::tempdir().unwrap();
        let key = [8; 32];
        persist_spotlight_completion(directory.path(), &anchor, &action, &mismatch, &key).unwrap();
        let recovered = recover_spotlight_completion(directory.path(), &anchor, &key).unwrap();
        assert_eq!(recovered.volumes[1].state, SpotlightVolumeState::Disabled);
        assert!(!recovered.effect_verified);

        let mut forged = spotlight_evidence(
            true,
            vec![SpotlightVolumeObservation {
                volume: "/".into(),
                state: SpotlightVolumeState::Unknown,
            }],
        );
        forged.observation_complete = false;
        forged.effect_verified = true;
        assert!(
            persist_spotlight_completion(directory.path(), &anchor, &action, &forged, &key)
                .is_err()
        );
    }
}
