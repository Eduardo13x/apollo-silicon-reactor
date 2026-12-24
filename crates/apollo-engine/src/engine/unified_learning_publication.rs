//! Durable publication of unified learning candidates.
use super::causal_saga::{AuthenticatedAnchor, Digest};
use super::causal_saga_consumption::{AnchorCas, ConsumeError};
use super::causal_saga_learning::{commit_learning, recover_learning};
use super::proof_chain::sha256;
use super::unified_cognitive_learning::{
    HeadUpdate, LearningEpisode, UnifiedLearner, UnifiedLearningState,
};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(serde::Serialize, serde::Deserialize)]
struct GlobalHead {
    generation: super::rsi::GenerationId,
    /// Stable authority lineage shared by all saga identities in this model.
    lineage: Digest,
    committed: Digest,
    pending: Option<PendingPublication>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingPublication {
    identity: Digest,
    initial: Digest,
    candidate: Digest,
    expected_count: u64,
    expected_head: Digest,
    expected_output: Digest,
    expected_tag: Digest,
    evidence: Digest,
}

fn lock_model<E>(directory: &Path) -> Result<File, PublicationError<E>> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(".learning.lock"))
        .map_err(PublicationError::Io)?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(PublicationError::Io(std::io::Error::last_os_error()));
    }
    Ok(lock)
}

fn write_head<E>(
    directory: &Path,
    head: &GlobalHead,
    key: &Digest,
) -> Result<(), PublicationError<E>> {
    let mut bytes = b"apollo/global-learning-head/v3-binary\0".to_vec();
    bytes.extend(super::canonical_binary::encode(head).map_err(PublicationError::Invalid)?);
    let tag = super::causal_saga::hmac(key, &bytes);
    bytes.extend_from_slice(&tag);
    let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(PublicationError::Io)?;
    temp.write_all(&bytes).map_err(PublicationError::Io)?;
    temp.as_file().sync_all().map_err(PublicationError::Io)?;
    temp.persist(directory.join("global-learning.head"))
        .map_err(|e| PublicationError::Io(e.error))?;
    File::open(directory)
        .and_then(|f| f.sync_all())
        .map_err(PublicationError::Io)
}

