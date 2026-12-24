//! Independent APAC0001 authority service. Run under a separate dedicated UID
//! with independently provisioned key and protected, non-rollbackable storage.
//! Local fsync alone does not protect against privileged filesystem rollback.
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaStage, MAX_EVENTS};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

const MAGIC: &[u8; 8] = b"APAC0001";
const SIZE: usize = 169;
const LINEAGE_DOMAIN: &[u8] = b"apollo/external-anchor-authority-lineage/v1\0";
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid anchor authority request or record",
    )
}
fn encode(a: &AuthenticatedAnchor) -> Vec<u8> {
    let mut b = Vec::with_capacity(SIZE);
    b.extend_from_slice(&a.identity);
    b.extend_from_slice(&a.initial);
    b.extend_from_slice(&a.count.to_be_bytes());
    b.extend_from_slice(&a.head);
    b.extend_from_slice(&a.output);
    b.push(a.stage as u8);
    b.extend_from_slice(&a.tag);
    b
}
fn decode(b: &[u8; SIZE]) -> io::Result<AuthenticatedAnchor> {
    let d = |i: usize| -> Digest {
        let mut out = [0; 32];
        out.copy_from_slice(&b[i..i + 32]);
        out
    };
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
        _ => return Err(invalid()),
    };
    Ok(AuthenticatedAnchor {
        identity: d(0),
        initial: d(32),
        count: u64::from_be_bytes(b[64..72].try_into().map_err(|_| invalid())?),
        head: d(72),
        output: d(104),
        stage,
        tag: d(137),
    })
}
fn allowed(a: SagaStage, b: SagaStage) -> bool {
    use SagaStage::*;
    matches!(
        (a, b),
        (Observed, Proposed | Rejected | Failed)
            | (Proposed, Decided | Rejected | Failed)
            | (Decided, Materialized | Rejected | Failed)
            | (Materialized, Executed | Rejected | Failed)
            | (Executed, Outcome | Failed)
            | (Outcome, Learned | Failed)
            | (Failed, Compensated)
    )
}

