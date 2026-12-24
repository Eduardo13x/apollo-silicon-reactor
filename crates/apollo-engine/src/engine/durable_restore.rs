//! Pre-authorized, single-use process restoration capabilities.
//! The capability is written before SIGSTOP and is bound to the exact PID birth.
use super::{
    action_types::RootAction,
    causal_saga::{hmac, Digest},
    proof_chain::sha256,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_CAPABILITY_BYTES: usize = 1_048_576;
const GUARDIAN_DOMAIN: &[u8] = b"apollo/guardian-mechanical/v1\0";
const GUARDIAN_TTL_MS: u64 = 2_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Capability {
    version: u8,
    freeze_digest: Digest,
    freeze_bytes: Vec<u8>,
    restore_bytes: Vec<u8>,
    /// Typed action snapshots accompany the exact RootAction bytes.
    /// Optional only so old v1 files remain rejectable without guessing.
    #[serde(default)]
    freeze_action: Option<RootAction>,
    #[serde(default)]
    restore_action: Option<RootAction>,
    guardian_evidence: Vec<u8>,
}

fn path(directory: &Path, pid: u32, sec: u64, usec: u64) -> PathBuf {
    directory.join(format!("restore-{pid}-{sec}-{usec}.cap"))
}

fn claimed_path(source: &Path) -> PathBuf {
    source.with_extension("claimed")
}

fn safe_directory(directory: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe restoration capability directory",
        ));
    }
    Ok(())
}

fn action_target_key(action: &RootAction) -> Option<u64> {
    action
        .identity_fields()
        .map(|(pid, _, sec, usec)| (u64::from(pid) << 32) ^ sec.rotate_left(13) ^ usec)
}

fn action_fingerprint(action: &RootAction) -> Option<u64> {
    let target = action_target_key(action)?;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in action.action_class().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    Some(hash ^ target)
}

#[derive(Debug, Clone, Copy)]
struct GuardianClaim {
    monotonic_ms: u64,
    expires_at_ms: u64,
    target_key: u64,
    action_key: u64,
    risk: u8,
    purpose: u8,
}

fn verify_guardian(
    evidence: &[u8],
    action: &RootAction,
    risk: u8,
    purpose: u8,
    key: &Digest,
) -> std::io::Result<GuardianClaim> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid authenticated guardian evidence",
        )
    };
    if evidence.len() < GUARDIAN_DOMAIN.len() + 7 * 8 + 2 + 32 {
        return Err(invalid());
    }
    let body_len = evidence.len() - 32;
    let (body, tag) = evidence.split_at(body_len);
    let expected = hmac(key, body);
    if tag
        .iter()
        .zip(expected.iter())
        .fold(0u8, |v, (a, b)| v | (a ^ b))
        != 0
        || !body.starts_with(GUARDIAN_DOMAIN)
    {
        return Err(invalid());
    }
    let mut offset = GUARDIAN_DOMAIN.len();
    let mut values = [0u64; 7];
    for value in &mut values {
        let end = offset + 8;
        *value = u64::from_be_bytes(
            body.get(offset..end)
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?,
        );
        offset = end;
    }
    let actual_risk = *body.get(offset).ok_or_else(invalid)?;
    let actual_purpose = *body.get(offset + 1).ok_or_else(invalid)?;
    offset += 2;
    let expected_action = action.canonical_bytes();
    if actual_risk != risk
        || actual_purpose != purpose
        || body.get(offset..) != Some(expected_action.as_slice())
        || values[6] <= values[3]
        || values[6].saturating_sub(values[3]) > GUARDIAN_TTL_MS
        || Some(values[4]) != action_target_key(action)
        || Some(values[5]) != action_fingerprint(action)
    {
        return Err(invalid());
    }
    Ok(GuardianClaim {
        monotonic_ms: values[3],
        expires_at_ms: values[6],
        target_key: values[4],
        action_key: values[5],
        risk: actual_risk,
        purpose: actual_purpose,
    })
}

