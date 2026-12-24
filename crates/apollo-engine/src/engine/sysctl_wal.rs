//! Bounded write-ahead undo for the numeric sysctl worker. This module
//! never talks to the kernel settings interface; recovery receives read/write
//! adapters from the same guarded worker that performs normal mutations.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::policy_store::write_json_transactional;
use super::safety::allowlisted_sysctls_with_ranges;
use super::sysctl_direct::{NumericSysctlValue, NumericSysctlWidth};
use super::types::HardPath;

const SCHEMA: u8 = 1;
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: u64 = 32 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    pub key: String,
    original: i64,
    before: i64,
    requested: i64,
    width_bytes: u8,
}

impl Intent {
    pub(super) fn new(
        key: &str,
        original: i64,
        before: NumericSysctlValue,
        requested: i64,
    ) -> Self {
        Self {
            key: key.to_owned(),
            original,
            before: before.value,
            requested,
            width_bytes: match before.width {
                NumericSysctlWidth::I32 => 4,
                NumericSysctlWidth::I64 => 8,
            },
        }
    }

    pub(super) fn original(&self) -> i64 {
        self.original
    }

    // Only call after validation against the current allowlist and width.
    fn width(&self) -> NumericSysctlWidth {
        if self.width_bytes == 4 {
            NumericSysctlWidth::I32
        } else {
            NumericSysctlWidth::I64
        }
    }

    pub(super) fn matches_request(&self, value: NumericSysctlValue) -> bool {
        self.requested == value.value && self.width() == value.width
    }

    fn validate(&self) -> io::Result<()> {
        let range = allowlisted_sysctls_with_ranges()
            .into_iter()
            .find(|range| range.key == self.key)
            .ok_or_else(|| invalid("sysctl WAL key is not allowlisted"))?;
        if !matches!(self.width_bytes, 4 | 8)
            || self.before == self.requested
            || ![self.original, self.before, self.requested]
                .into_iter()
                .all(|value| {
                    (range.min..=range.max).contains(&value)
                        && (self.width_bytes != 4 || i32::try_from(value).is_ok())
                })
        {
            return Err(invalid("sysctl WAL preimage, value, or width is invalid"));
        }
        Ok(())
    }

    pub(super) fn recover(
        &self,
        mut live: impl FnMut() -> bool,
        mut read: impl FnMut() -> Option<NumericSysctlValue>,
        mut write: impl FnMut(i64, NumericSysctlWidth) -> Result<(), i32>,
    ) -> Recovery {
        if !live() {
            return Recovery::Pending;
        }
        let Some(value) = read().filter(|value| value.width == self.width()) else {
            return Recovery::Pending;
        };
        if value.value == self.original {
            return Recovery::AlreadyOriginal;
        }
        if value.value != self.before && value.value != self.requested {
            return Recovery::Superseded;
        }
        // Recheck immediately before the write. The kernel does not offer an
        // atomic compare-and-set or writer identity for these values.
        if read() != Some(value) || !live() {
            return Recovery::Pending;
        }
        let original = NumericSysctlValue {
            value: self.original,
            width: value.width,
        };
        if write(original.value, original.width).is_ok() && read() == Some(original) {
            Recovery::Restored
        } else {
            Recovery::Pending
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    AlreadyOriginal,
    Superseded,
    Restored,
    Pending,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: u8,
    boot: u64,
    entries: Vec<Intent>,
}

impl Document {
    fn empty(boot: u64) -> Self {
        Self {
            schema: SCHEMA,
            boot,
            entries: Vec::new(),
        }
    }

    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA || self.boot == 0 || self.entries.len() > MAX_ENTRIES {
            return Err(invalid("invalid sysctl WAL schema, boot, or capacity"));
        }
        let mut keys = std::collections::HashSet::new();
        for intent in &self.entries {
            intent.validate()?;
            if !keys.insert(&intent.key) {
                return Err(invalid("duplicate sysctl WAL key"));
            }
        }
        Ok(())
    }
}

fn check_private(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(invalid("expected a private sysctl WAL owned by the worker"));
    }
    Ok(())
}

fn load(path: &Path, boot: u64) -> io::Result<Document> {
    if boot == 0 {
        return Err(invalid("missing sysctl WAL boot identity"));
    }
    HardPath::verify_no_symlink(path).map_err(io::Error::other)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // The checkpoint writer replaces this path atomically. A lone
            // previous generation must never be resurrected as authority.
            let previous = path.with_extension("json.previous");
            match fs::symlink_metadata(previous) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(invalid("sysctl WAL primary missing")),
            }
            return Ok(Document::empty(boot));
        }
        Err(error) => return Err(error),
    };
    check_private(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("sysctl WAL byte limit exceeded"));
    }
    let document: Document = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    document.validate()?;
    Ok(if document.boot == boot {
        document
    } else {
        Document::empty(boot)
    })
}

pub(super) fn host_path_and_boot() -> io::Result<(PathBuf, u64)> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let boot = super::daemon_helpers::system_boot_session()
        .map(|(boot, _)| boot)
        .ok_or_else(|| invalid("no verified boot identity for sysctl WAL"))?;
    let path = Path::new(super::daemon_helpers::learned_state_path())
        .with_file_name("apollo_sysctl_undo_wal.json");
    Ok((path, boot))
}

