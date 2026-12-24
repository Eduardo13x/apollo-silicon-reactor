//! Client for an independently trusted anchor authority. No local fallback.
//! Wire v1: request magic APAC0001, opcode (1 load, 2 CAS, 3 insert),
//! identity (32 bytes), then zero/one/two anchors as appropriate (CAS:
//! expected then next). Response magic APAC0001, status (0 absent/conflict,
//! 1 success, 2 remote error), followed by one anchor only for successful load.
//! All integers big endian. One request per connection; no automatic retries.
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaStage, MAX_EVENTS};
use super::causal_saga_consumption::AnchorCas;
use super::causal_saga_learning::TrustedAnchorProvisioning;
use std::{
    io::{self, Read, Write},
    os::unix::{io::AsRawFd, net::UnixStream},
    path::PathBuf,
    time::Duration,
};

const MAGIC: &[u8; 8] = b"APAC0001";
const ANCHOR_BYTES: usize = 169;

#[derive(Debug)]
pub enum AnchorClientError {
    Io(io::Error),
    /// The request may have committed but its acknowledgement was not observed.
    /// Never interpret this as success; reconcile with load before any retry.
    Ambiguous {
        identity: Digest,
        expected: Digest,
        next: Digest,
    },
    UntrustedPeer,
    Protocol,
    Remote,
    InvalidAnchor,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasResolution {
    Committed,
    NotCommitted,
    Conflict,
    Unknown,
}
impl From<io::Error> for AnchorClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub struct ExternalAnchorClient {
    path: PathBuf,
    expected_uid: libc::uid_t,
    key: Digest,
    timeout: Duration,
}

fn encode(a: &AuthenticatedAnchor) -> Vec<u8> {
    let mut b = Vec::with_capacity(ANCHOR_BYTES);
    b.extend_from_slice(&a.identity);
    b.extend_from_slice(&a.initial);
    b.extend_from_slice(&a.count.to_be_bytes());
    b.extend_from_slice(&a.head);
    b.extend_from_slice(&a.output);
    b.push(a.stage as u8);
    b.extend_from_slice(&a.tag);
    b
}
fn decode(b: &[u8; ANCHOR_BYTES]) -> Result<AuthenticatedAnchor, AnchorClientError> {
    let d = |i: usize| -> Digest {
        let mut out = [0; 32];
        out.copy_from_slice(&b[i..i + 32]);
        out
    };
    let mut count = [0; 8];
    count.copy_from_slice(&b[64..72]);
    let stage = match b[136] {
        1 => SagaStage::Observed,
        2 => SagaStage::Proposed,
        3 => SagaStage::Decided,
        4 => SagaStage::Materialized,
        5 => SagaStage::Executed,
        6 => SagaStage::Outcome,
        7 => SagaStage::Learned,
        8 => SagaStage::Rejected,
        9 => SagaStage::Failed,
        10 => SagaStage::Compensated,
        _ => return Err(AnchorClientError::Protocol),
    };
    Ok(AuthenticatedAnchor {
        identity: d(0),
        initial: d(32),
        count: u64::from_be_bytes(count),
        head: d(72),
        output: d(104),
        stage,
        tag: d(137),
    })
}

impl ExternalAnchorClient {
    /// The socket path, service UID and key must be independently provisioned.
    /// Use a dedicated service UID and protected socket directory.
    pub fn new(
        path: PathBuf,
        expected_uid: libc::uid_t,
        key: Digest,
        timeout: Duration,
    ) -> Result<Self, AnchorClientError> {
        if !path.is_absolute()
            || key == [0; 32]
            || timeout.is_zero()
            || timeout > Duration::from_secs(30)
        {
            return Err(AnchorClientError::Protocol);
        }
        Ok(Self {
            path,
            expected_uid,
            key,
            timeout,
        })
    }
    fn valid(&self, a: &AuthenticatedAnchor) -> bool {
        a.count > 0
            && a.count <= MAX_EVENTS
            && a.identity != [0; 32]
            && a.initial != [0; 32]
            && a.verifies(&self.key)
    }
    fn request(
        &self,
        opcode: u8,
        identity: &Digest,
        anchors: &[&AuthenticatedAnchor],
    ) -> Result<Option<AuthenticatedAnchor>, AnchorClientError> {
        let mut stream = UnixStream::connect(&self.path)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let mut uid = 0;
        let mut gid = 0;
        // SAFETY: live Unix socket and valid writable uid/gid pointers.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        if uid != self.expected_uid {
            return Err(AnchorClientError::UntrustedPeer);
        }
        let mut frame = Vec::with_capacity(41 + 2 * ANCHOR_BYTES);
        frame.extend_from_slice(MAGIC);
        frame.push(opcode);
        frame.extend_from_slice(identity);
        for a in anchors {
            frame.extend_from_slice(&encode(a));
        }
        stream.write_all(&frame).map_err(|error| {
            if opcode == 2 {
                AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                }
            } else {
                AnchorClientError::Io(error)
            }
        })?;
        stream
            .shutdown(std::net::Shutdown::Write)
            .map_err(|error| {
                if opcode == 2 {
                    AnchorClientError::Ambiguous {
                        identity: *identity,
                        expected: anchors[0].head,
                        next: anchors[1].head,
                    }
                } else {
                    AnchorClientError::Io(error)
                }
            })?;
        let mut header = [0; 9];
        stream.read_exact(&mut header).map_err(|error| {
            if opcode == 2 {
                AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                }
            } else {
                AnchorClientError::Io(error)
            }
        })?;
        if &header[..8] != MAGIC {
            return Err(if opcode == 2 {
                AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                }
            } else {
                AnchorClientError::Protocol
            });
        }
        let result = match header[8] {
            0 => None,
            1 if opcode == 1 => {
                let mut bytes = [0; ANCHOR_BYTES];
                stream
                    .read_exact(&mut bytes)
                    .map_err(AnchorClientError::Io)?;
                let a = decode(&bytes)?;
                if &a.identity != identity || !self.valid(&a) {
                    return Err(AnchorClientError::InvalidAnchor);
                }
                Some(a)
            }
            1 => Some(**anchors.last().ok_or(AnchorClientError::Protocol)?),
            2 if opcode == 2 => {
                return Err(AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                })
            }
            2 => return Err(AnchorClientError::Remote),
            _ if opcode == 2 => {
                return Err(AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                })
            }
            _ => return Err(AnchorClientError::Protocol),
        };
        // EOF is required: reject trailing data, including malformed success.
        let mut extra = [0; 1];
        if stream.read(&mut extra).map_err(|error| {
            if opcode == 2 {
                AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                }
            } else {
                AnchorClientError::Io(error)
            }
        })? != 0
        {
            return Err(if opcode == 2 {
                AnchorClientError::Ambiguous {
                    identity: *identity,
                    expected: anchors[0].head,
                    next: anchors[1].head,
                }
            } else {
                AnchorClientError::Protocol
            });
        }
        Ok(result)
    }

    /// Verify the independently provisioned global authority lineage.
    pub fn probe(&self) -> Result<Digest, AnchorClientError> {
        let mut stream = UnixStream::connect(&self.path)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        if uid != self.expected_uid {
            return Err(AnchorClientError::UntrustedPeer);
        }
        let mut frame = Vec::with_capacity(41);
        frame.extend_from_slice(MAGIC);
        frame.push(4);
        frame.extend_from_slice(&[0; 32]);
        stream.write_all(&frame)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut header = [0; 9];
        stream.read_exact(&mut header)?;
        if &header[..8] != MAGIC || header[8] != 3 {
            return Err(AnchorClientError::Protocol);
        }
        let mut lineage = [0; 32];
        stream.read_exact(&mut lineage)?;
        let mut extra = [0; 1];
        if stream.read(&mut extra)? != 0 || lineage == [0; 32] {
            return Err(AnchorClientError::Protocol);
        }
        let expected =
            super::causal_saga::hmac(&self.key, b"apollo/external-anchor-authority-lineage/v1\0");
        if lineage != expected {
            return Err(AnchorClientError::InvalidAnchor);
        }
        Ok(lineage)
    }

    /// Resolve a previously ambiguous CAS by observing the authority, never
    /// by assuming that a lost response means failure or success.
    pub fn resolve_compare_exchange(
        &self,
        expected: &AuthenticatedAnchor,
        next: &AuthenticatedAnchor,
    ) -> CasResolution {
        if !self.valid(expected)
            || !self.valid(next)
            || expected.identity != next.identity
            || expected.initial != next.initial
            || expected.count.checked_add(1) != Some(next.count)
        {
            return CasResolution::Unknown;
        }
        match self.load(&expected.identity) {
            Ok(Some(current)) if current == *next => CasResolution::Committed,
            Ok(Some(current)) if current == *expected => CasResolution::NotCommitted,
            Ok(Some(_)) => CasResolution::Conflict,
            Ok(None) => CasResolution::Unknown,
            Err(_) => CasResolution::Unknown,
        }
    }
}
impl AnchorCas for ExternalAnchorClient {
    type Error = AnchorClientError;
    fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, Self::Error> {
        // Preserve the historical startup probe call while upgrading it to a
        // real authenticated global-lineage handshake (not a fake zero-ID load).
        if *identity == [0; 32] {
            self.probe()?;
            return Ok(None);
        }
        self.request(1, identity, &[])
    }
    fn compare_exchange(
        &self,
        expected: &AuthenticatedAnchor,
        next: &AuthenticatedAnchor,
    ) -> Result<bool, Self::Error> {
        if !self.valid(expected)
            || !self.valid(next)
            || expected.identity != next.identity
            || expected.initial != next.initial
            || expected.count.checked_add(1) != Some(next.count)
        {
            return Err(AnchorClientError::InvalidAnchor);
        }
        match self.request(2, &expected.identity, &[expected, next]) {
            Ok(result) => Ok(result.is_some()),
            Err(error) => Err(error),
        }
    }
}
impl TrustedAnchorProvisioning for ExternalAnchorClient {
    fn insert_if_absent(&self, initial: &AuthenticatedAnchor) -> Result<bool, Self::Error> {
        if !self.valid(initial) || initial.count != 1 || initial.stage != SagaStage::Observed {
            return Err(AnchorClientError::InvalidAnchor);
        }
        Ok(self.request(3, &initial.identity, &[initial])?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::super::causal_saga::CausalSaga;
    use super::*;
    use std::os::unix::net::UnixListener;
    #[test]
    fn wire_roundtrip_and_peer_checked_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        saga.append(SagaStage::Observed, [2; 32], [3; 32], [4; 32])
            .unwrap();
        let anchor = saga.anchor(&[8; 32]).unwrap();
        let bytes: [u8; ANCHOR_BYTES] = encode(&anchor).try_into().unwrap();
        assert_eq!(decode(&bytes).unwrap(), anchor);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0; 41];
            stream.read_exact(&mut req).unwrap();
            assert_eq!(&req[..8], MAGIC);
            assert_eq!(req[8], 1);
            assert_eq!(&req[9..], &[1; 32]);
            stream.write_all(MAGIC).unwrap();
            stream.write_all(&[1]).unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let client = ExternalAnchorClient::new(
            path,
            unsafe { libc::geteuid() },
            [8; 32],
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(client.load(&[1; 32]).unwrap(), Some(anchor));
        server.join().unwrap();
    }
    #[test]
    fn missing_authority_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let client = ExternalAnchorClient::new(
            dir.path().join("missing"),
            0,
            [8; 32],
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(client.load(&[1; 32]).is_err());
    }
}
