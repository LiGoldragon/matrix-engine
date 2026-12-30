//! Capture a complete store at one cut; publish it at a new durable name.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::{CommitSequence, Engine, Error};

/// Which physical capture to attempt. A clone shares extents with the source;
/// use streaming to write an independent copy to the chosen filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackupMode {
    PreferReflink,
    Stream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackupMethod {
    Reflink,
    Stream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupReceipt {
    pub method: BackupMethod,
    pub bytes: u64,
    /// The durable sequence on the cut, excluding in-memory staging.
    /// An archive that is not owned by an Engine has no engine sequence.
    pub commit_sequence: Option<CommitSequence>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("could not stage a backup in the destination directory: {0}")]
    Stage(#[source] io::Error),
    #[error("could not open the published archive: {0}")]
    Archive(#[source] io::Error),
    #[error("could not establish a Matrix cut: {0}")]
    Matrix(#[source] Error),
    #[error("could not capture the store: {0}")]
    Capture(#[source] io::Error),
    #[error("could not sync the staged backup: {0}")]
    FileSync(#[source] io::Error),
    #[error("could not publish the backup at an unused name: {0}")]
    Publish(#[source] io::Error),
    /// The complete file was installed, but the name's survival across a
    /// crash is not known. A successful receipt was not issued.
    #[error("the backup was published, but its directory sync failed: {0}")]
    DirectorySync(#[source] io::Error),
}

/// A private staging file on the destination filesystem. The caller supplies
/// an unused leaf in an existing, durable directory and keeps that directory
/// in place through publication. Creating this target does not touch a store.
pub struct BackupTarget {
    staging: NamedTempFile,
    directory: File,
    destination: PathBuf,
    mode: BackupMode,
}

impl BackupTarget {
    pub fn new(destination: &Path, mode: BackupMode) -> Result<Self, BackupError> {
        let destination = std::path::absolute(destination).map_err(BackupError::Stage)?;
        let parent = destination
            .parent()
            .filter(|_| destination.file_name().is_some())
            .ok_or_else(|| BackupError::Stage(io::ErrorKind::InvalidInput.into()))?;
        let directory = File::open(parent).map_err(BackupError::Stage)?;
        let staging = NamedTempFile::new_in(parent).map_err(BackupError::Stage)?;
        Ok(Self {
            staging,
            directory,
            destination,
            mode,
        })
    }

    /// Open the archive once. This is only for stores whose writers publish
    /// complete new inodes by atomic replacement and never edit a published
    /// inode. The open selects a cut; subsequent replacements cannot alter
    /// what this descriptor reads. A store overwritten in place needs a fence.
    pub fn capture_archive(self, source: &Path) -> Result<CapturedBackup, BackupError> {
        let source = File::open(source).map_err(BackupError::Archive)?;
        self.capture(&source, None).map_err(BackupError::Capture)
    }

    fn capture(
        mut self,
        mut source: &File,
        commit_sequence: Option<CommitSequence>,
    ) -> io::Result<CapturedBackup> {
        let destination = self.staging.as_file_mut();
        let (method, bytes) =
            if self.mode == BackupMode::PreferReflink && reflink(destination, source)? {
                (BackupMethod::Reflink, destination.metadata()?.len())
            } else {
                source.rewind()?;
                // Explicit buffered copying keeps Stream independent of kernel
                // offload paths that may silently share source extents.
                let mut data = BufReader::new(source);
                let mut bytes = 0;
                loop {
                    let block = data.fill_buf()?;
                    if block.is_empty() {
                        break;
                    }
                    destination.write_all(block)?;
                    let count = block.len();
                    data.consume(count);
                    bytes += count as u64;
                }
                (BackupMethod::Stream, bytes)
            };
        Ok(CapturedBackup {
            target: self,
            receipt: BackupReceipt {
                method,
                bytes,
                commit_sequence,
            },
        })
    }
}

impl Engine {
    /// Capture the complete kernel file, including engine history and metadata,
    /// under the same kernel write slot used by every physical writer. The
    /// empty transaction is rolled back; no source record or sequence changes.
    /// The returned copy holds no source lock. A restore opens with the original
    /// owner's schema and, if required by the cut, its normal recovery path.
    pub fn capture_backup(&self, target: BackupTarget) -> Result<CapturedBackup, BackupError> {
        let mut captured = None;
        let rolled_back = self.storage.write::<()>(|_| {
            let cut = self
                .committed_commit_sequence()
                .map_err(Error::into_storage)?;
            captured = Some(target.capture(&self.backup_source, Some(cut)));
            // The pinned kernel's write API aborts on Err. Exit without a
            // commit even when capture succeeded.
            Err(::matrix::Error::Io(io::Error::other(CaptureEnded)))
        });
        match rolled_back {
            Err(::matrix::Error::Io(error))
                if error.get_ref().is_some_and(|end| end.is::<CaptureEnded>()) =>
            {
                captured
                    .expect("capture returned before the empty transaction was rolled back")
                    .map_err(BackupError::Capture)
            }
            Err(error) => Err(BackupError::Matrix(error.into())),
            Ok(()) => unreachable!("the capture transaction is never committed"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the capture ended")]
struct CaptureEnded;

/// The cut is complete and detached from the source. It has not yet been
/// synced or published. A killed process may leave a private staging file;
/// a staging filename is never an acknowledged backup.
pub struct CapturedBackup {
    target: BackupTarget,
    receipt: BackupReceipt,
}

impl CapturedBackup {
    /// Sync the contents before making them reachable at their final name.
    /// A competing publisher or an older backup at that name wins; we never
    /// replace it. A receipt is issued only after the containing directory
    /// is synced.
    pub fn publish(self) -> Result<BackupReceipt, BackupError> {
        let BackupTarget {
            staging,
            directory,
            destination,
            ..
        } = self.target;
        staging
            .as_file()
            .sync_all()
            .map_err(BackupError::FileSync)?;
        staging
            .persist_noclobber(&destination)
            .map_err(|error| BackupError::Publish(error.error))?;
        directory.sync_all().map_err(BackupError::DirectorySync)?;
        Ok(self.receipt)
    }
}

#[cfg(target_os = "linux")]
fn reflink(destination: &File, source: &File) -> io::Result<bool> {
    use rustix::io::Errno;

    match rustix::fs::ioctl_ficlone(destination, source) {
        Ok(()) => Ok(true),
        Err(Errno::OPNOTSUPP | Errno::NOTTY | Errno::XDEV | Errno::INVAL | Errno::NOSYS) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn reflink(_destination: &File, _source: &File) -> io::Result<bool> {
    Ok(false)
}