pub(super) fn host_recovery_entries() -> io::Result<Vec<Intent>> {
    let (path, boot) = host_path_and_boot()?;
    Ok(load(&path, boot)?.entries)
}

pub(super) struct Wal {
    path: PathBuf,
    document: Document,
    _exclusive: File,
}

impl Wal {
    pub(super) fn open(path: PathBuf, boot: u64) -> io::Result<Self> {
        let lock_path = path.with_extension("lock");
        HardPath::verify_no_symlink(&lock_path).map_err(io::Error::other)?;
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock_path)?;
        check_private(&lock)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let document = load(&path, boot)?;
        Ok(Self {
            path,
            document,
            _exclusive: lock,
        })
    }

    pub(super) fn entry(&self, key: &str) -> Option<Intent> {
        self.document
            .entries
            .iter()
            .find(|intent| intent.key == key)
            .cloned()
    }

    pub(super) fn reload(&mut self, boot: u64) -> io::Result<()> {
        self.document = load(&self.path, boot)?;
        Ok(())
    }

    pub(super) fn replace(&mut self, key: &str, entry: Option<Intent>) -> io::Result<()> {
        let mut next = self.document.clone();
        next.entries.retain(|item| item.key != key);
        if let Some(entry) = entry {
            if entry.key != key {
                return Err(invalid("sysctl WAL key mismatch"));
            }
            next.entries.push(entry);
        }
        next.validate()?;
        if serde_json::to_vec_pretty(&next)
            .map_err(io::Error::other)?
            .len() as u64
            > MAX_BYTES
        {
            return Err(invalid("sysctl WAL would exceed byte limit"));
        }
        write_json_transactional(&self.path, &next, Some(0o600))?;
        self.document = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "net.inet.tcp.delayed_ack";

    fn intent() -> Intent {
        Intent::new(
            KEY,
            1,
            NumericSysctlValue {
                value: 1,
                width: NumericSysctlWidth::I32,
            },
            2,
        )
    }

    #[test]
    fn sysctl_wal_is_private_bounded_and_not_replayed_across_boots() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("undo.json");
        {
            let mut wal = Wal::open(path.clone(), 1).unwrap();
            assert!(Wal::open(path.clone(), 1).is_err(), "one writer per WAL");
            wal.replace(KEY, Some(intent())).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        let contents = fs::read(&path).unwrap();
        assert_eq!(load(&path, 1).unwrap().entries, vec![intent()]);
        assert!(load(&path, 2).unwrap().entries.is_empty());
        assert_eq!(fs::read(&path).unwrap(), contents);
        assert!(load(&path, 0).is_err());
        let mut invalid = intent();
        invalid.width_bytes = 2;
        assert!(Wal::open(path.clone(), 1)
            .unwrap()
            .replace(KEY, Some(invalid))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), contents);
        let mut invalid = intent();
        invalid.original = i64::MAX;
        assert!(Wal::open(path.clone(), 1)
            .unwrap()
            .replace(KEY, Some(invalid))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), contents);
    }

    #[test]
    fn sysctl_wal_rejects_corruption_oversize_links_and_missing_primary() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("undo.json");
        let mut wal = Wal::open(path.clone(), 1).unwrap();
        wal.replace(KEY, Some(intent())).unwrap();
        wal.replace(KEY, Some(intent())).unwrap();
        drop(wal);
        let alias = dir.path().join("alias.json");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(load(&alias, 1).is_err());
        fs::write(&path, [0xff]).unwrap();
        assert!(
            Wal::open(path.clone(), 1).is_err(),
            "never fall back to the older WAL"
        );
        fs::write(&path, vec![0; MAX_BYTES as usize + 1]).unwrap();
        assert!(Wal::open(path.clone(), 1).is_err());
        fs::rename(&path, dir.path().join("damaged.json")).unwrap();
        assert!(
            Wal::open(path, 1).is_err(),
            "a lone backup is not a fresh WAL"
        );
    }

    #[test]
    fn sysctl_wal_recovery_withholds_unknown_moved_or_wrong_width_values() {
        let entry = intent();
        let case = |read, live| entry.recover(|| live, || read, |_, _| panic!("no physical write"));
        assert_eq!(case(None, true), Recovery::Pending);
        let val = |value, width| Some(NumericSysctlValue { value, width });
        assert_eq!(
            case(val(2, NumericSysctlWidth::I64), true),
            Recovery::Pending
        );
        assert_eq!(
            case(val(2, NumericSysctlWidth::I32), false),
            Recovery::Pending
        );
        assert_eq!(
            case(val(3, NumericSysctlWidth::I32), true),
            Recovery::Superseded
        );
        assert_eq!(
            case(val(1, NumericSysctlWidth::I32), true),
            Recovery::AlreadyOriginal
        );
        let mut samples = [
            val(2, NumericSysctlWidth::I32),
            val(3, NumericSysctlWidth::I32),
        ]
        .into_iter();
        assert_eq!(
            entry.recover(
                || true,
                || samples.next().flatten(),
                |_, _| panic!("value moved before write")
            ),
            Recovery::Pending
        );
    }
}
