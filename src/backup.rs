//! Capture beside the store; publish a sealed copy before carrying it elsewhere.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Seek, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags, RenameFlags, fstatvfs, ioctl_ficlone, openat, renameat_with};
use rustix::io::Errno;
use tempfile::{Builder, TempDir};

use crate::{CommitSequence, Engine, Error};

const UNFINISHED: &str = ".matrix-backup-unfinished-";
const DATA: &str = "store";
const RECEIPT: &str = "receipt";
const FORMAT: &str = "Matrix.Backup.1";

/// Which physical capture to attempt beside the source. With a clone,
/// extents are shared, not protected against losing that disk.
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
    pub digest: blake3::Hash,
}

impl BackupReceipt {
    fn encode(self) -> String {
        let method = match self.method {
            BackupMethod::Reflink => "Reflink",
            BackupMethod::Stream => "Stream",
        };
        let sequence = self
            .commit_sequence
            .map_or_else(|| "-".to_owned(), |sequence| sequence.value().to_string());
        let prefix = format!(
            "{FORMAT}\n{method}\n{}\n{sequence}\n{}\n",
            self.bytes, self.digest
        );
        let checksum = blake3::hash(prefix.as_bytes());
        format!("{prefix}{checksum}\n")
    }

    fn decode(text: &str) -> Option<Self> {
        let (prefix, checksum) = text.strip_suffix('\n')?.rsplit_once('\n')?;
        let body = text.get(..prefix.len() + 1)?;
        if blake3::hash(body.as_bytes()) != blake3::Hash::from_hex(checksum).ok()? {
            return None;
        }
        let [FORMAT, method, bytes, sequence, digest] =
            <[&str; 5]>::try_from(prefix.split('\n').collect::<Vec<_>>()).ok()?
        else {
            return None;
        };
        let method = match method {
            "Reflink" => BackupMethod::Reflink,
            "Stream" => BackupMethod::Stream,
            _ => return None,
        };
        let commit_sequence = if sequence == "-" {
            None
        } else {
            Some(CommitSequence::new(sequence.parse().ok()?))
        };
        Some(Self {
            method,
            bytes: bytes.parse().ok()?,
            commit_sequence,
            digest: blake3::Hash::from_hex(digest).ok()?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("could not prepare the backup: {0}")]
    Stage(#[source] io::Error),
    #[error("could not open the published archive: {0}")]
    Archive(#[source] io::Error),
    #[error("the backup must be captured in the open store's own directory")]
    NotBesideStore,
    #[error("the copy and reserve require {required} bytes; {available} bytes are available")]
    InsufficientSpace { required: u64, available: u64 },
    #[error("could not inspect the backup filesystem: {0}")]
    Space(#[source] io::Error),
    #[error("could not establish a Matrix cut: {0}")]
    Matrix(#[source] Error),
    #[error("could not capture the store: {0}")]
    Capture(#[source] io::Error),
    #[error("could not read or write the backup receipt: {0}")]
    Receipt(#[source] io::Error),
    #[error("the backup receipt is malformed or damaged")]
    InvalidReceipt,
    #[error("the backup has {actual} bytes instead of {expected}")]
    LengthMismatch { expected: u64, actual: u64 },
    #[error("the backup bytes do not match the receipt")]
    DigestMismatch,
    #[error("could not sync the staged file or directory: {0}")]
    FileSync(#[source] io::Error),
    #[error("could not publish the backup or restore at an unused name: {0}")]
    Publish(#[source] io::Error),
    /// The complete item was installed, but the name's survival across a
    /// crash is not known. A successful receipt was not issued.
    #[error("the item was installed, but its parent directory sync failed: {0}")]
    DirectorySync(#[source] io::Error),
}

struct Place {
    path: PathBuf,
    parent: File,
    leaf: OsString,
}

impl Place {
    fn new(path: &Path) -> io::Result<Self> {
        let leaf = path
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_os_string();
        let absolute = std::path::absolute(path)?;
        let path = fs::canonicalize(absolute.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let parent = File::open(&path)?;
        Ok(Self { path, parent, leaf })
    }
}

pub(crate) struct NativeBackupSource {
    file: File,
    parent: File,
    directory_path: PathBuf,
}

impl NativeBackupSource {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let absolute = fs::canonicalize(path)?;
        let directory_path = absolute
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        let parent = File::open(&directory_path)?;
        let leaf = absolute.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let file = openat(
            &parent,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        Ok(Self {
            file,
            parent,
            directory_path,
        })
    }
}

fn open_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn create_leaf(parent: &File, name: &str) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}

fn require_space(
    filesystem: &File,
    reserve: NonZeroU64,
    remaining_data: u64,
    remaining_blocks: u64,
) -> Result<(), BackupError> {
    let stats = fstatvfs(filesystem).map_err(|e| BackupError::Space(e.into()))?;
    let block = stats.f_frsize.max(1);
    let available = stats.f_bavail.saturating_mul(block);
    let required = remaining_data
        .div_ceil(block)
        .saturating_add(remaining_blocks)
        .saturating_mul(block)
        .saturating_add(reserve.get());
    if available < required {
        return Err(BackupError::InsufficientSpace {
            required,
            available,
        });
    }
    Ok(())
}

/// An unused bundle leaf beside the source, never a path to another place.
/// The caller sets the available room to leave; the budget charges the full
/// logical file even for reflinks. It is not a quota on other writers.
pub struct BackupTarget {
    leaf: OsString,
    reserve: NonZeroU64,
    mode: BackupMode,
}

impl BackupTarget {
    pub fn new(
        name: impl AsRef<Path>,
        mode: BackupMode,
        reserve: NonZeroU64,
    ) -> Result<Self, BackupError> {
        let name = name.as_ref();
        let leaf = name
            .file_name()
            .filter(|leaf| name.as_os_str() == *leaf)
            .ok_or(BackupError::NotBesideStore)?;
        if is_unfinished(leaf) {
            return Err(BackupError::Stage(io::ErrorKind::InvalidInput.into()));
        }
        Ok(Self {
            leaf: leaf.to_owned(),
            reserve,
            mode,
        })
    }

    /// For stores whose writers replace a complete inode and never edit one
    /// in place. Opening selects the cut; publishing happens beside it. Carry
    /// the completed bundle elsewhere only after receiving the receipt.
    pub fn capture_archive(self, source: &Path) -> Result<CapturedBackup, BackupError> {
        let source = NativeBackupSource::open(source).map_err(BackupError::Archive)?;
        let mut stage = self.stage(&source)?;
        let (method, bytes) = stage.capture(&source.file)?;
        Ok(CapturedBackup {
            stage,
            method,
            bytes,
            commit_sequence: None,
        })
    }

    fn stage(self, source: &NativeBackupSource) -> Result<Staged, BackupError> {
        let parent = source.parent.try_clone().map_err(BackupError::Stage)?;
        require_space(
            &parent,
            self.reserve,
            source.file.metadata().map_err(BackupError::Stage)?.len(),
            3,
        )?;
        let unfinished = Builder::new()
            .prefix(UNFINISHED)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&source.directory_path)
            .map_err(BackupError::Stage)?;
        let leaf = unfinished
            .path()
            .file_name()
            .ok_or_else(|| BackupError::Stage(io::ErrorKind::InvalidInput.into()))?;
        let directory = open_directory(&parent, leaf).map_err(BackupError::Stage)?;
        let data = create_leaf(&directory, DATA).map_err(BackupError::Stage)?;
        Ok(Staged {
            target: self,
            parent,
            unfinished,
            directory,
            data,
        })
    }
}

fn is_unfinished(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(UNFINISHED.as_bytes())
}

struct Staged {
    target: BackupTarget,
    parent: File,
    unfinished: TempDir,
    directory: File,
    data: File,
}

impl Staged {
    fn capture(&mut self, mut source: &File) -> Result<(BackupMethod, u64), BackupError> {
        let bytes = source.metadata().map_err(BackupError::Capture)?.len();
        require_space(&self.parent, self.target.reserve, bytes, 2)?;
        let method = if self.target.mode == BackupMode::PreferReflink
            && reflink(&self.data, source).map_err(BackupError::Capture)?
        {
            BackupMethod::Reflink
        } else {
            source.rewind().map_err(BackupError::Capture)?;
            stream(
                source,
                &mut self.data,
                &self.parent,
                self.target.reserve,
                bytes,
                2,
            )?;
            BackupMethod::Stream
        };
        check_length(&self.data, bytes)?;
        Ok((method, bytes))
    }
}

impl Engine {
    /// Capture the whole file under the kernel write slot. Only a private
    /// stage in the pinned source directory can hold that slot. Digesting,
    /// syncing, and carrying the copy elsewhere are not under the slot.
    pub fn capture_backup(&self, target: BackupTarget) -> Result<CapturedBackup, BackupError> {
        let mut stage = target.stage(&self.backup_source)?;
        let mut captured = None;
        let rolled_back = self.storage.write::<()>(|_| {
            let cut = self
                .committed_commit_sequence()
                .map_err(Error::into_storage)?;
            captured = Some(
                stage
                    .capture(&self.backup_source.file)
                    .map(|(method, bytes)| (method, bytes, cut)),
            );
            // The kernel rolls the empty write transaction back on Err.
            Err(::matrix::Error::Io(io::Error::other(CaptureEnded)))
        });
        match rolled_back {
            Err(::matrix::Error::Io(error))
                if error.get_ref().is_some_and(|end| end.is::<CaptureEnded>()) =>
            {
                let (method, bytes, cut) =
                    captured.expect("capture returned before the empty transaction rolled back")?;
                Ok(CapturedBackup {
                    stage,
                    method,
                    bytes,
                    commit_sequence: Some(cut),
                })
            }
            Err(error) => Err(BackupError::Matrix(error.into())),
            Ok(()) => unreachable!("the capture transaction is never committed"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the capture ended")]
struct CaptureEnded;

/// Detached from the source. No source lock is retained. An unsealed stage
/// can be recognised by its unfinished prefix after a killed process.
pub struct CapturedBackup {
    stage: Staged,
    method: BackupMethod,
    bytes: u64,
    commit_sequence: Option<CommitSequence>,
}

impl CapturedBackup {
    /// Seal the data and its receipt together, sync both and their directory,
    /// publish the bundle without replacing an earlier one, and sync the parent.
    pub fn publish(mut self) -> Result<BackupReceipt, BackupError> {
        let CapturedBackup {
            ref mut stage,
            method,
            bytes,
            commit_sequence,
        } = self;
        check_length(&stage.data, bytes)?;
        let receipt = BackupReceipt {
            method,
            bytes,
            commit_sequence,
            digest: digest(&mut stage.data)?,
        };
        stage.data.sync_all().map_err(BackupError::FileSync)?;
        let parent = &stage.parent;
        require_space(parent, stage.target.reserve, 0, 2)?;
        let mut sidecar = create_leaf(&stage.directory, RECEIPT).map_err(BackupError::Receipt)?;
        sidecar
            .write_all(receipt.encode().as_bytes())
            .map_err(BackupError::Receipt)?;
        sidecar.sync_all().map_err(BackupError::FileSync)?;
        stage.directory.sync_all().map_err(BackupError::FileSync)?;
        require_space(parent, stage.target.reserve, 0, 1)?;
        renameat_with(
            parent,
            stage
                .unfinished
                .path()
                .file_name()
                .expect("staging directory has a leaf"),
            parent,
            &stage.target.leaf,
            RenameFlags::NOREPLACE,
        )
        .map_err(|err| BackupError::Publish(err.into()))?;
        // The named stage has been moved under the completed leaf.
        stage.unfinished.disable_cleanup(true);
        stage
            .parent
            .sync_all()
            .map_err(BackupError::DirectorySync)?;
        Ok(receipt)
    }
}

/// Open a sealed backup into a new, writable restore file. Verify the sidecar
/// and the complete staged bytes before the restore is visible; use the normal
/// owner to open that file afterwards. Do not open the sealed data with a
/// writer. Digests detect corruption, not replacement of both data and receipt
/// by an untrusted party.
pub fn restore_backup(
    bundle: &Path,
    destination: &Path,
    reserve: NonZeroU64,
) -> Result<BackupReceipt, BackupError> {
    if bundle.file_name().is_some_and(is_unfinished) {
        return Err(BackupError::InvalidReceipt);
    }
    let directory = File::open(bundle).map_err(BackupError::Receipt)?;
    let mut sidecar = Vec::new();
    let sidecar_limit = 256;
    File::from(
        openat(
            &directory,
            RECEIPT,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| BackupError::Receipt(e.into()))?,
    )
    .take(sidecar_limit + 1)
    .read_to_end(&mut sidecar)
    .map_err(BackupError::Receipt)?;
    if sidecar.len() as u64 > sidecar_limit {
        return Err(BackupError::InvalidReceipt);
    }
    let receipt = std::str::from_utf8(&sidecar)
        .ok()
        .and_then(BackupReceipt::decode)
        .ok_or(BackupError::InvalidReceipt)?;
    let source = File::from(
        openat(
            &directory,
            DATA,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| BackupError::Archive(e.into()))?,
    );
    check_length(&source, receipt.bytes)?;
    let place = Place::new(destination).map_err(BackupError::Stage)?;
    require_space(&place.parent, reserve, receipt.bytes, 1)?;

    let mut stage = Builder::new()
        .prefix(UNFINISHED)
        .tempfile_in(&place.path)
        .map_err(BackupError::Stage)?;
    stream(
        &source,
        stage.as_file_mut(),
        &place.parent,
        reserve,
        receipt.bytes,
        1,
    )?;
    check_length(&source, receipt.bytes)?;
    if digest(stage.as_file_mut())? != receipt.digest {
        return Err(BackupError::DigestMismatch);
    }
    stage.as_file().sync_all().map_err(BackupError::FileSync)?;
    require_space(&place.parent, reserve, 0, 1)?;
    renameat_with(
        &place.parent,
        stage.path().file_name().expect("staging file has a leaf"),
        &place.parent,
        &place.leaf,
        RenameFlags::NOREPLACE,
    )
    .map_err(|err| BackupError::Publish(err.into()))?;
    stage.disable_cleanup(true);
    place
        .parent
        .sync_all()
        .map_err(BackupError::DirectorySync)?;
    Ok(receipt)
}

fn check_length(file: &File, expected: u64) -> Result<(), BackupError> {
    let actual = file.metadata().map_err(BackupError::Capture)?.len();
    if actual != expected {
        return Err(BackupError::LengthMismatch { expected, actual });
    }
    Ok(())
}

fn digest(file: &mut File) -> Result<blake3::Hash, BackupError> {
    file.rewind().map_err(BackupError::Capture)?;
    let mut digest = blake3::Hasher::new();
    digest.update_reader(file).map_err(BackupError::Capture)?;
    Ok(digest.finalize())
}

fn stream(
    source: impl Read,
    destination: &mut File,
    filesystem: &File,
    reserve: NonZeroU64,
    bytes: u64,
    extra_blocks: u64,
) -> Result<(), BackupError> {
    // Budget the whole remaining copy before each allocation; do not depend
    // on late ENOSPC or on delayed-allocation accounting from the filesystem.
    let mut source = source.take(bytes);
    let mut buffer = vec![0; 1 << 20];
    while source.limit() != 0 {
        require_space(filesystem, reserve, source.limit(), extra_blocks)?;
        let count = source.read(&mut buffer).map_err(BackupError::Capture)?;
        if count == 0 {
            return Err(BackupError::LengthMismatch {
                expected: bytes,
                actual: bytes - source.limit(),
            });
        }
        destination
            .write_all(&buffer[..count])
            .map_err(BackupError::Capture)?;
    }
    Ok(())
}

fn reflink(destination: &File, source: &File) -> io::Result<bool> {
    match ioctl_ficlone(destination, source) {
        Ok(()) => Ok(true),
        Err(Errno::OPNOTSUPP | Errno::NOTTY | Errno::XDEV | Errno::INVAL | Errno::NOSYS) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
