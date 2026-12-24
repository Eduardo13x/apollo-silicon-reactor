//! Trusted bootstrap and durable learning commitments. The external store
//! is the authority; candidate files alone never authorize learning.
use super::causal_saga::{AuthenticatedAnchor, CausalSaga, Digest, SagaStage};
use super::causal_saga_consumption::{snapshot_path, AnchorCas, ConsumeError};
use super::causal_saga_journal;
use std::path::Path;

/// Durable, linearizable insert-if-absent, scoped by identity.
/// Never replace an existing identity, including retired identities.
/// Ambiguous publication returns Err, not true.
pub trait TrustedAnchorProvisioning: AnchorCas {
    fn insert_if_absent(&self, initial: &AuthenticatedAnchor) -> Result<bool, Self::Error>;
}

/// Bootstrap a new identity from a trusted observation. Key provisioning and
/// observation authorization belong to the trusted caller, not the journal.
pub fn provision<S: TrustedAnchorProvisioning>(
    directory: &Path,
    store: &S,
    identity: Digest,
    initial: Digest,
    observation: Digest,
    evidence: Digest,
    key: &Digest,
) -> Result<AuthenticatedAnchor, ConsumeError<S::Error>> {
    let mut saga = CausalSaga::new(identity, initial).map_err(ConsumeError::Saga)?;
    let event = saga
        .append(SagaStage::Observed, initial, observation, evidence)
        .map_err(ConsumeError::Saga)?;
    let anchor = saga.anchor(key).map_err(ConsumeError::Saga)?;
    causal_saga_journal::persist(
        &snapshot_path(directory, &anchor),
        identity,
        initial,
        &[event],
        &anchor,
        key,
    )
    .map_err(ConsumeError::Journal)?;
    if !store
        .insert_if_absent(&anchor)
        .map_err(ConsumeError::Store)?
    {
        return Err(ConsumeError::Conflict);
    }
    Ok(anchor)
}

/// Commit the digest of an already prepared immutable learning-state candidate.
/// The caller must durably store that candidate before calling this function.
/// The winning anchor is the publication point; do not apply a mutable learning
/// update before CAS or apply it again after recovery.
pub fn commit_learning<S: AnchorCas>(
    directory: &Path,
    store: &S,
    expected: &AuthenticatedAnchor,
    learned_state: Digest,
    evidence: Digest,
    key: &Digest,
) -> Result<AuthenticatedAnchor, ConsumeError<S::Error>> {
    if expected.stage != SagaStage::Outcome {
        return Err(ConsumeError::InvalidIntent);
    }
    advance_verified_commitment(
        directory,
        store,
        expected,
        SagaStage::Learned,
        learned_state,
        evidence,
        key,
    )
}

/// Persist an independently verified transition before publishing its anchor.
/// This checks continuity, not the mathematical truth of caller evidence.
/// Execution consumption remains exclusively in `consume`.
pub(crate) fn advance_verified_commitment<S: AnchorCas>(
    directory: &Path,
    store: &S,
    expected: &AuthenticatedAnchor,
    stage: SagaStage,
    learned_state: Digest,
    evidence: Digest,
    key: &Digest,
) -> Result<AuthenticatedAnchor, ConsumeError<S::Error>> {
    if stage == SagaStage::Executed
        || !expected.verifies(key)
        || learned_state == [0; 32]
        || evidence == [0; 32]
    {
        return Err(ConsumeError::InvalidIntent);
    }
    if store
        .load(&expected.identity)
        .map_err(ConsumeError::Store)?
        .as_ref()
        != Some(expected)
    {
        return Err(ConsumeError::Conflict);
    }
    let (mut saga, mut events) = causal_saga_journal::recover(
        &snapshot_path(directory, expected),
        expected.identity,
        expected.initial,
        expected,
        key,
    )
    .map_err(ConsumeError::Journal)?;
    events.push(
        saga.append(stage, expected.output, learned_state, evidence)
            .map_err(ConsumeError::Saga)?,
    );
    let next = saga.anchor(key).map_err(ConsumeError::Saga)?;
    causal_saga_journal::persist(
        &snapshot_path(directory, &next),
        next.identity,
        next.initial,
        &events,
        &next,
        key,
    )
    .map_err(ConsumeError::Journal)?;
    if !store
        .compare_exchange(expected, &next)
        .map_err(ConsumeError::Store)?
    {
        return Err(ConsumeError::Conflict);
    }
    Ok(next)
}

