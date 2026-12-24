//! Durable pre-effect consumption. Executed denotes consumed intent here,
//! not confirmation of an external effect; Outcome records that separately.
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaError, SagaStage};
use super::causal_saga_journal::{self, JournalError};
use std::path::{Path, PathBuf};

/// Implementations MUST provide linearizable, durable, non-rollbackable CAS
/// scoped by identity. An ambiguous commit must return Err, never true.
/// Only the caller that actually changes expected to next may receive true.
pub trait AnchorCas {
    type Error;
    fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, Self::Error>;
    fn compare_exchange(
        &self,
        expected: &AuthenticatedAnchor,
        next: &AuthenticatedAnchor,
    ) -> Result<bool, Self::Error>;
}

#[derive(Debug)]
pub enum ConsumeError<E> {
    Store(E),
    Journal(JournalError),
    Saga(SagaError),
    Conflict,
    InvalidIntent,
}

/// Non-cloneable authorization for one invocation, never reconstructed on recovery.
#[must_use]
pub struct EffectPermit {
    action: Digest,
    anchor: AuthenticatedAnchor,
}
impl EffectPermit {
    #[cfg(test)]
    pub(crate) fn test_for_action(action: &super::action_types::RootAction) -> Self {
        let digest = super::proof_chain::sha256(&action.canonical_bytes());
        let mut saga = super::causal_saga::CausalSaga::new([1; 32], [2; 32]).unwrap();
        for (stage, input, output) in [
            (SagaStage::Observed, [2; 32], [3; 32]),
            (SagaStage::Proposed, [3; 32], [4; 32]),
            (SagaStage::Decided, [4; 32], [5; 32]),
            (SagaStage::Materialized, [5; 32], digest),
            (SagaStage::Executed, digest, digest),
        ] {
            saga.append(stage, input, output, [9; 32]).unwrap();
        }
        Self {
            action: digest,
            anchor: saga.anchor(&[8; 32]).unwrap(),
        }
    }
    pub fn anchor(&self) -> &AuthenticatedAnchor {
        &self.anchor
    }
    /// Consume the permit at the trusted executor boundary, checking the
    /// exact canonical action bytes rather than invoking caller code.
    pub(crate) fn authorize_action(
        self,
        action: &super::action_types::RootAction,
    ) -> Result<(), SagaError> {
        if self.anchor.stage != SagaStage::Executed
            || self.anchor.output != self.action
            || super::proof_chain::sha256(&action.canonical_bytes()) != self.action
        {
            return Err(SagaError::InvalidEvidence);
        }
        Ok(())
    }
}

/// Content-addressed snapshots keep the previous committed journal intact
/// across CAS conflicts, crashes and concurrent candidate preparation.
pub fn snapshot_path(directory: &Path, anchor: &AuthenticatedAnchor) -> PathBuf {
    let hex = |digest: &Digest| {
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join("")
    };
    directory.join(format!(
        "{}-{}.saga",
        hex(&anchor.identity),
        hex(&anchor.head)
    ))
}

/// Consume a materialized action before any external effect. The directory
/// must already exist and be controlled by the caller. A CAS error or loss
/// yields no permit; a crash after CAS may lose the effect, never authorize
/// it again. Reconcile uncertain outcomes externally, without blind retries.
pub fn consume<S: AnchorCas>(
    directory: &Path,
    store: &S,
    expected: &AuthenticatedAnchor,
    action: Digest,
    evidence: Digest,
    key: &Digest,
) -> Result<EffectPermit, ConsumeError<S::Error>> {
    if expected.stage != SagaStage::Materialized
        || expected.output != action
        || action == [0; 32]
        || evidence == [0; 32]
        || !expected.verifies(key)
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
    let event = saga
        .append(SagaStage::Executed, action, action, evidence)
        .map_err(ConsumeError::Saga)?;
    events.push(event);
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
    Ok(EffectPermit {
        action,
        anchor: next,
    })
}

#[cfg(test)]
mod tests {
    use super::super::causal_saga::CausalSaga;
    use super::*;
    use std::sync::Mutex;
    fn d(n: u8) -> Digest {
        [n; 32]
    }
    struct Store {
        current: Mutex<AuthenticatedAnchor>,
        ambiguous: bool,
    }
    impl AnchorCas for Store {
        type Error = ();
        fn load(&self, _: &Digest) -> Result<Option<AuthenticatedAnchor>, ()> {
            Ok(Some(*self.current.lock().unwrap()))
        }
        fn compare_exchange(
            &self,
            expected: &AuthenticatedAnchor,
            next: &AuthenticatedAnchor,
        ) -> Result<bool, ()> {
            let mut current = self.current.lock().unwrap();
            if *current != *expected {
                return Ok(false);
            }
            *current = *next;
            if self.ambiguous {
                Err(())
            } else {
                Ok(true)
            }
        }
    }
    fn setup(dir: &Path, ambiguous: bool) -> (Store, AuthenticatedAnchor) {
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        let mut events = Vec::new();
        for (stage, input, output) in [
            (SagaStage::Observed, 2, 3),
            (SagaStage::Proposed, 3, 4),
            (SagaStage::Decided, 4, 5),
            (SagaStage::Materialized, 5, 6),
        ] {
            events.push(saga.append(stage, d(input), d(output), d(9)).unwrap());
        }
        let anchor = saga.anchor(&d(8)).unwrap();
        causal_saga_journal::persist(
            &snapshot_path(dir, &anchor),
            d(1),
            d(2),
            &events,
            &anchor,
            &d(8),
        )
        .unwrap();
        (
            Store {
                current: Mutex::new(anchor),
                ambiguous,
            },
            anchor,
        )
    }
    #[test]
    fn one_winner_and_recovery_never_reissues() {
        let dir = tempfile::tempdir().unwrap();
        let (store, old) = setup(dir.path(), false);
        assert!(consume(dir.path(), &store, &old, d(7), d(9), &d(8)).is_err());
        let permit = consume(dir.path(), &store, &old, d(6), d(9), &d(8)).unwrap();
        let next = *permit.anchor();
        assert_eq!(permit.action, d(6));
        assert!(consume(dir.path(), &store, &old, d(6), d(9), &d(8)).is_err());
        assert!(consume(dir.path(), &store, &next, d(6), d(9), &d(8)).is_err());
        assert!(causal_saga_journal::recover(
            &snapshot_path(dir.path(), &next),
            d(1),
            d(2),
            &next,
            &d(8)
        )
        .is_ok());
    }
    #[test]
    fn ambiguous_commit_never_authorizes_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (store, old) = setup(dir.path(), true);
        assert!(matches!(
            consume(dir.path(), &store, &old, d(6), d(9), &d(8)),
            Err(ConsumeError::Store(()))
        ));
        assert!(matches!(
            consume(dir.path(), &store, &old, d(6), d(9), &d(8)),
            Err(ConsumeError::Conflict)
        ));
        assert!(snapshot_path(dir.path(), &old).exists());
    }
}
