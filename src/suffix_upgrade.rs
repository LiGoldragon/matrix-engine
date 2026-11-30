//! Moving a store from the file ending `.memory` to the file ending `.matrix`.
//!
//! Before it was named Matrix the format's files ended `.memory`. An open of
//! a path ending `.matrix` that finds no such file, and beside it the file
//! of the same stem ending `.memory`, upgrades that file into place: the
//! bytes are the same store, so the upgrade is a copy, made under a fence.
//!
//! The fence is an exclusive `flock` on the legacy file, taken through a
//! read-only handle (`File::try_lock`, `flock(LOCK_EX | LOCK_NB)`). It is
//! the lock a memory-engine writer takes first when it opens the file: redb
//! takes the same whole-file lock through the same call before its byte-range
//! locks (`redb::tree_store::page_store::file_backend::optimized`,
//! `lock_legacy_file` and `lock_whole_file`). While the fence is held no old
//! writer opens the legacy file, and a legacy file an old writer holds is not
//! copied: the open is refused. The fence is held for the engine's whole
//! life and released when it drops.
//!
//! The legacy file is only ever opened read-only: its bytes, mode and times
//! are not changed. Once the `.matrix` file exists the legacy file is
//! never read again, only locked while it is present.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::open::OpenFault;
use crate::{Error, Result};

/// The file ending of a store this engine writes.
const MATRIX_ENDING: &str = "matrix";
/// The file ending of a store written before the format was named Matrix.
const LEGACY_ENDING: &str = "memory";
/// The ending of the file the copy is written to before it is renamed.
const TEMPORARY_ENDING: &str = "upgrading";

/// Where a failed upgrade failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuffixUpgradeStep {
    /// Opening the legacy file or taking its lock.
    Fence,
    /// Removing a temporary left by an interrupted earlier attempt.
    ClearStale,
    /// Writing the copy.
    Copy,
    /// Renaming the copy onto the `.matrix` path.
    Rename,
    /// Making the rename durable in the directory.
    SyncDirectory,
}

/// The store a `.matrix` path upgrades from: the file of the same stem
/// ending `.memory`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyStore {
    path: PathBuf,
}

impl LegacyStore {
    /// The legacy store beside a path ending `.matrix`; `None` for any
    /// other path, which opens as given.
    pub fn beside(matrix_path: &Path) -> Option<Self> {
        let ending = matrix_path.extension()?;
        (ending == MATRIX_ENDING).then(|| Self {
            path: matrix_path.with_extension(LEGACY_ENDING),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open the legacy file read-only, so that it is read without its
    /// access time changing where the platform allows. `None` when it is
    /// not there.
    fn open_read_only(&self, step: SuffixUpgradeStep) -> Result<Option<File>> {
        match AccessTimeKept::open(&self.path) {
            Ok(file) => Ok(Some(file)),
            Err(refusal) if refusal.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(refusal) => Err(Error::suffix_upgrade_io(&self.path, step, refusal)),
        }
    }

    /// Take the fence on the legacy file, if it is there: an exclusive
    /// lock held through a read-only handle until the fence drops.
    fn fence(&self) -> Result<Option<LegacyFence>> {
        let Some(file) = self.open_read_only(SuffixUpgradeStep::Fence)? else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(LegacyFence { file })),
            Err(TryLockError::WouldBlock) => Err(Error::LegacyStoreHeld {
                path: self.path.clone(),
            }),
            Err(TryLockError::Error(refusal)) => Err(Error::suffix_upgrade_io(
                &self.path,
                SuffixUpgradeStep::Fence,
                refusal,
            )),
        }
    }
}

/// The exclusive lock on a legacy file, held while the engine serves the
/// `.matrix` store beside it. Closing the handle releases the lock.
#[derive(Debug)]
pub(crate) struct LegacyFence {
    file: File,
}

/// What one upgrade did: the legacy file copied to the `.matrix` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuffixUpgrade {
    legacy: PathBuf,
    matrix: PathBuf,
    bytes: u64,
}

impl SuffixUpgrade {
    /// The `.memory` file the store was copied from; it is left as it was.
    pub fn legacy_path(&self) -> &Path {
        &self.legacy
    }

    /// The `.matrix` file the store was copied to.
    pub fn matrix_path(&self) -> &Path {
        &self.matrix
    }