/// Resolve the committed learning digest, including after ambiguous CAS.
/// The caller must verify candidate bytes against this digest before use.
pub fn recover_learning<S: AnchorCas>(
    directory: &Path,
    store: &S,
    identity: Digest,
    initial: Digest,
    key: &Digest,
) -> Result<Digest, ConsumeError<S::Error>> {
    let anchor = store
        .load(&identity)
        .map_err(ConsumeError::Store)?
        .ok_or(ConsumeError::Conflict)?;
    if anchor.identity != identity
        || anchor.initial != initial
        || !anchor.verifies(key)
        || anchor.stage != SagaStage::Learned
    {
        return Err(ConsumeError::InvalidIntent);
    }
    let (saga, _) = causal_saga_journal::recover(
        &snapshot_path(directory, &anchor),
        identity,
        initial,
        &anchor,
        key,
    )
    .map_err(ConsumeError::Journal)?;
    Ok(saga.output())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    fn d(n: u8) -> Digest {
        [n; 32]
    }
    #[derive(Default)]
    struct Store(Mutex<Option<AuthenticatedAnchor>>);
    impl AnchorCas for Store {
        type Error = ();
        fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, ()> {
            Ok(self.0.lock().unwrap().filter(|a| &a.identity == identity))
        }
        fn compare_exchange(
            &self,
            expected: &AuthenticatedAnchor,
            next: &AuthenticatedAnchor,
        ) -> Result<bool, ()> {
            let mut current = self.0.lock().unwrap();
            if current.as_ref() != Some(expected) {
                return Ok(false);
            }
            *current = Some(*next);
            Ok(true)
        }
    }
    impl TrustedAnchorProvisioning for Store {
        fn insert_if_absent(&self, anchor: &AuthenticatedAnchor) -> Result<bool, ()> {
            let mut current = self.0.lock().unwrap();
            if current.is_some() {
                return Ok(false);
            }
            *current = Some(*anchor);
            Ok(true)
        }
    }
    #[test]
    fn bootstrap_cannot_replace_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::default();
        let a = provision(dir.path(), &store, d(1), d(2), d(3), d(9), &d(8)).unwrap();
        assert!(provision(dir.path(), &store, d(1), d(2), d(4), d(9), &d(8)).is_err());
        assert_eq!(store.load(&d(1)).unwrap(), Some(a));
    }
    #[test]
    fn learning_commit_and_recovery_reject_replay() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::default();
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        let mut events = Vec::new();
        for (i, stage) in [
            SagaStage::Observed,
            SagaStage::Proposed,
            SagaStage::Decided,
            SagaStage::Materialized,
            SagaStage::Executed,
            SagaStage::Outcome,
        ]
        .into_iter()
        .enumerate()
        {
            events.push(
                saga.append(stage, d(i as u8 + 2), d(i as u8 + 3), d(9))
                    .unwrap(),
            );
        }
        let old = saga.anchor(&d(8)).unwrap();
        causal_saga_journal::persist(
            &snapshot_path(dir.path(), &old),
            d(1),
            d(2),
            &events,
            &old,
            &d(8),
        )
        .unwrap();
        store.insert_if_absent(&old).unwrap();
        assert!(recover_learning(dir.path(), &store, d(1), d(2), &d(8)).is_err());
        let next = commit_learning(dir.path(), &store, &old, d(10), d(9), &d(8)).unwrap();
        assert_eq!(next.stage, SagaStage::Learned);
        assert!(commit_learning(dir.path(), &store, &old, d(11), d(9), &d(8)).is_err());
        assert_eq!(
            recover_learning(dir.path(), &store, d(1), d(2), &d(8)).unwrap(),
            d(10)
        );
        assert!(recover_learning(dir.path(), &store, d(1), d(2), &d(7)).is_err());
        std::fs::remove_file(snapshot_path(dir.path(), &next)).unwrap();
        assert!(recover_learning(dir.path(), &store, d(1), d(2), &d(8)).is_err());
    }
}