fn read_head<E>(directory: &Path, key: &Digest) -> Result<Option<GlobalHead>, PublicationError<E>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("global-learning.head"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PublicationError::Io(e)),
    };
    let metadata = file.metadata().map_err(PublicationError::Io)?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(PublicationError::Invalid(
            "unsafe global learning head file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(PublicationError::Io)?;
    if bytes.len() < 32 || bytes.len() > 4096 || *key == [0; 32] {
        return Err(PublicationError::Invalid("invalid global learning head"));
    }
    let tag = bytes.split_off(bytes.len() - 32);
    let expected = super::causal_saga::hmac(key, &bytes);
    if tag
        .iter()
        .zip(expected.iter())
        .fold(0u8, |a, (b, c)| a | (*b ^ *c))
        != 0
    {
        return Err(PublicationError::Invalid(
            "global learning head authentication failed",
        ));
    }
    let payload = bytes
        .strip_prefix(b"apollo/global-learning-head/v3-binary\0")
        .ok_or(PublicationError::Invalid(
            "invalid global learning head domain",
        ))?;
    let head: GlobalHead =
        super::canonical_binary_decode::decode(payload).map_err(PublicationError::Invalid)?;
    let expected_lineage =
        super::causal_saga::hmac(key, b"apollo/external-anchor-authority-lineage/v1\0");
    if head.lineage != expected_lineage {
        return Err(PublicationError::Invalid(
            "global authority lineage mismatch",
        ));
    }
    Ok(Some(head))
}

/// Resolve an interrupted publication only from the independently committed
/// saga. An unresolved/ambiguous transaction blocks every subsequent writer.
fn resolve_head<S: AnchorCas>(
    directory: &Path,
    store: &S,
    key: &Digest,
    mut head: GlobalHead,
) -> Result<GlobalHead, PublicationError<S::Error>> {
    if let Some(pending) = &head.pending {
        let expected = AuthenticatedAnchor {
            identity: pending.identity,
            initial: pending.initial,
            count: pending.expected_count,
            head: pending.expected_head,
            output: pending.expected_output,
            stage: super::causal_saga::SagaStage::Outcome,
            tag: pending.expected_tag,
        };
        if !expected.verifies(key) {
            return Err(PublicationError::Invalid("invalid pending outcome anchor"));
        }
        read_candidate::<S::Error>(directory, pending.candidate)?;
        let current = store
            .load(&pending.identity)
            .map_err(|e| PublicationError::Commit(ConsumeError::Store(e)))?
            .ok_or(PublicationError::Invalid("pending anchor missing"))?;
        if current == expected {
            commit_learning(
                directory,
                store,
                &expected,
                pending.candidate,
                pending.evidence,
                key,
            )
            .map_err(PublicationError::Commit)?;
        }
        let digest = recover_learning(directory, store, pending.identity, pending.initial, key)
            .map_err(PublicationError::Commit)?;
        if digest != pending.candidate {
            return Err(PublicationError::Invalid(
                "global pending candidate mismatch",
            ));
        }
        read_candidate::<S::Error>(directory, digest)?;
        head.committed = digest;
        head.pending = None;
        write_head(directory, &head, key)?;
    }
    Ok(head)
}

/// Explicit bootstrap, never implicitly recreate a missing global head.
pub fn initialize_global_learning<E>(
    directory: &Path,
    state: &UnifiedLearningState,
    generation: super::rsi::GenerationId,
    key: &Digest,
) -> Result<(), PublicationError<E>> {
    let _lock = lock_model(directory)?;
    // Generation 0 is the RSI baseline, not an unset identity. Rejecting it
    // made authenticated recovery impossible on a host that has not promoted.
    if *key == [0; 32] || read_head::<E>(directory, key)?.is_some() {
        return Err(PublicationError::Invalid(
            "global learning already initialized or invalid key",
        ));
    }
    let (committed, _) = persist_candidate(directory, state)?;
    write_head(
        directory,
        &GlobalHead {
            generation,
            lineage: super::causal_saga::hmac(
                key,
                b"apollo/external-anchor-authority-lineage/v1\0",
            ),
            committed,
            pending: None,
        },
        key,
    )
}

pub fn recover_global_learning<S: AnchorCas>(
    directory: &Path,
    store: &S,
    generation: super::rsi::GenerationId,
    key: &Digest,
) -> Result<UnifiedLearningState, PublicationError<S::Error>> {
    let _lock = lock_model(directory)?;
    let head = read_head(directory, key)?
        .ok_or(PublicationError::Invalid("global learning head missing"))?;
    if head.generation != generation {
        return Err(PublicationError::Invalid(
            "global learning generation mismatch",
        ));
    }
    let head = resolve_head(directory, store, key, head)?;
    read_candidate(directory, head.committed)
}

const MAX_CANDIDATE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum PublicationError<E> {
    Io(std::io::Error),
    Invalid(&'static str),
    Commit(ConsumeError<E>),
}

fn candidate_path(directory: &Path, digest: &Digest) -> PathBuf {
    let name = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("");
    directory.join(format!("{name}.learning.apcb"))
}

fn decode<E>(bytes: &[u8], digest: Digest) -> Result<UnifiedLearningState, PublicationError<E>> {
    if bytes.len() > MAX_CANDIDATE_BYTES || sha256(bytes) != digest {
        return Err(PublicationError::Invalid(
            "learning candidate digest or size mismatch",
        ));
    }
    let state: UnifiedLearningState =
        super::canonical_binary_decode::decode(bytes).map_err(PublicationError::Invalid)?;
    state.validate().map_err(PublicationError::Invalid)?;
    Ok(state)
}

fn read_candidate<E>(
    directory: &Path,
    digest: Digest,
) -> Result<UnifiedLearningState, PublicationError<E>> {
    let mut bytes = Vec::new();
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(candidate_path(directory, &digest))
        .map_err(PublicationError::Io)?
        .take((MAX_CANDIDATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(PublicationError::Io)?;
    decode(&bytes, digest)
}

fn persist_candidate<E>(
    directory: &Path,
    state: &UnifiedLearningState,
) -> Result<(Digest, UnifiedLearningState), PublicationError<E>> {
    state.validate().map_err(PublicationError::Invalid)?;
    let bytes = super::canonical_binary::encode(state).map_err(PublicationError::Invalid)?;
    let digest = sha256(&bytes);
    let decoded = decode(&bytes, digest)?;
    if super::canonical_binary::encode(&decoded).map_err(PublicationError::Invalid)? != bytes {
        return Err(PublicationError::Invalid(
            "learning candidate roundtrip mismatch",
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(PublicationError::Io)?;
    temp.write_all(&bytes).map_err(PublicationError::Io)?;
    temp.as_file().sync_all().map_err(PublicationError::Io)?;
    match temp.persist_noclobber(candidate_path(directory, &digest)) {
        Ok(_) => {}
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = read_candidate::<E>(directory, digest)?;
            if super::canonical_binary::encode(&existing).map_err(PublicationError::Invalid)?
                != bytes
            {
                return Err(PublicationError::Invalid(
                    "existing immutable candidate differs",
                ));
            }
        }
        Err(error) => return Err(PublicationError::Io(error.error)),
    }
    File::open(directory)
        .and_then(|f| f.sync_all())
        .map_err(PublicationError::Io)?;
    Ok((digest, read_candidate(directory, digest)?))
}

impl UnifiedLearner {
    /// Stage the existing verified learning algorithm on a private clone.
    /// Serialize publication across distinct saga identities sharing a model
    /// directory. The caller must bind the episode to the authenticated outcome.
    /// No in-memory mutation on failure, including ambiguous CAS.
    pub fn apply_durable<S: AnchorCas>(
        &self,
        state: &mut UnifiedLearningState,
        episode: LearningEpisode,
        directory: &Path,
        store: &S,
        expected: &AuthenticatedAnchor,
        evidence: Digest,
        key: &Digest,
        resource_responses: Option<
            super::model_calibration::expert_memory::resources::DurableResponses,
        >,
    ) -> Result<(HeadUpdate, AuthenticatedAnchor), PublicationError<S::Error>> {
        let _lock = lock_model(directory)?;
        let head = read_head(directory, key)?
            .ok_or(PublicationError::Invalid("global learning head missing"))?;
        if head.generation != episode.identity.generation {
            return Err(PublicationError::Invalid(
                "global learning generation mismatch",
            ));
        }
        if expected.stage != super::causal_saga::SagaStage::Outcome
            || !expected.verifies(key)
            || evidence == [0; 32]
        {
            return Err(PublicationError::Invalid(
                "invalid learning outcome commitment",
            ));
        }
        let mut head = resolve_head(directory, store, key, head)?;
        let mut candidate = read_candidate(directory, head.committed)?;
        if &candidate != state {
            return Err(PublicationError::Invalid(
                "stale global learning state; recover before retry",
            ));
        }
        let generation = episode.identity.generation;
        let decision_id = episode.decision_id;
        if candidate.has_processed(generation, decision_id) {
            return Err(PublicationError::Invalid("duplicate-learning-episode"));
        }
        let update = self
            .apply(&mut candidate, episode)
            .map_err(PublicationError::Invalid)?;
        candidate.mark_processed(generation, decision_id);
        if let Some(responses) = resource_responses {
            candidate.resource_responses = Some(responses);
        }
        let (digest, verified) = persist_candidate(directory, &candidate)?;
        head.pending = Some(PendingPublication {
            identity: expected.identity,
            initial: expected.initial,
            candidate: digest,
            expected_count: expected.count,
            expected_head: expected.head,
            expected_output: expected.output,
            expected_tag: expected.tag,
            evidence,
        });
        write_head(directory, &head, key)?;
        let anchor = commit_learning(directory, store, expected, digest, evidence, key)
            .map_err(PublicationError::Commit)?;
        head.committed = digest;
        head.pending = None;
        write_head(directory, &head, key)?;
        *state = verified;
        Ok((update, anchor))
    }
}

/// Recover the committed state, never rerun a learning update after a crash.
pub fn recover_unified_learning<S: AnchorCas>(
    directory: &Path,
    store: &S,
    identity: Digest,
    initial: Digest,
    key: &Digest,
) -> Result<UnifiedLearningState, PublicationError<S::Error>> {
    let digest = recover_learning(directory, store, identity, initial, key)
        .map_err(PublicationError::Commit)?;
    read_candidate(directory, digest)
}

#[cfg(test)]
mod tests {
    use super::super::{
        causal_saga::{CausalSaga, SagaStage},
        causal_saga_consumption::snapshot_path,
        decision_ledger::DecisionId,
        rsi::GenerationId,
    };
    use super::*;
    use std::sync::Mutex;

    // A real compare-and-swap transition with injected loss of acknowledgement.
    // 1: fail before mutation; 2: commit then return an ambiguous error.
    struct FaultStore {
        state: Mutex<(AuthenticatedAnchor, u8, usize)>,
    }
    impl AnchorCas for FaultStore {
        type Error = ();
        fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, ()> {
            let state = self.state.lock().unwrap();
            Ok((state.0.identity == *identity).then_some(state.0))
        }
        fn compare_exchange(
            &self,
            expected: &AuthenticatedAnchor,
            next: &AuthenticatedAnchor,
        ) -> Result<bool, ()> {
            let mut state = self.state.lock().unwrap();
            if state.0 != *expected {
                return Ok(false);
            }
            let fault = std::mem::take(&mut state.1);
            if fault == 1 {
                return Err(());
            }
            state.0 = *next;
            state.2 += 1;
            if fault == 2 {
                Err(())
            } else {
                Ok(true)
            }
        }
    }

    fn pending_fixture(
        directory: &Path,
        key: &Digest,
        fault: u8,
    ) -> (
        FaultStore,
        AuthenticatedAnchor,
        UnifiedLearningState,
        Digest,
    ) {
        let generation = GenerationId(1);
        initialize_global_learning::<()>(
            directory,
            &UnifiedLearningState::default(),
            generation,
            key,
        )
        .unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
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
                saga.append(stage, [i as u8 + 2; 32], [i as u8 + 3; 32], [9; 32])
                    .unwrap(),
            );
        }
        let expected = saga.anchor(key).unwrap();
        super::super::causal_saga_journal::persist(
            &snapshot_path(directory, &expected),
            expected.identity,
            expected.initial,
            &events,
            &expected,
            key,
        )
        .unwrap();
        let mut candidate = UnifiedLearningState::default();
        candidate.mark_processed(generation, DecisionId(42));
        let (digest, candidate) = persist_candidate::<()>(directory, &candidate).unwrap();
        let mut head = read_head::<()>(directory, key).unwrap().unwrap();
        head.pending = Some(PendingPublication {
            identity: expected.identity,
            initial: expected.initial,
            candidate: digest,
            expected_count: expected.count,
            expected_head: expected.head,
            expected_output: expected.output,
            expected_tag: expected.tag,
            evidence: [9; 32],
        });
        write_head::<()>(directory, &head, key).unwrap();
        (
            FaultStore {
                state: Mutex::new((expected, fault, 0)),
            },
            expected,
            candidate,
            digest,
        )
    }

    #[test]
    fn pending_recovery_resolves_both_cas_ambiguities_exactly_once() {
        for fault in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let key = [8; 32];
            let (store, expected, candidate, digest) = pending_fixture(dir.path(), &key, fault);
            assert!(matches!(
                commit_learning(dir.path(), &store, &expected, digest, [9; 32], &key),
                Err(ConsumeError::Store(()))
            ));
            assert_eq!(store.state.lock().unwrap().2, usize::from(fault == 2));
            assert!(read_head::<()>(dir.path(), &key)
                .unwrap()
                .unwrap()
                .pending
                .is_some());
            assert_eq!(
                recover_global_learning(dir.path(), &store, GenerationId(1), &key).unwrap(),
                candidate
            );
            assert_eq!(
                recover_global_learning(dir.path(), &store, GenerationId(1), &key).unwrap(),
                candidate
            );
            assert_eq!(store.state.lock().unwrap().2, 1);
            let head = read_head::<()>(dir.path(), &key).unwrap().unwrap();
            assert_eq!(head.committed, digest);
            assert!(head.pending.is_none());
        }
    }

    #[test]
    fn pending_generation_mismatch_and_tampering_never_commit() {
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        let (store, expected, _, digest) = pending_fixture(dir.path(), &key, 0);
        let path = dir.path().join("global-learning.head");
        let original = std::fs::read(&path).unwrap();
        assert!(matches!(
            recover_global_learning(dir.path(), &store, GenerationId(2), &key),
            Err(PublicationError::Invalid(
                "global learning generation mismatch"
            ))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(recover_global_learning(dir.path(), &store, GenerationId(1), &[7; 32]).is_err());
        let mut tampered = original.clone();
        tampered[40] ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(recover_global_learning(dir.path(), &store, GenerationId(1), &key).is_err());
        std::fs::write(&path, &original).unwrap();
        std::fs::write(candidate_path(dir.path(), &digest), b"{}").unwrap();
        assert!(recover_global_learning(dir.path(), &store, GenerationId(1), &key).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(store.load(&expected.identity).unwrap(), Some(expected));
        assert_eq!(store.state.lock().unwrap().2, 0);
    }
    #[test]
    fn global_head_authentication_and_exclusive_writer() {
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            super::super::rsi::GenerationId(1),
            &key,
        )
        .unwrap();
        assert!(initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            super::super::rsi::GenerationId(1),
            &key
        )
        .is_err());
        assert!(read_head::<()>(dir.path(), &[7; 32]).is_err());
        let lock = lock_model::<()>(dir.path()).unwrap();
        assert!(lock_model::<()>(dir.path()).is_err());
        drop(lock);
        assert!(lock_model::<()>(dir.path()).is_ok());
        let path = dir.path().join("global-learning.head");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(path, bytes).unwrap();
        assert!(read_head::<()>(dir.path(), &key).is_err());
    }
    #[test]
    fn global_head_is_bound_to_independent_authority_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            GenerationId(1),
            &key,
        )
        .unwrap();
        let mut head = read_head::<()>(dir.path(), &key).unwrap().unwrap();
        let expected =
            super::super::causal_saga::hmac(&key, b"apollo/external-anchor-authority-lineage/v1\0");
        assert_eq!(head.lineage, expected);
        head.lineage = [7; 32];
        write_head::<()>(dir.path(), &head, &key).unwrap();
        assert!(matches!(
            read_head::<()>(dir.path(), &key),
            Err(PublicationError::Invalid(
                "global authority lineage mismatch"
            ))
        ));
    }
    struct EmptyStore;
    impl AnchorCas for EmptyStore {
        type Error = ();
        fn load(&self, _identity: &Digest) -> Result<Option<AuthenticatedAnchor>, ()> {
            Ok(None)
        }
        fn compare_exchange(
            &self,
            _expected: &AuthenticatedAnchor,
            _next: &AuthenticatedAnchor,
        ) -> Result<bool, ()> {
            Ok(false)
        }
    }

    #[test]
    fn baseline_generation_zero_can_be_initialized_and_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        let store = EmptyStore;
        assert!(matches!(
            recover_global_learning(dir.path(), &store, GenerationId(0), &key),
            Err(PublicationError::Invalid("global learning head missing"))
        ));
        initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            GenerationId(0),
            &key,
        )
        .unwrap();
        assert_eq!(
            recover_global_learning(dir.path(), &store, GenerationId(0), &key).unwrap(),
            UnifiedLearningState::default()
        );
        assert!(initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            GenerationId(0),
            &key
        )
        .is_err());
        assert!(matches!(
            recover_global_learning(dir.path(), &store, GenerationId(1), &key),
            Err(PublicationError::Invalid(
                "global learning generation mismatch"
            ))
        ));
        assert!(initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            GenerationId(0),
            &[0; 32]
        )
        .is_err());
    }

    #[test]
    fn candidate_roundtrip_and_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let state = UnifiedLearningState::default();
        let (digest, decoded) = persist_candidate::<()>(dir.path(), &state).unwrap();
        assert_eq!(decoded, state);
        assert_eq!(read_candidate::<()>(dir.path(), digest).unwrap(), state);
        assert_eq!(
            persist_candidate::<()>(dir.path(), &state).unwrap().0,
            digest
        );
        std::fs::write(candidate_path(dir.path(), &digest), b"{}").unwrap();
        assert!(read_candidate::<()>(dir.path(), digest).is_err());
        assert!(persist_candidate::<()>(dir.path(), &state).is_err());
        assert_eq!(
            std::fs::read(candidate_path(dir.path(), &digest)).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn historical_json_learning_head_is_not_reinterpreted() {
        let dir = tempfile::tempdir().unwrap();
        let key = [8; 32];
        initialize_global_learning::<()>(
            dir.path(),
            &UnifiedLearningState::default(),
            GenerationId(1),
            &key,
        )
        .unwrap();
        let path = dir.path().join("global-learning.head");
        let mut bytes = b"apollo/global-learning-head/v2\0{}".to_vec();
        let tag = super::super::causal_saga::hmac(&key, &bytes);
        bytes.extend_from_slice(&tag);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, {
            use std::os::unix::fs::PermissionsExt;
            std::fs::Permissions::from_mode(0o600)
        })
        .unwrap();
        assert!(matches!(
            read_head::<()>(dir.path(), &key),
            Err(PublicationError::Invalid(
                "invalid global learning head domain"
            ))
        ));
    }
}