    /// Bytes copied.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// What an open's suffix step leaves to the engine: the fence it holds for
/// its life and the upgrade it made, if it made one.
#[derive(Debug, Default)]
pub(crate) struct SuffixStep {
    pub(crate) fence: Option<LegacyFence>,
    pub(crate) upgrade: Option<SuffixUpgrade>,
}

impl SuffixStep {
    /// Fence the legacy file beside a `.matrix` path and, when the
    /// `.matrix` file does not exist yet, upgrade it into place.
    pub(crate) fn run(matrix_path: &Path, fault: Option<OpenFault>) -> Result<Self> {
        let Some(legacy) = LegacyStore::beside(matrix_path) else {
            return Ok(Self::default());
        };
        let Some(fence) = legacy.fence()? else {
            return Ok(Self::default());
        };
        let upgrade = if Self::exists(matrix_path)? {
            None
        } else {
            Some(Upgrade::new(&legacy, &fence, matrix_path, fault).carry_out()?)
        };
        Ok(Self {
            fence: Some(fence),
            upgrade,
        })
    }

    fn exists(path: &Path) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(refusal) if refusal.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(refusal) => Err(Error::suffix_upgrade_io(
                path,
                SuffixUpgradeStep::Rename,
                refusal,
            )),
        }
    }
}

/// One copy of a fenced legacy file onto its `.matrix` path.
struct Upgrade<'a> {
    legacy: &'a LegacyStore,
    fence: &'a LegacyFence,
    matrix: &'a Path,
    fault: Option<OpenFault>,
}

impl<'a> Upgrade<'a> {
    fn new(
        legacy: &'a LegacyStore,
        fence: &'a LegacyFence,
        matrix: &'a Path,
        fault: Option<OpenFault>,
    ) -> Self {
        Self {
            legacy,
            fence,
            matrix,
            fault,
        }
    }

    /// The copy's path: the `.matrix` path with the temporary ending
    /// appended, in the same directory so the rename is atomic.
    fn temporary(&self) -> PathBuf {
        let mut name = self.matrix.as_os_str().to_owned();
        name.push(".");
        name.push(TEMPORARY_ENDING);
        PathBuf::from(name)
    }

    fn carry_out(self) -> Result<SuffixUpgrade> {
        let temporary = self.temporary();
        self.clear_stale(&temporary)?;
        let bytes = self.write_copy(&temporary)?;
        self.interrupted_at(OpenFault::AfterUpgradeCopied)?;
        fs::rename(&temporary, self.matrix).map_err(|refusal| {
            Error::suffix_upgrade_io(self.matrix, SuffixUpgradeStep::Rename, refusal)
        })?;
        self.sync_directory()?;
        self.interrupted_at(OpenFault::AfterUpgradeRenamed)?;
        Ok(SuffixUpgrade {
            legacy: self.legacy.path().to_owned(),
            matrix: self.matrix.to_owned(),
            bytes,
        })
    }

    fn interrupted_at(&self, point: OpenFault) -> Result<()> {
        match self.fault {
            Some(fault) if fault == point => Err(Error::OpenInterrupted { fault }),
            _ => Ok(()),
        }
    }

    /// Remove the copy an interrupted earlier attempt left; the redo then
    /// starts from the legacy file.
    fn clear_stale(&self, temporary: &Path) -> Result<()> {
        match fs::remove_file(temporary) {
            Ok(()) => Ok(()),
            Err(refusal) if refusal.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(refusal) => Err(Error::suffix_upgrade_io(
                temporary,
                SuffixUpgradeStep::ClearStale,
                refusal,
            )),
        }
    }

    /// Copy the fenced legacy bytes to the temporary file and make them
    /// durable. The copy carries the legacy file's permissions.
    fn write_copy(&self, temporary: &Path) -> Result<u64> {
        let failed =
            |refusal| Error::suffix_upgrade_io(temporary, SuffixUpgradeStep::Copy, refusal);
        let mut source = &self.fence.file;
        let permissions = source.metadata().map_err(failed)?.permissions();
        let mut copy = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temporary)
            .map_err(failed)?;
        let bytes = io::copy(&mut source, &mut copy).map_err(failed)?;
        copy.set_permissions(permissions).map_err(failed)?;
        copy.sync_all().map_err(failed)?;
        Ok(bytes)
    }

    fn sync_directory(&self) -> Result<()> {
        let directory = match self.matrix.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|refusal| {
                Error::suffix_upgrade_io(directory, SuffixUpgradeStep::SyncDirectory, refusal)
            })
    }
}

/// Opening a file for reading without its access time changing, where the
/// platform allows it.
struct AccessTimeKept;

impl AccessTimeKept {
    /// Linux's `O_NOATIME`, which the owner of a file may pass.
    #[cfg(target_os = "linux")]
    const NO_ACCESS_TIME: i32 = 0o1_000_000;

    #[cfg(target_os = "linux")]
    fn open(path: &Path) -> io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;

        match OpenOptions::new()
            .read(true)
            .custom_flags(Self::NO_ACCESS_TIME)
            .open(path)
        {
            // Only a file's owner may keep its access time: another user
            // reads it as any reader does.
            Err(refusal) if refusal.kind() == io::ErrorKind::PermissionDenied => File::open(path),
            other => other,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn open(path: &Path) -> io::Result<File> {
        File::open(path)
    }
}