pub fn provision(
    directory: &Path,
    freeze: &RootAction,
    restore: &RootAction,
    guardian_evidence: Vec<u8>,
    key: &Digest,
) -> std::io::Result<()> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid restoration capability",
        )
    };
    safe_directory(directory)?;
    if *key == [0; 32] {
        return Err(invalid());
    }
    let (pid, sec, usec, name) = match freeze {
        RootAction::FreezeProcess {
            pid,
            name,
            start_sec,
            start_usec,
            ..
        } => (*pid, *start_sec, *start_usec, name),
        _ => return Err(invalid()),
    };
    let (rpid, rsec, rusec, rname) = match restore {
        RootAction::UnfreezeProcess {
            pid,
            name,
            start_sec,
            start_usec,
            ..
        } => (*pid, *start_sec, *start_usec, name),
        _ => return Err(invalid()),
    };
    if pid == 0
        || sec == 0
        || usec >= 1_000_000
        || (pid, sec, usec, name) != (rpid, rsec, rusec, rname)
        || guardian_evidence.is_empty()
    {
        return Err(invalid());
    }
    verify_guardian(&guardian_evidence, freeze, 2, 0, key)?;
    let freeze_bytes = freeze.canonical_bytes();
    let capability = Capability {
        version: 2,
        freeze_digest: sha256(&freeze_bytes),
        freeze_bytes,
        restore_bytes: restore.canonical_bytes(),
        freeze_action: Some(freeze.clone()),
        restore_action: Some(restore.clone()),
        guardian_evidence,
    };
    let body = super::canonical_binary::encode(&capability).map_err(|_| invalid())?;
    if super::canonical_binary_decode::decode::<Capability>(&body)
        .ok()
        .is_none_or(|decoded| {
            decoded.freeze_bytes != capability.freeze_bytes
                || decoded.restore_bytes != capability.restore_bytes
                || decoded
                    .freeze_action
                    .as_ref()
                    .map(RootAction::canonical_bytes)
                    != capability
                        .freeze_action
                        .as_ref()
                        .map(RootAction::canonical_bytes)
                || decoded
                    .restore_action
                    .as_ref()
                    .map(RootAction::canonical_bytes)
                    != capability
                        .restore_action
                        .as_ref()
                        .map(RootAction::canonical_bytes)
        })
    {
        return Err(invalid());
    }
    let mut bytes = body.clone();
    bytes.extend_from_slice(&hmac(key, &body));
    let target = path(directory, pid, sec, usec);
    if std::fs::symlink_metadata(claimed_path(&target)).is_ok() {
        return Err(invalid());
    }
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&target).map_err(|e| e.error)?;
    std::fs::File::open(directory)?.sync_all()
}

