//! Durable bounded snapshots of a causal saga. Single writer per path.
//! The independently stored expected anchor is the freshness authority.
//! A crash between snapshot publication and anchor publication fails closed.
use super::causal_saga::{
    AuthenticatedAnchor, CausalSaga, Digest, SagaError, SagaEvent, SagaStage, MAX_EVENTS,
};
use super::proof_chain::ChainLink;
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

const MAGIC: &[u8; 8] = b"APSGJ001";
const EVENT_BYTES: usize = 169;
const MAX_BYTES: usize = 16 + EVENT_BYTES * MAX_EVENTS as usize;

#[derive(Debug)]
pub enum JournalError {
    Io(io::Error),
    InvalidFormat,
    Saga(SagaError),
}
impl From<io::Error> for JournalError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<SagaError> for JournalError {
    fn from(error: SagaError) -> Self {
        Self::Saga(error)
    }
}

fn decode_stage(byte: u8) -> Result<SagaStage, JournalError> {
    use SagaStage::*;
    match byte {
        1 => Ok(Observed),
        2 => Ok(Proposed),
        3 => Ok(Decided),
        4 => Ok(Materialized),
        5 => Ok(Executed),
        6 => Ok(Outcome),
        7 => Ok(Learned),
        8 => Ok(Rejected),
        9 => Ok(Failed),
        10 => Ok(Compensated),
        _ => Err(JournalError::InvalidFormat),
    }
}

fn encode(events: &[SagaEvent]) -> Result<Vec<u8>, JournalError> {
    if events.len() > MAX_EVENTS as usize {
        return Err(JournalError::InvalidFormat);
    }
    let mut bytes = Vec::with_capacity(16 + events.len() * EVENT_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(events.len() as u64).to_be_bytes());
    for e in events {
        bytes.push(e.stage as u8);
        bytes.extend_from_slice(&e.input);
        bytes.extend_from_slice(&e.output);
        bytes.extend_from_slice(&e.evidence);
        bytes.extend_from_slice(&e.link.seq.to_be_bytes());
        bytes.extend_from_slice(&e.link.prev_digest);
        bytes.extend_from_slice(&e.link.digest);
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Vec<SagaEvent>, JournalError> {
    if bytes.len() < 16 || bytes.len() > MAX_BYTES || &bytes[..8] != MAGIC {
        return Err(JournalError::InvalidFormat);
    }
    let count = u64::from_be_bytes(
        bytes[8..16]
            .try_into()
            .map_err(|_| JournalError::InvalidFormat)?,
    );
    if count > MAX_EVENTS || bytes.len() != 16 + count as usize * EVENT_BYTES {
        return Err(JournalError::InvalidFormat);
    }
    let mut events = Vec::with_capacity(count as usize);
    for chunk in bytes[16..].chunks_exact(EVENT_BYTES) {
        let digest = |start: usize| -> Result<Digest, JournalError> {
            chunk[start..start + 32]
                .try_into()
                .map_err(|_| JournalError::InvalidFormat)
        };
        events.push(SagaEvent {
            stage: decode_stage(chunk[0])?,
            input: digest(1)?,
            output: digest(33)?,
            evidence: digest(65)?,
            link: ChainLink {
                seq: u64::from_be_bytes(
                    chunk[97..105]
                        .try_into()
                        .map_err(|_| JournalError::InvalidFormat)?,
                ),
                prev_digest: digest(105)?,
                digest: digest(137)?,
            },
        });
    }
    Ok(events)
}

/// Publish only a snapshot that replays against the supplied authenticated anchor.
/// The caller must publish that anchor to independent trusted storage after success.
/// A directory sync error is an ambiguous commit: recover before retrying.
pub fn persist(
    path: &Path,
    identity: Digest,
    initial: Digest,
    events: &[SagaEvent],
    anchor: &AuthenticatedAnchor,
    key: &Digest,
) -> Result<(), JournalError> {
    CausalSaga::replay(identity, initial, events, anchor, key)?;
    let bytes = encode(events)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| JournalError::Io(e.error))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Never derive the expected anchor from the journal being recovered.
/// Missing, stale, malformed or tampered snapshots fail closed.
pub fn recover(
    path: &Path,
    identity: Digest,
    initial: Digest,
    expected: &AuthenticatedAnchor,
    key: &Digest,
) -> Result<(CausalSaga, Vec<SagaEvent>), JournalError> {
    let events = read_events(path)?;
    let saga = CausalSaga::replay(identity, initial, &events, expected, key)?;
    Ok((saga, events))
}

/// Decode the bounded journal without applying the primary saga state machine.
/// Intended for independent auditors that must run their own replay logic.
pub fn read_events(path: &Path) -> Result<Vec<SagaEvent>, JournalError> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    decode(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(n: u8) -> Digest {
        [n; 32]
    }
    #[test]
    fn durable_roundtrip_and_stale_anchor_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saga");
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        let a = saga.append(SagaStage::Observed, d(2), d(3), d(9)).unwrap();
        let old = saga.anchor(&d(8)).unwrap();
        persist(&path, d(1), d(2), &[a], &old, &d(8)).unwrap();
        let b = saga.append(SagaStage::Proposed, d(3), d(4), d(9)).unwrap();
        let latest = saga.anchor(&d(8)).unwrap();
        persist(&path, d(1), d(2), &[a, b], &latest, &d(8)).unwrap();
        let (restored, events) = recover(&path, d(1), d(2), &latest, &d(8)).unwrap();
        assert_eq!(events, vec![a, b]);
        assert_eq!(restored.output(), d(4));
        assert!(recover(&path, d(1), d(2), &old, &d(8)).is_err());
        assert!(persist(&path, d(1), d(2), &[a], &latest, &d(8)).is_err());
        assert!(recover(&path, d(1), d(2), &latest, &d(8)).is_ok());
        // Restore an old snapshot, but retain the independently trusted latest anchor.
        std::fs::write(&path, encode(&[a]).unwrap()).unwrap();
        assert!(recover(&path, d(1), d(2), &latest, &d(8)).is_err());
    }
    #[test]
    fn corrupt_truncated_oversized_and_missing_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saga");
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        let a = saga.append(SagaStage::Observed, d(2), d(3), d(9)).unwrap();
        let anchor = saga.anchor(&d(8)).unwrap();
        assert!(recover(&path, d(1), d(2), &anchor, &d(8)).is_err());
        let bytes = encode(&[a]).unwrap();
        for corrupt in [
            bytes[..bytes.len() - 1].to_vec(),
            vec![0; MAX_BYTES + 1],
            {
                let mut b = bytes.clone();
                b[17] ^= 1;
                b
            },
            {
                let mut b = bytes.clone();
                b[16] = 255;
                b
            },
        ] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(recover(&path, d(1), d(2), &anchor, &d(8)).is_err());
        }
    }
}