pub struct AnchorAuthority {
    directory: PathBuf,
    key: Digest,
    lineage: Digest,
    client_uid: libc::uid_t,
    timeout: Duration,
    // Exclusive process lock retained for entire authority lifetime.
    _lock: File,
}
impl AnchorAuthority {
    pub fn open(
        directory: PathBuf,
        key: Digest,
        client_uid: libc::uid_t,
        timeout: Duration,
    ) -> io::Result<Self> {
        let m = fs::symlink_metadata(&directory)?;
        if !directory.is_absolute()
            || !m.is_dir()
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
            || key == [0; 32]
            || timeout.is_zero()
            || timeout > Duration::from_secs(30)
        {
            return Err(invalid());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(".authority.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let lineage = Self::provision_lineage(&directory, &key)?;
        Ok(Self {
            directory,
            key,
            lineage,
            client_uid,
            timeout,
            _lock: lock,
        })
    }
    /// Provision one authenticated authority lineage independently of saga
    /// identities. Every anchor in this store is subordinate to this lineage.
    /// The manifest is immutable; key rotation requires an explicit migration.
    fn provision_lineage(directory: &Path, key: &Digest) -> io::Result<Digest> {
        let mut payload = LINEAGE_DOMAIN.to_vec();
        let lineage = super::causal_saga::hmac(key, LINEAGE_DOMAIN);
        payload.extend_from_slice(&lineage);
        let tag = super::causal_saga::hmac(key, &payload);
        payload.extend_from_slice(&tag);
        let path = directory.join("authority.lineage");
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.uid() != unsafe { libc::geteuid() }
                    || metadata.len() != payload.len() as u64
                    || metadata.mode() & 0o077 != 0
                {
                    return Err(invalid());
                }
                let mut existing = Vec::with_capacity(payload.len());
                file.read_to_end(&mut existing)?;
                if existing != payload {
                    return Err(invalid());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut temp = tempfile::NamedTempFile::new_in(directory)?;
                temp.write_all(&payload)?;
                temp.as_file().sync_all()?;
                match temp.persist_noclobber(&path) {
                    Ok(_) => {}
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        let mut existing = Vec::new();
                        let file = OpenOptions::new()
                            .read(true)
                            .custom_flags(libc::O_NOFOLLOW)
                            .open(&path)?;
                        let metadata = file.metadata()?;
                        if !metadata.is_file()
                            || metadata.uid() != unsafe { libc::geteuid() }
                            || metadata.mode() & 0o077 != 0
                        {
                            return Err(invalid());
                        }
                        file.take(256).read_to_end(&mut existing)?;
                        if existing != payload {
                            return Err(invalid());
                        }
                    }
                    Err(error) => return Err(error.error),
                }
                File::open(directory)?.sync_all()?;
            }
            Err(error) => return Err(error),
        }
        Ok(lineage)
    }
    pub fn lineage(&self) -> Digest {
        self.lineage
    }
    fn path(&self, id: &Digest) -> PathBuf {
        let name = id
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join("");
        self.directory.join(format!("{name}.anchor"))
    }
    fn valid(&self, a: &AuthenticatedAnchor, id: &Digest) -> bool {
        a.identity == *id
            && *id != [0; 32]
            && a.initial != [0; 32]
            && a.head != [0; 32]
            && a.output != [0; 32]
            && a.count > 0
            && a.count <= MAX_EVENTS
            && a.verifies(&self.key)
    }
    fn load(&self, id: &Digest) -> io::Result<Option<AuthenticatedAnchor>> {
        let mut f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.path(id))
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let metadata = f.metadata()?;
        if !metadata.is_file()
            || metadata.len() != SIZE as u64
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(invalid());
        }
        let mut b = [0; SIZE];
        f.read_exact(&mut b)?;
        if f.read(&mut [0; 1])? != 0 {
            return Err(invalid());
        }
        let a = decode(&b)?;
        if !self.valid(&a, id) {
            return Err(invalid());
        }
        Ok(Some(a))
    }
    fn persist(&self, a: &AuthenticatedAnchor) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory)?;
        temp.write_all(&encode(a))?;
        temp.as_file().sync_all()?;
        temp.persist(self.path(&a.identity)).map_err(|e| e.error)?;
        File::open(&self.directory)?.sync_all()
    }
    /// Bind only a fresh socket path; never unlink an existing service socket.
    /// Parent directory access must be independently configured by operator.
    pub fn bind(&self, path: &Path) -> io::Result<UnixListener> {
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
        Ok(listener)
    }
    /// One request, serialized by exclusive mutable borrow and process lock.
    pub fn serve_one(&mut self, listener: &UnixListener) -> io::Result<()> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if uid != self.client_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "untrusted anchor client",
            ));
        }
        let result = self.handle(&mut stream);
        let (status, anchor) = match result {
            Ok(v) => v,
            Err(_) => (2, None),
        };
        stream.write_all(MAGIC)?;
        stream.write_all(&[status])?;
        if status == 3 {
            stream.write_all(&self.lineage)?;
        } else if let Some(a) = anchor {
            stream.write_all(&encode(&a))?;
        }
        Ok(())
    }
    fn handle(&mut self, stream: &mut UnixStream) -> io::Result<(u8, Option<AuthenticatedAnchor>)> {
        let mut header = [0; 41];
        stream.read_exact(&mut header)?;
        if &header[..8] != MAGIC {
            return Err(invalid());
        }
        let id: Digest = header[9..].try_into().map_err(|_| invalid())?;
        if header[8] == 4 {
            if id != [0; 32] || stream.read(&mut [0; 1])? != 0 {
                return Err(invalid());
            }
            return Ok((3, None));
        }
        if id == [0; 32] && header[8] == 1 {
            if stream.read(&mut [0; 1])? != 0 {
                return Err(invalid());
            }
            return Ok((0, None));
        }
        if id == [0; 32] {
            return Err(invalid());
        }
        let count = match header[8] {
            1 => 0,
            2 => 2,
            3 => 1,
            _ => return Err(invalid()),
        };
        let mut anchors = Vec::with_capacity(count);
        for _ in 0..count {
            let mut b = [0; SIZE];
            stream.read_exact(&mut b)?;
            let a = decode(&b)?;
            if !self.valid(&a, &id) {
                return Err(invalid());
            }
            anchors.push(a);
        }
        if stream.read(&mut [0; 1])? != 0 {
            return Err(invalid());
        }
        let current = self.load(&id)?;
        match header[8] {
            1 => Ok((u8::from(current.is_some()), current)),
            3 => {
                let a = &anchors[0];
                if a.count != 1 || a.stage != SagaStage::Observed {
                    return Err(invalid());
                }
                if current.is_some() {
                    return Ok((0, None));
                }
                self.persist(a)?;
                Ok((1, None))
            }
            2 => {
                let old = &anchors[0];
                let next = &anchors[1];
                if old.initial != next.initial
                    || old.count.checked_add(1) != Some(next.count)
                    || !allowed(old.stage, next.stage)
                    || old.head == next.head
                {
                    return Err(invalid());
                }
                if current.as_ref() != Some(old) {
                    return Ok((0, None));
                }
                self.persist(next)?;
                Ok((1, None))
            }
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        causal_saga::CausalSaga, causal_saga_consumption::AnchorCas,
        causal_saga_learning::TrustedAnchorProvisioning,
        external_anchor_client::ExternalAnchorClient,
    };
    use super::*;
    #[test]
    fn socket_cas_conflict_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let key = [8; 32];
        let timeout = Duration::from_secs(2);
        let mut server =
            AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        assert!(AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).is_err());
        let socket = dir.path().join("a.sock");
        let listener = server.bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            for _ in 0..5 {
                server.serve_one(&listener).unwrap();
            }
        });
        let client = ExternalAnchorClient::new(socket.clone(), uid, key, timeout).unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        saga.append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        let old = saga.anchor(&key).unwrap();
        saga.append(SagaStage::Proposed, [3; 32], [4; 32], [9; 32])
            .unwrap();
        let next = saga.anchor(&key).unwrap();
        assert!(client.insert_if_absent(&old).unwrap());
        assert!(!client.insert_if_absent(&old).unwrap());
        assert!(client.compare_exchange(&old, &next).unwrap());
        assert!(!client.compare_exchange(&old, &next).unwrap());
        assert_eq!(client.load(&[1; 32]).unwrap(), Some(next));
        worker.join().unwrap();
        let reopened = AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        assert_eq!(reopened.load(&[1; 32]).unwrap(), Some(next));
        fs::write(reopened.path(&[1; 32]), b"bad").unwrap();
        assert!(reopened.load(&[1; 32]).is_err());
    }

    #[test]
    fn authority_lineage_is_durable_and_key_bound() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let key = [4; 32];
        let authority = AnchorAuthority::open(
            dir.path().to_path_buf(),
            key,
            unsafe { libc::geteuid() },
            Duration::from_secs(1),
        )
        .unwrap();
        let lineage = authority.lineage();
        assert_ne!(lineage, [0; 32]);
        drop(authority);
        let reopened = AnchorAuthority::open(
            dir.path().to_path_buf(),
            key,
            unsafe { libc::geteuid() },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(reopened.lineage(), lineage);
        drop(reopened);
        assert!(AnchorAuthority::open(
            dir.path().to_path_buf(),
            [5; 32],
            unsafe { libc::geteuid() },
            Duration::from_secs(1),
        )
        .is_err());
    }

    #[test]
    fn explicit_lineage_probe_and_legacy_zero_identity_probe() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let key = [6; 32];
        let timeout = Duration::from_secs(2);
        let mut authority =
            AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        let expected_lineage = authority.lineage();
        let socket = dir.path().join("probe.sock");
        let listener = authority.bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            authority.serve_one(&listener).unwrap();
            authority.serve_one(&listener).unwrap();
            authority.serve_one(&listener).unwrap();
        });
        let client = ExternalAnchorClient::new(socket, uid, key, timeout).unwrap();
        assert_eq!(client.load(&[0; 32]).unwrap(), None);
        assert_eq!(client.probe().unwrap(), expected_lineage);
        let wrong_key =
            ExternalAnchorClient::new(dir.path().join("probe.sock"), uid, [7; 32], timeout)
                .unwrap();
        assert!(wrong_key.load(&[0; 32]).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn lost_cas_ack_is_ambiguous_then_resolves_from_authority() {
        use super::super::external_anchor_client::{AnchorClientError, CasResolution};
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let key = [8; 32];
        let timeout = Duration::from_secs(2);
        let mut authority =
            AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        let socket = dir.path().join("ambiguous.sock");
        let listener = authority.bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            authority.serve_one(&listener).unwrap(); // provisioning
            let (mut stream, _) = listener.accept().unwrap();
            let result = authority.handle(&mut stream).unwrap(); // CAS commits
            assert_eq!(result.0, 1);
            drop(stream); // simulate lost acknowledgement after durable commit
            authority.serve_one(&listener).unwrap(); // reconciliation load
        });
        let client = ExternalAnchorClient::new(socket, uid, key, timeout).unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        saga.append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        let old = saga.anchor(&key).unwrap();
        saga.append(SagaStage::Proposed, [3; 32], [4; 32], [9; 32])
            .unwrap();
        let next = saga.anchor(&key).unwrap();
        assert!(client.insert_if_absent(&old).unwrap());
        assert!(matches!(
            client.compare_exchange(&old, &next),
            Err(AnchorClientError::Ambiguous { .. })
        ));
        assert_eq!(
            client.resolve_compare_exchange(&old, &next),
            CasResolution::Committed
        );
        worker.join().unwrap();
    }

    #[test]
    fn lost_cas_before_mutation_resolves_not_committed() {
        use super::super::external_anchor_client::{AnchorClientError, CasResolution};
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let key = [8; 32];
        let timeout = Duration::from_secs(2);
        let mut authority =
            AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        let socket = dir.path().join("not-committed.sock");
        let listener = authority.bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            authority.serve_one(&listener).unwrap();
            let (stream, _) = listener.accept().unwrap();
            drop(stream); // request was never applied; acknowledgement also absent
            authority.serve_one(&listener).unwrap();
        });
        let client = ExternalAnchorClient::new(socket, uid, key, timeout).unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        saga.append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        let old = saga.anchor(&key).unwrap();
        saga.append(SagaStage::Proposed, [3; 32], [4; 32], [9; 32])
            .unwrap();
        let next = saga.anchor(&key).unwrap();
        assert!(client.insert_if_absent(&old).unwrap());
        assert!(matches!(
            client.compare_exchange(&old, &next),
            Err(AnchorClientError::Ambiguous { .. })
        ));
        assert_eq!(
            client.resolve_compare_exchange(&old, &next),
            CasResolution::NotCommitted
        );
        worker.join().unwrap();
    }

    #[test]
    fn concurrent_competing_cas_has_exactly_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let key = [8; 32];
        let timeout = Duration::from_secs(2);
        let mut authority =
            AnchorAuthority::open(dir.path().to_path_buf(), key, uid, timeout).unwrap();
        let socket = dir.path().join("concurrent.sock");
        let listener = authority.bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            for _ in 0..3 {
                authority.serve_one(&listener).unwrap();
            }
        });
        let client = ExternalAnchorClient::new(socket.clone(), uid, key, timeout).unwrap();
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        saga.append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        let old = saga.anchor(&key).unwrap();
        assert!(client.insert_if_absent(&old).unwrap());
        saga.append(SagaStage::Proposed, [3; 32], [4; 32], [9; 32])
            .unwrap();
        let left = saga.anchor(&key).unwrap();
        let mut competing = CausalSaga::new([1; 32], [2; 32]).unwrap();
        competing
            .append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        competing
            .append(SagaStage::Proposed, [3; 32], [5; 32], [10; 32])
            .unwrap();
        let right = competing.anchor(&key).unwrap();
        let a = ExternalAnchorClient::new(socket.clone(), uid, key, timeout).unwrap();
        let b = ExternalAnchorClient::new(socket, uid, key, timeout).unwrap();
        let first = std::thread::spawn(move || a.compare_exchange(&old, &left).unwrap());
        let second = std::thread::spawn(move || b.compare_exchange(&old, &right).unwrap());
        let winners = usize::from(first.join().unwrap()) + usize::from(second.join().unwrap());
        worker.join().unwrap();
        assert_eq!(winners, 1);
    }
}