/// Atomically claims the pre-authorized capability. The durable claimed
/// tombstone is permanent, so a crash/retry cannot resurrect the capability.
/// The executor still verifies exact PID birth immediately before signaling.
pub fn claim(
    directory: &Path,
    restore: &RootAction,
    current_guardian: &[u8],
    now_ms: u64,
    key: &Digest,
) -> std::io::Result<()> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "restoration capability rejected",
        )
    };
    let (pid, sec, usec) = match restore {
        RootAction::UnfreezeProcess {
            pid,
            start_sec,
            start_usec,
            ..
        } => (*pid, *start_sec, *start_usec),
        _ => return Err(invalid()),
    };
    safe_directory(directory)?;
    if pid == 0 || sec == 0 || usec >= 1_000_000 || *key == [0; 32] || current_guardian.is_empty() {
        return Err(invalid());
    }
    let source = path(directory, pid, sec, usec);
    let mut bytes = Vec::new();
    let mut source_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&source)?;
    let metadata = source_file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > MAX_CAPABILITY_BYTES as u64
    {
        return Err(invalid());
    }
    Read::by_ref(&mut source_file)
        .take((MAX_CAPABILITY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() < 32 || bytes.len() > MAX_CAPABILITY_BYTES {
        return Err(invalid());
    }
    let tag = bytes.split_off(bytes.len() - 32);
    let expected = hmac(key, &bytes);
    if tag
        .iter()
        .zip(expected.iter())
        .fold(0u8, |v, (a, b)| v | (a ^ b))
        != 0
    {
        return Err(invalid());
    }
    // Versioned binary contract: pre-existing local JSON credentials are not
    // silently promoted to a present-day recoverable authority.
    let capability: Capability =
        super::canonical_binary_decode::decode(&bytes).map_err(|_| invalid())?;
    let authorized = capability.restore_action.as_ref().ok_or_else(invalid)?;
    let frozen = capability.freeze_action.as_ref().ok_or_else(invalid)?;
    let paired_identity = matches!((frozen, authorized),
        (RootAction::FreezeProcess { pid: fp, name: fnm, start_sec: fs, start_usec: fu, .. },
         RootAction::UnfreezeProcess { pid: rp, name: rnm, start_sec: rs, start_usec: ru, .. })
         if fp == rp && fnm == rnm && fs == rs && fu == ru
             && *fp == pid && *fs == sec && *fu == usec && *fs > 0 && *fu < 1_000_000);
    let stored_guardian = verify_guardian(&capability.guardian_evidence, frozen, 2, 0, key)?;
    let live_guardian = verify_guardian(current_guardian, restore, 0, 1, key)?;
    if capability.version != 2
        || !paired_identity
        || authorized.canonical_bytes() != restore.canonical_bytes()
        || frozen.canonical_bytes() != capability.freeze_bytes
        || capability.restore_bytes != restore.canonical_bytes()
        || sha256(&capability.freeze_bytes) != capability.freeze_digest
        || stored_guardian.target_key != live_guardian.target_key
        || stored_guardian.action_key != action_fingerprint(frozen).ok_or_else(invalid)?
        || live_guardian.action_key != action_fingerprint(restore).ok_or_else(invalid)?
        || stored_guardian.risk != 2
        || stored_guardian.purpose != 0
        || live_guardian.risk != 0
        || live_guardian.purpose != 1
        || now_ms < live_guardian.monotonic_ms
        || now_ms > live_guardian.expires_at_ms
        || now_ms.saturating_sub(live_guardian.monotonic_ms) > GUARDIAN_TTL_MS
    {
        return Err(invalid());
    }
    let claimed = claimed_path(&source);
    // Persist the no-replace tombstone before unlinking the source. A crash
    // can leave an unclaimed source or a permanent claim, never a replayable
    // successful claim.
    std::fs::hard_link(&source, &claimed)?;
    let claimed_metadata = std::fs::symlink_metadata(&claimed)?;
    if claimed_metadata.dev() != metadata.dev() || claimed_metadata.ino() != metadata.ino() {
        return Err(invalid());
    }
    File::open(directory)?.sync_all()?;
    std::fs::remove_file(&source)?;
    File::open(directory)?.sync_all()
}

/// Load the exact preauthorized restore action bound to this PID birth.
/// Historical JSON capabilities and missing files are rejected.
pub fn load_restore_action(
    directory: &Path,
    pid: u32,
    start_sec: u64,
    start_usec: u64,
    key: &Digest,
) -> std::io::Result<RootAction> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "restoration capability rejected",
        )
    };
    safe_directory(directory)?;
    if pid == 0 || start_sec == 0 || start_usec >= 1_000_000 || *key == [0; 32] {
        return Err(invalid());
    }
    let source = path(directory, pid, start_sec, start_usec);
    let mut bytes = Vec::new();
    let mut source_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&source)?;
    let metadata = source_file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > MAX_CAPABILITY_BYTES as u64
    {
        return Err(invalid());
    }
    Read::by_ref(&mut source_file)
        .take((MAX_CAPABILITY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() < 32 || bytes.len() > MAX_CAPABILITY_BYTES {
        return Err(invalid());
    }
    let tag = bytes.split_off(bytes.len() - 32);
    let expected = hmac(key, &bytes);
    if tag
        .iter()
        .zip(expected.iter())
        .fold(0u8, |v, (a, b)| v | (a ^ b))
        != 0
    {
        return Err(invalid());
    }
    let capability: Capability =
        super::canonical_binary_decode::decode(&bytes).map_err(|_| invalid())?;
    let restore = capability.restore_action.ok_or_else(invalid)?;
    match &restore {
        RootAction::UnfreezeProcess {
            pid: restore_pid,
            start_sec: restore_sec,
            start_usec: restore_usec,
            ..
        } if *restore_pid == pid
            && *restore_sec == start_sec
            && *restore_usec == start_usec
            && capability.version == 2
            && capability.restore_bytes == restore.canonical_bytes() =>
        {
            Ok(restore)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }
    fn guardian(action: &RootAction, risk: u8, purpose: u8, key: &Digest) -> Vec<u8> {
        let mut bytes = GUARDIAN_DOMAIN.to_vec();
        let target = action_target_key(action).unwrap();
        let fingerprint = action_fingerprint(action).unwrap();
        for value in [7u64, 11, 13, 100, target, fingerprint, 2_100] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.push(risk);
        bytes.push(purpose);
        bytes.extend_from_slice(&action.canonical_bytes());
        let tag = hmac(key, &bytes);
        bytes.extend_from_slice(&tag);
        bytes
    }
    fn pair(sec: u64, usec: u64) -> (RootAction, RootAction) {
        (
            RootAction::FreezeProcess {
                pid: 77,
                name: "worker".into(),
                reason: "pressure".into(),
                decision_reason: crate::engine::audit_types::DecisionReason::CausalInference,
                start_sec: sec,
                start_usec: usec,
            },
            RootAction::UnfreezeProcess {
                pid: 77,
                name: "worker".into(),
                reason: "recovery".into(),
                decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
                start_sec: sec,
                start_usec: usec,
            },
        )
    }
    #[test]
    fn capability_is_identity_bound_and_single_use() {
        let dir = private_dir();
        let key = [9; 32];
        let (freeze, restore) = pair(10, 20);
        let freeze_evidence = guardian(&freeze, 2, 0, &key);
        provision(dir.path(), &freeze, &restore, freeze_evidence, &key).unwrap();
        let (_, wrong) = pair(10, 21);
        let current = guardian(&restore, 0, 1, &key);
        assert!(claim(dir.path(), &wrong, &current, 100, &key).is_err());
        assert!(claim(dir.path(), &restore, b"wrong guardian", 100, &key).is_err());
        claim(dir.path(), &restore, &current, 100, &key).unwrap();
        assert!(claim(dir.path(), &restore, &current, 100, &key).is_err());
    }
    #[test]
    fn mismatched_pid_or_missing_guardian_never_provisions() {
        let dir = private_dir();
        let key = [3; 32];
        let (freeze, mut restore) = pair(1, 2);
        if let RootAction::UnfreezeProcess { pid, .. } = &mut restore {
            *pid = 78;
        }
        assert!(provision(dir.path(), &freeze, &restore, b"guardian".to_vec(), &key).is_err());
        let (_, restore) = pair(1, 2);
        assert!(provision(dir.path(), &freeze, &restore, Vec::new(), &key).is_err());
    }

    #[test]
    fn exact_process_name_pid_and_start_stamp_are_required() {
        let dir = private_dir();
        let key = [5; 32];
        let (freeze, restore) = pair(10, 20);
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        let current = guardian(&restore, 0, 1, &key);
        let (_, mut wrong_name) = pair(10, 20);
        if let RootAction::UnfreezeProcess { name, .. } = &mut wrong_name {
            *name = "other".into();
        }
        assert!(claim(dir.path(), &wrong_name, &current, 100, &key).is_err());
        let (_, wrong_usec) = pair(10, 21);
        assert!(claim(dir.path(), &wrong_usec, &current, 100, &key).is_err());
        let (_, mut wrong_pid) = pair(10, 20);
        if let RootAction::UnfreezeProcess { pid, .. } = &mut wrong_pid {
            *pid += 1;
        }
        assert!(claim(dir.path(), &wrong_pid, &current, 100, &key).is_err());
        claim(dir.path(), &restore, &current, 100, &key).unwrap();
    }

    #[test]
    fn guardian_claim_is_mac_bound_purpose_bound_and_time_bounded() {
        let dir = private_dir();
        let key = [6; 32];
        let (freeze, restore) = pair(10, 20);
        let mut bad_saved = guardian(&freeze, 2, 0, &key);
        let last = bad_saved.len() - 1;
        bad_saved[last] ^= 1;
        assert!(provision(dir.path(), &freeze, &restore, bad_saved, &key).is_err());
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 2, 0, &key),
            100,
            &key
        )
        .is_err());
        let mut stale = GUARDIAN_DOMAIN.to_vec();
        for value in [
            7u64,
            11,
            13,
            100,
            action_target_key(&restore).unwrap(),
            action_fingerprint(&restore).unwrap(),
            5_000,
        ] {
            stale.extend_from_slice(&value.to_be_bytes());
        }
        stale.push(0);
        stale.push(1);
        stale.extend_from_slice(&restore.canonical_bytes());
        stale.extend_from_slice(&hmac(&key, &stale));
        assert!(claim(dir.path(), &restore, &stale, 100, &key).is_err());
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            2_101,
            &key
        )
        .is_err());
        claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key,
        )
        .unwrap();
    }

    #[test]
    fn durable_claim_tombstone_survives_crash_between_link_and_unlink() {
        let dir = private_dir();
        let key = [7; 32];
        let (freeze, restore) = pair(10, 20);
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        let source = path(dir.path(), 77, 10, 20);
        let claimed = claimed_path(&source);
        std::fs::hard_link(&source, &claimed).unwrap();
        File::open(dir.path()).unwrap().sync_all().unwrap();
        // Simulate process death after durable claim marker but before source unlink.
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key
        )
        .is_err());
        assert!(source.exists());
        std::fs::remove_file(&source).unwrap();
        File::open(dir.path()).unwrap().sync_all().unwrap();
        // Simulate death after source unlink: the tombstone remains authoritative.
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key
        )
        .is_err());
        assert!(claimed.exists());
    }

    #[test]
    fn capability_recovers_after_cas_commit_before_restore_without_replaying() {
        let dir = private_dir();
        let key = [12; 32];
        let (freeze, restore) = pair(10, 20);
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        // Model the durable CAS having committed while the process crashed
        // before the restore effect. No process is signalled by this test.
        let cas_commit = dir.path().join("cas-committed.test-marker");
        let mut marker = File::create(&cas_commit).unwrap();
        marker.write_all(&restore.canonical_bytes()).unwrap();
        marker.sync_all().unwrap();
        File::open(dir.path()).unwrap().sync_all().unwrap();
        drop(marker);
        let current_guardian = guardian(&restore, 0, 1, &key);
        // New process/retry: the independently provisioned capability still
        // authorizes exactly one restore for the same PID birth.
        claim(dir.path(), &restore, &current_guardian, 100, &key).unwrap();
        assert!(claim(dir.path(), &restore, &current_guardian, 100, &key).is_err());
        assert!(claimed_path(&path(dir.path(), 77, 10, 20)).exists());
    }

    #[test]
    fn guardian_evidence_cannot_be_replayed_for_a_different_key() {
        let dir = private_dir();
        let key = [8; 32];
        let wrong_key = [9; 32];
        let (freeze, restore) = pair(10, 20);
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &wrong_key
        )
        .is_err());
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key
        )
        .is_ok());
    }

    #[test]
    fn unsafe_directory_or_capability_metadata_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_dir();
        let key = [10; 32];
        let (freeze, restore) = pair(10, 20);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key
        )
        .is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        let source = path(dir.path(), 77, 10, 20);
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key
        )
        .is_err());
        assert!(
            source.exists(),
            "rejected capability remains available for safe operator review"
        );
    }

    #[test]
    fn capability_symlink_is_never_followed() {
        let dir = private_dir();
        let key = [11; 32];
        let (freeze, restore) = pair(10, 20);
        provision(
            dir.path(),
            &freeze,
            &restore,
            guardian(&freeze, 2, 0, &key),
            &key,
        )
        .unwrap();
        let source = path(dir.path(), 77, 10, 20);
        let backup = dir.path().join("capability.backup");
        std::fs::rename(&source, &backup).unwrap();
        std::os::unix::fs::symlink(&backup, &source).unwrap();
        assert!(claim(
            dir.path(),
            &restore,
            &guardian(&restore, 0, 1, &key),
            100,
            &key
        )
        .is_err());
        assert!(backup.exists());
    }
}
