//! Module for backend related functionality.
pub(crate) mod cache;
pub(crate) mod decrypt;
pub(crate) mod dry_run;
pub(crate) mod keyed_lock;
pub(crate) mod layout;
pub(crate) mod node;

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

use bytes::Bytes;

use serde::{Deserialize, Serialize};

use crate::{
    ReadWarningSink, RepositoryWarning,
    backend::node::Node,
    blob::BlobType,
    crypto::hasher::{Hasher, hash},
    durable::CleanupReport,
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    units::{KIB_U32, MIB_U32},
};

/// Error code of a repository file whose stored bytes do not hash to its id.
pub const FILE_ID_MISMATCH: ErrorCode = ErrorCode::FileIdMismatch;
/// Error code of a blob whose plaintext does not hash to its id.
pub const BLOB_ID_MISMATCH: ErrorCode = ErrorCode::BlobIdMismatch;
/// Error code of a blob that cannot be decoded as the index describes it.
pub const BLOB_UNDECODABLE: ErrorCode = ErrorCode::BlobUndecodable;
/// Error code of a no-replace write finding a different file under the name.
pub const FILE_EXISTS: ErrorCode = ErrorCode::FileExists;
/// Error code of a repository file that was read but cannot be decrypted, decompressed or
/// parsed.
pub const FILE_UNDECODABLE: ErrorCode = ErrorCode::FileUndecodable;
/// Error code of a repository file that exceeds its read ceiling.
pub const FILE_TOO_LARGE: ErrorCode = ErrorCode::FileTooLarge;
/// Error code of a range the store says lies beyond the end of its file.
pub const RANGE_PAST_END: ErrorCode = ErrorCode::RangePastEnd;

/// Memory ceiling for backends that implement full reads through a buffer only.
const MAX_BUFFERED_STREAM_FALLBACK: u32 = 64 << 20;

pub(crate) const TEMP_INFIX: &str = "-tmp-";

/// The error for a name [`WriteBackend::write_new`] could not claim because it holds other
/// bytes (code [`FILE_EXISTS`]). Backends compare as they read and report a confirmed
/// mismatch with this.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
#[must_use]
pub fn existing_file_conflict(tpe: FileType, id: &Id) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Backend,
        "{tpe}:{id} already exists with other content. Another writer got there first.",
    )
    .attach_context("tpe", tpe.to_string())
    .attach_context("id", id.to_hex().to_string())
    .attach_error_code(FILE_EXISTS)
}

/// Checks that `data` is the repository file `tpe`/`id`.
///
/// Every repository file except the config is stored under the SHA-256 of its stored
/// (encrypted) bytes, so a file that is misplaced, swapped or damaged is detected here
/// before it is decrypted. The config has a fixed name and is exempt.
///
/// # Errors
///
/// * If the hash of `data` is not `id` (code [`FILE_ID_MISMATCH`]).
pub fn verify_file_id(tpe: FileType, id: &Id, data: &[u8]) -> RusticResult<()> {
    if tpe == FileType::Config {
        return Ok(());
    }
    check_id(tpe, id, hash(data))
}

/// Like [`verify_file_id`], for data held as a [`BytesList`].
pub(crate) fn verify_file_id_list(tpe: FileType, id: &Id, data: &BytesList) -> RusticResult<()> {
    if tpe == FileType::Config {
        return Ok(());
    }
    check_id(tpe, id, data.hash())
}

pub(crate) fn check_id(tpe: FileType, id: &Id, actual: Id) -> RusticResult<()> {
    if actual == *id {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::RepositoryDamage,
        "Repository file {tpe}:{id} does not match its id: its content hashes to {actual}. The file is damaged or misplaced.",
    )
    .attach_context("tpe", tpe.to_string())
    .attach_context("id", id.to_string())
    .attach_context("actual", actual.to_string())
    .attach_error_code(FILE_ID_MISMATCH))
}

/// Writes `target` atomically: the content goes to a uniquely named temporary file
/// `<stem>-tmp-<random>` in `dir` (the directory of `target`), is synced to disk and then
/// renamed over `target`.
///
/// The unique name keeps concurrent writers of the same file, in this or another process,
/// from writing into one temporary file and publishing it half written. A writer that is
/// killed leaves its temporary file behind; it never has the name of a repository file.
/// When the cache is opened it attempts to evict such leftovers where traversal can be
/// pinned safely, and skips eviction elsewhere (`layout::remove_stale_cache_temps`).
/// In a local repository a backup leaves them alone on purpose: restic writes temporary files
/// there under the same `<name>-tmp-` prefix, and an age cutoff cannot prove a writer of
/// either tool dead, so a backup client deleting them could break a live writer. They are
/// removed by `hodd maintenance --apply`, which runs while nothing else may use the
/// repository (`LocalBackend::leftover_uploads`).
///
/// On Unix this does not sync the directory; a caller that needs the rename to survive a
/// crash syncs it afterwards (`durable::sync_dir`), as the local backend does. On
/// Windows the rename is itself write-through (`durable`), durable once it returns
/// provided the directory's own entry is, and `sync_dir` does nothing.
///
/// On Unix the file gets mode 0666 less the umask, so it stays readable for other accounts the
/// umask allows, e.g. a group sharing a local repository.
///
/// With `replace` the rename replaces an existing `target`. Without it the rename fails if
/// `target` exists (no-replace rename on Linux and Windows, link and unlink elsewhere), and
/// the function returns `Ok(false)` without touching `target`; otherwise it returns
/// `Ok(true)`.
///
/// `report` receives a failed removal of the temporary file that no returned error carries;
/// `None` logs it.
///
/// # Errors
///
/// * If the temporary file could not be created, written, sized or synced.
/// * If it could not be renamed to `target`.
pub(crate) fn write_atomically(
    dir: &Path,
    stem: &str,
    target: &Path,
    mut reader: impl Read,
    length: Option<u64>,
    replace: bool,
    report: Option<CleanupReport>,
) -> RusticResult<bool> {
    let mut file = AtomicFile::new(dir, stem, report)?;
    if let Some(length) = length {
        file.0
            .file_mut()
            .set_len(length)
            .map_err(|err| io_err("Failed to set the length of `{path}`.", file.0.path(), err))?;
    }
    _ = io::copy(&mut reader, file.0.file_mut())
        .map_err(|err| io_err("Failed to write to `{path}`.", file.0.path(), err))?;
    file.commit(target, replace)
}

/// Refuses a file of `len` bytes that is longer than `limit` (see
/// [`ReadBackend::read_full_at_most`]).
///
/// # Errors
///
/// * If `len` is above `limit`.
pub fn check_at_most(tpe: FileType, id: &Id, len: u64, limit: u32) -> RusticResult<()> {
    if len <= u64::from(limit) {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::Backend,
        "Repository file {tpe}:{id} is {len} bytes, above the {limit}-byte read ceiling.",
    )
    .attach_context("tpe", tpe.to_string())
    .attach_context("id", id.to_string())
    .attach_context("len", len.to_string())
    .attach_context("limit", limit.to_string())
    .attach_error_code(FILE_TOO_LARGE))
}

/// The error for a range whose end lies beyond the file (code [`RANGE_PAST_END`]).
///
/// `file_len` is the length the store reports. The store answered, so this is damage and
/// not a failure to read, but it does not say where the damage is: a file cut short and an
/// index naming a wrong range look alike.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
#[must_use]
pub fn range_past_end(
    tpe: FileType,
    id: &Id,
    offset: u32,
    length: u32,
    file_len: u64,
) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::RepositoryDamage,
        "Range {offset}+{length} is past the end of {tpe}:{id} ({file_len} bytes). The file is cut short or the index is wrong.",
    )
    .attach_context("tpe", tpe.to_string())
    .attach_context("id", id.to_string())
    .attach_context("offset", offset.to_string())
    .attach_context("length", length.to_string())
    .attach_context("file_len", file_len.to_string())
    .attach_error_code(RANGE_PAST_END)
}

/// Refuses a range whose end lies beyond the file.
pub(crate) fn check_range(
    tpe: FileType,
    id: &Id,
    offset: u32,
    length: u32,
    file_len: u64,
) -> RusticResult<()> {
    if u64::from(offset) + u64::from(length) <= file_len {
        return Ok(());
    }
    Err(range_past_end(tpe, id, offset, length, file_len))
}

/// Why a read from the store gave nothing usable.
#[derive(Debug)]
pub(crate) enum ReadFault {
    /// The store did not deliver the bytes. Backends retry what is worth retrying.
    Unread(Box<RusticError>),
    /// Bytes arrived and failed their check, damaged in the store or on the way.
    BadBytes(Box<RusticError>),
}

impl From<Box<RusticError>> for ReadFault {
    fn from(err: Box<RusticError>) -> Self {
        Self::Unread(err)
    }
}

impl ReadFault {
    #[allow(
        clippy::unnecessary_box_returns,
        reason = "RusticResult boxes its error"
    )]
    pub(crate) fn into_error(self) -> Box<RusticError> {
        match self {
            Self::Unread(err) | Self::BadBytes(err) => err,
        }
    }
}

/// A value read from the store, with the failure of the first read if it took two.
pub(crate) type Reread<T> = (T, Option<Box<RusticError>>);

/// Runs `attempt`, and once more if its bytes were bad, since they may have been damaged on
/// the way and not in the store. restic also reads such a file or blob twice.
///
/// The caller reports a first failure with [`report_reread`] once the value has proved
/// usable. If both reads fail, the error is the second's, with the first's in its text.
pub(crate) fn read_twice_if_bad<T>(
    mut attempt: impl FnMut() -> Result<T, ReadFault>,
) -> Result<Reread<T>, ReadFault> {
    let first = match attempt() {
        Ok(value) => return Ok((value, None)),
        Err(ReadFault::BadBytes(err)) => err,
        Err(fault) => return Err(fault),
    };
    match attempt() {
        Ok(value) => Ok((value, Some(first))),
        Err(ReadFault::Unread(err)) => Err(ReadFault::Unread(with_first_failure(err, &first))),
        Err(ReadFault::BadBytes(err)) => Err(ReadFault::BadBytes(with_first_failure(err, &first))),
    }
}

/// Adds the failure of the first of two reads to the error that ended the operation.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
pub(crate) fn with_first_failure(err: Box<RusticError>, first: &RusticError) -> Box<RusticError> {
    let first = first.display_log();
    if err.display_log() == first {
        return err.append_guidance_line("It was read twice, with the same result.");
    }
    err.append_guidance_line("It was read twice. The first read failed: {first_failure}")
        .attach_context("first_failure", first)
}

/// Reports a read that succeeded only the second time.
pub(crate) fn report_reread(
    warnings: &ReadWarningSink,
    tpe: FileType,
    id: &Id,
    first: Option<&RusticError>,
) {
    if let Some(first) = first {
        warnings(RepositoryWarning::RecoveredRead {
            message: format!(
                "read {tpe}:{id} from the repository a second time after the first read failed: {}",
                first.display_log()
            ),
        });
    }
}

/// Reads a whole file and checks it against its id, twice if the bytes do not match.
pub(crate) fn read_verified<B: ReadBackend + ?Sized>(
    be: &B,
    tpe: FileType,
    id: &Id,
    limit: u32,
) -> Result<Reread<Bytes>, ReadFault> {
    read_twice_if_bad(|| {
        let data = be.read_full_at_most(tpe, id, limit)?;
        verify_file_id(tpe, id, &data).map_err(ReadFault::BadBytes)?;
        Ok(data)
    })
}

/// Reads a file under a ceiling, even if it grows after the metadata check.
pub(crate) fn read_file_at_most(
    file: File,
    path: &Path,
    tpe: FileType,
    id: &Id,
    limit: u32,
) -> RusticResult<Bytes> {
    let read_error = |err| {
        io_err("Failed to read the file `{path}`.", path, err)
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
    };
    check_at_most(tpe, id, file.metadata().map_err(read_error)?.len(), limit)?;
    let mut data = Vec::new();
    _ = file
        .take(u64::from(limit) + 1)
        .read_to_end(&mut data)
        .map_err(read_error)?;
    check_at_most(tpe, id, data.len() as u64, limit)?;
    Ok(data.into())
}

/// Validates the range against the open file before allocating or seeking.
pub(crate) fn read_file_range(
    mut file: File,
    path: &Path,
    tpe: FileType,
    id: &Id,
    offset: u32,
    length: u32,
) -> RusticResult<Bytes> {
    let range_io_error = |message, err| {
        io_err(message, path, err)
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
            .attach_context("offset", offset.to_string())
            .attach_context("length", length.to_string())
    };
    let file_len = file
        .metadata()
        .map_err(|err| range_io_error("Failed to query the file `{path}`.", err))?
        .len();
    check_range(tpe, id, offset, length, file_len)
        .map_err(|err| err.attach_context("path", path.display().to_string()))?;
    _ = file
        .seek(SeekFrom::Start(offset.into()))
        .map_err(|err| range_io_error("Failed to seek to offset {offset} in `{path}`.", err))?;
    let mut data = vec![0; length as usize];
    file.read_exact(&mut data).map_err(|err| {
        range_io_error(
            "Failed to read {length} bytes at offset {offset} from `{path}`.",
            err,
        )
    })?;
    Ok(data.into())
}

/// Creates one type directory beneath an initialized root. Type directories may
/// be links to directories, as allowed by the listing. Shards have stricter rules.
pub(crate) fn ensure_type_dir(dir: &Path) -> RusticResult<()> {
    let result = match fs::create_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(err),
            Err(err) => Err(err),
        },
        result => result,
    };
    result.map_err(|err| {
        io_err(
            "Failed to create the directory `{path}`. Does the root exist?",
            dir,
            err,
        )
    })
}

/// Receives a file read by [`ReadBackend::read_full_into`] in pieces.
pub trait FileSink {
    /// Starts an attempt to read the file over: forgets everything written so far.
    ///
    /// # Errors
    ///
    /// * If the sink cannot start over; the read ends.
    fn restart(&mut self) -> RusticResult<()>;

    /// Takes the next piece of the file.
    ///
    /// # Errors
    ///
    /// * If the sink fails; the read ends.
    fn write(&mut self, data: &[u8]) -> RusticResult<()>;
}

/// A temporary file in the directory of its target, published by
/// [`AtomicFile::commit`] (see [`write_atomically`]); dropping it removes it. A
/// repository-error face on [`crate::durable::TempFile`], which owns naming, cleanup and
/// publication.
#[derive(Debug)]
pub(crate) struct AtomicFile(crate::durable::TempFile);

#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
pub(crate) fn io_err(what: &'static str, path: &Path, err: io::Error) -> Box<RusticError> {
    RusticError::with_source(ErrorKind::InputOutput, what, err)
        .attach_context("path", path.display().to_string())
}

impl AtomicFile {
    /// Creates the temporary file `<stem>-tmp-<random>` in `dir`; see [`write_atomically`]
    /// for `report`.
    ///
    /// # Errors
    ///
    /// * If the file could not be created.
    pub(crate) fn new(dir: &Path, stem: &str, report: Option<CleanupReport>) -> RusticResult<Self> {
        crate::durable::TempFile::create(dir, &format!("{stem}{TEMP_INFIX}"))
            .map(|file| Self(file.report_cleanup_to(report)))
            .map_err(|err| io_err("Failed to create a temporary file in `{path}`.", dir, err))
    }

    /// Appends `data`.
    ///
    /// # Errors
    ///
    /// * If the write failed.
    pub(crate) fn write(&mut self, data: &[u8]) -> RusticResult<()> {
        self.0
            .file_mut()
            .write_all(data)
            .map_err(|err| io_err("Failed to write to `{path}`.", self.0.path(), err))
    }

    /// Syncs the file and renames it to `target`; see [`write_atomically`] for `replace`
    /// and the result. On error the temporary file is removed.
    ///
    /// # Errors
    ///
    /// * If the file could not be synced or renamed.
    pub(crate) fn commit(self, target: &Path, replace: bool) -> RusticResult<bool> {
        let tmp = self.0.path().to_path_buf();
        self.0.commit(target, replace).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to publish `{path_tmp}` as `{path}`",
                err,
            )
            .attach_context("path_tmp", tmp.display().to_string())
            .attach_context("path", target.display().to_string())
            .ask_report()
        })
    }
}

/// Repository file types stored in directories instead of at the root.
pub(crate) const DIRECTORY_FILE_TYPES: [FileType; 5] = [
    FileType::Key,
    FileType::Lock,
    FileType::Snapshot,
    FileType::Index,
    FileType::Pack,
];

/// File types hodd uses in a restic-format repository.
///
/// Nothing in a backend looks at the locks. A caller that adds data to a repository others
/// may prune holds one ([`Repository::lock`](crate::Repository::lock)): it can reuse
/// indexed blobs that a concurrent prune deletes, which leaves its snapshot with missing data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileType {
    /// Config file
    #[serde(rename = "config")]
    Config,
    /// Index
    #[serde(rename = "index")]
    Index,
    /// Keys
    #[serde(rename = "key")]
    Key,
    /// Locks
    #[serde(rename = "lock")]
    Lock,
    /// Snapshots
    #[serde(rename = "snapshot")]
    Snapshot,
    /// Data
    #[serde(rename = "pack")]
    Pack,
}

impl std::fmt::Display for FileType {
    /// Writes the variant name, as `Config` or `Snapshot`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Config => "Config",
            Self::Index => "Index",
            Self::Key => "Key",
            Self::Lock => "Lock",
            Self::Snapshot => "Snapshot",
            Self::Pack => "Pack",
        })
    }
}

impl FileType {
    /// Fixed filename for the repository configuration.
    pub const CONFIG_NAME: &'static str = "config";

    /// Returns the directory name of the file type (the fixed filename for config).
    #[must_use]
    pub const fn dirname(self) -> &'static str {
        match self {
            Self::Config => Self::CONFIG_NAME,
            Self::Snapshot => "snapshots",
            Self::Index => "index",
            Self::Key => "keys",
            Self::Lock => "locks",
            Self::Pack => "data",
        }
    }

    /// The most stored bytes, encryption overhead included, a file of this type may
    /// have. The one per-type ceiling: every whole-file read of a typed repository file
    /// is bounded by it (a listed size can only tighten it), and hodd refuses to write a
    /// metadata file, key or config over it, so whatever hodd writes it also reads back.
    ///
    /// - Config holds settings and no variable-sized collections.
    /// - A key file is a small JSON document (well under a KiB from restic or rustic);
    ///   the margin covers other writers' extra fields. The same goes for a lock.
    /// - Index and snapshot files are read whole into memory, several at once during
    ///   enumeration. Restic 0.20.0 has no limit for either. Development commit
    ///   00b2f19c3 caps indexes at 128 MiB and keys, locks and config at 1 MiB,
    ///   leaving snapshots uncapped. The ceiling for reading stays higher on purpose:
    ///   lowering it could stop backups to a repository whose indexes another tool
    ///   wrote. The indexes hodd writes stay far below 128 MiB, which a test in
    ///   `index::indexer` checks.
    /// - Pack offsets and listed sizes are `u32`, so no addressable pack is longer.
    ///   Pack size itself is bounded by the pack target ceiling in the packer.
    #[must_use]
    pub const fn max_stored(self) -> u32 {
        match self {
            Self::Config => MIB_U32,
            Self::Key | Self::Lock => 64 * KIB_U32,
            Self::Index | Self::Snapshot => 256 * MIB_U32,
            Self::Pack => u32::MAX,
        }
    }

    /// Whether a copy of this file type can exist in the cache.
    fn may_be_cached(self) -> bool {
        self == Self::Pack || BackendFile::from(self).admits_cache()
    }
}

/// Repository file requested by an operation that can fill the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendFile {
    /// Repository configuration.
    Config,
    /// Index file.
    Index,
    /// Key file.
    Key,
    /// Lock file.
    Lock,
    /// Snapshot file.
    Snapshot,
    /// Pack classified by the blob being read or the pack being written.
    Pack(BlobType),
    /// Pack addressed without blob type information.
    UnclassifiedPack,
}

impl BackendFile {
    /// Returns the storage type used to address the file.
    #[must_use]
    pub const fn file_type(self) -> FileType {
        match self {
            Self::Config => FileType::Config,
            Self::Index => FileType::Index,
            Self::Key => FileType::Key,
            Self::Lock => FileType::Lock,
            Self::Snapshot => FileType::Snapshot,
            Self::Pack(_) | Self::UnclassifiedPack => FileType::Pack,
        }
    }

    const fn admits_cache(self) -> bool {
        matches!(
            self,
            Self::Index | Self::Snapshot | Self::Pack(BlobType::Tree)
        )
    }
}

impl From<FileType> for BackendFile {
    fn from(tpe: FileType) -> Self {
        match tpe {
            FileType::Config => Self::Config,
            FileType::Index => Self::Index,
            FileType::Key => Self::Key,
            FileType::Lock => Self::Lock,
            FileType::Snapshot => Self::Snapshot,
            FileType::Pack => Self::UnclassifiedPack,
        }
    }
}

/// Trait for backends that can read.
///
/// This trait is implemented by all backends that can read data.
///
/// The error of a failed read by id must name the file, by its id or a path holding it.
/// Callers that read many files forward the error as it is.
pub trait ReadBackend: Send + Sync + 'static {
    /// Returns the location of the backend.
    fn location(&self) -> String;

    /// Lists all files with their size of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the files could not be listed.
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>>;

    /// Lists all files of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the files could not be listed.
    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        Ok(self
            .list_with_size(tpe)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Reads partial data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `offset` - The offset to read from.
    /// * `length` - The length to read.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    fn read_partial(&self, tpe: FileType, id: &Id, offset: u32, length: u32)
    -> RusticResult<Bytes>;

    /// Reads full data of the given file, refusing a file longer than `limit` bytes.
    ///
    /// A shorter file is returned as-is. Implementations must enforce the ceiling while
    /// reading, including when the file grows or the reply exceeds its advertised size.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If it is longer than `limit` (code [`FILE_TOO_LARGE`]).
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes>;

    /// Reads a whole file under a ceiling and checks it against its id.
    ///
    /// A caching backend verifies hits, falls back to the store on a bad hit, and caches
    /// only verified data. Bytes from the store that do not match the id are read once
    /// more; a read that succeeds only then is reported to `warnings`.
    ///
    /// # Errors
    ///
    /// * If the file could not be read or is longer than `limit`.
    /// * If the data does not match the id.
    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        let (data, first) = read_verified(self, tpe, id, limit).map_err(ReadFault::into_error)?;
        report_reread(warnings, tpe, id, first.as_deref());
        Ok(data)
    }

    /// Reads full data of the given file into `sink`, in pieces as it arrives.
    ///
    /// [`FileSink::restart`] is called before each attempt hands over its first byte, so a
    /// backend that retries a broken transfer gives the sink a clean start; the sink holds
    /// only what the last attempt delivered once this returns `Ok`. An attempt that fails
    /// before its body (a refused reply, a transport error) may leave the sink as the
    /// previous attempt left it. The default reads at most 64 MiB and hands it over in
    /// one piece. Backends that stream can deliver larger files without buffering them.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If the buffered fallback exceeds its ceiling (code [`FILE_TOO_LARGE`]).
    /// * If `sink` fails; that ends the read without a retry.
    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        let data = self.read_full_at_most(tpe, id, MAX_BUFFERED_STREAM_FALLBACK)?;
        sink.restart()?;
        sink.write(&data)
    }

    /// Reads partial data of the given file and passes it through `check`.
    ///
    /// `check` gets the stored bytes of the range and returns what the caller wants from
    /// them (e.g. the decrypted blob after checking it against the blob id). It may run
    /// more than once: a caching backend runs it on the cached range (again under its lock
    /// if the first try failed) and, if that fails, reads the file from the store, checks
    /// the whole file against its id and runs it on the range again. It must therefore not
    /// depend on where the data came from.
    ///
    /// Bytes from the store that fail are read once more: the range if `check` fails and
    /// nothing else vouches for it, the whole file if that fails its id. A read that
    /// succeeds only then is reported to `warnings`.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If `check` fails.
    fn read_partial_checked(
        &self,
        file: BackendFile,
        id: &Id,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        let tpe = file.file_type();
        let (data, first) = read_twice_if_bad(|| {
            check(self.read_partial(tpe, id, offset, length)?).map_err(ReadFault::BadBytes)
        })
        .map_err(ReadFault::into_error)?;
        report_reread(warnings, tpe, id, first.as_deref());
        Ok(data)
    }
}

/// A list of Bytes - used to write to backend
#[derive(Debug, Clone, Default)]
pub struct BytesList(Vec<Bytes>);

impl From<Bytes> for BytesList {
    fn from(value: Bytes) -> Self {
        Self(vec![value])
    }
}
impl From<Vec<u8>> for BytesList {
    fn from(value: Vec<u8>) -> Self {
        Self(vec![value.into()])
    }
}

impl BytesList {
    pub(crate) fn hash(&self) -> Id {
        let mut hasher = Hasher::new();
        for chunk in &self.0 {
            hasher.update(chunk);
        }
        hasher.finalize()
    }

    /// Get a `Bytes` slice
    #[must_use]
    pub fn slice(&self) -> &[Bytes] {
        &self.0
    }

    /// Returns the total size of the `BytesList`
    pub fn size(&self) -> usize {
        self.0.iter().map(Bytes::len).sum()
    }

    /// Add new `Bytes` to the `BytesList`
    pub fn add(&mut self, bytes: Bytes) {
        self.0.push(bytes);
    }

    /// Reads the content from its start, without copying it into one piece first. Every call
    /// starts over, so an upload that is sent again takes a new reader.
    #[must_use]
    pub fn reader(&self) -> BytesListReader<'_> {
        BytesListReader {
            chunk: &[],
            rest: self.0.iter(),
            left: self.0.iter().map(|bytes| bytes.len() as u64).sum(),
        }
    }
}

/// A position in a [`BytesList`]; see [`BytesList::reader`].
#[derive(Debug)]
pub struct BytesListReader<'a> {
    /// What is left of the chunk at the position.
    chunk: &'a [u8],
    /// The chunks after it.
    rest: std::slice::Iter<'a, Bytes>,
    /// The bytes in both.
    left: u64,
}

impl<'a> BytesListReader<'a> {
    /// The number of bytes not read yet.
    #[must_use]
    pub const fn left(&self) -> u64 {
        self.left
    }

    /// Takes the next bytes that lie in one piece, at most `max`. Empty only at the end or
    /// if `max` is 0.
    fn take_piece(&mut self, max: usize) -> &'a [u8] {
        while self.chunk.is_empty() {
            let Some(next) = self.rest.next() else {
                return &[];
            };
            self.chunk = next;
        }
        let (piece, chunk) = self.chunk.split_at(max.min(self.chunk.len()));
        self.chunk = chunk;
        self.left -= piece.len() as u64;
        piece
    }

    /// Reads `data.len()` bytes and returns whether they are `data`. After `false` the
    /// position is anywhere up to the end of those bytes.
    #[must_use]
    pub fn next_is(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let piece = self.take_piece(data.len());
            let Some(rest) = data.strip_prefix(piece).filter(|_| !piece.is_empty()) else {
                return false;
            };
            data = rest;
        }
        true
    }
}

impl Read for BytesListReader<'_> {
    /// Fills `buf` across chunks and never fails. An HTTP body is sent one read at a time, so
    /// a read that ended with its chunk would send every small blob of a pack on its own.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            let piece = self.take_piece(buf.len() - filled);
            if piece.is_empty() {
                break;
            }
            buf[filled..filled + piece.len()].copy_from_slice(piece);
            filled += piece.len();
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod bytes_list_tests {
    use super::*;

    /// Chunks of these sizes, and their content in one piece.
    fn list(sizes: &[usize]) -> (BytesList, Vec<u8>) {
        let flat: Vec<u8> = (0..=u8::MAX).cycle().take(sizes.iter().sum()).collect();
        let mut list = BytesList::default();
        let mut at = 0;
        for size in sizes {
            list.add(Bytes::copy_from_slice(&flat[at..at + size]));
            at += size;
        }
        (list, flat)
    }

    #[test]
    fn a_reader_fills_the_buffer_across_chunks_and_starts_over() -> io::Result<()> {
        let (list, flat) = list(&[0, 3, 0, 0, 5, 300, 1, 0]);
        for size in [1, 4, 7, 128, 400] {
            let mut reader = list.reader();
            assert_eq!(reader.left(), flat.len() as u64);
            assert_eq!(reader.read(&mut [])?, 0);
            let mut buf = vec![0; size];
            for expected in flat.chunks(size) {
                let n = reader.read(&mut buf)?;
                assert_eq!(&buf[..n], expected);
            }
            assert_eq!(reader.left(), 0);
            assert_eq!(reader.read(&mut buf)?, 0);
        }
        for empty in [BytesList::default(), BytesList::from(Vec::new())] {
            assert_eq!(empty.reader().left(), 0);
            assert_eq!(empty.reader().read(&mut [0; 4])?, 0);
        }
        Ok(())
    }

    #[test]
    fn a_reader_compares_across_chunks() {
        let (list, flat) = list(&[0, 3, 0, 5, 300, 0]);
        for size in [1, 4, 7, 128, 400] {
            let mut reader = list.reader();
            assert!(flat.chunks(size).all(|data| reader.next_is(data)));
            assert_eq!(reader.left(), 0);
            assert!(reader.next_is(&[]));
            assert!(!reader.next_is(&[0]));
        }
        let mut other = flat.clone();
        other[6] ^= 1;
        assert!(!list.reader().next_is(&other));
        let mut longer = flat;
        longer.push(0);
        assert!(!list.reader().next_is(&longer));
    }
}

/// Trait for backends that can write.
/// This trait is implemented by all backends that can write data.
pub trait WriteBackend: ReadBackend {
    /// Creates a new backend.
    ///
    /// # Errors
    ///
    /// * If the backend could not be created.
    ///
    /// # Returns
    ///
    /// The result of the creation.
    fn create(&self) -> RusticResult<()>;

    /// Writes a file named by its content.
    ///
    /// If the name is taken, the write succeeds when the backend finds that the stored bytes
    /// equal `content`, so a retry after a lost reply is idempotent. It fails if they differ
    /// or cannot be compared. A backend may take the store's word that it wrote the file
    /// instead of reading it back. An observed failure to make the file durable is an error
    /// even if the bytes are in place. Only the config, which has a fixed name, may be
    /// replaced; [`Self::write_new`] never does that.
    ///
    /// # Arguments
    ///
    /// * `file` - The file being written.
    /// * `id` - The id of the file.
    /// * `content` - The data to write.
    ///
    /// # Errors
    ///
    /// * If the data could not be written.
    /// * If the name is taken by different bytes.
    ///
    /// # Returns
    ///
    /// The result of the write.
    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()>;

    /// Publishes a file that must not exist yet, as `init` does with the config and key.
    ///
    /// The file is created only if the name is free; an existing file is never replaced.
    /// If the name is taken, the call succeeds only if the stored bytes equal `content`, so
    /// a retry after a lost reply (or a re-run of the same write) is idempotent while a
    /// different file another writer published makes it fail. An observed durability
    /// error fails the write even if the bytes are already in place. This cannot
    /// establish the durability of a directory entry on Windows or of a remote store.
    ///
    /// Success can rest on an acknowledgement alone if read-back failed. Before
    /// retiring any original, read and verify its replacement from the store,
    /// bypassing the cache.
    ///
    /// # Errors
    ///
    /// * If the file could not be written.
    /// * If a different file already exists under the name (code [`FILE_EXISTS`]).
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()>;

    /// Removes the given file. The removal can be lost on a crash. Do not use this
    /// to order the removal of indexes and the packs they name.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    ///
    /// # Returns
    ///
    /// The result of the removal.
    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()>;
}

#[cfg(test)]
pub(crate) mod scripted;

impl WriteBackend for Arc<dyn WriteBackend> {
    fn create(&self) -> RusticResult<()> {
        self.deref().create()
    }
    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        self.deref().write_bytes(file, id, content)
    }
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.deref().write_new(tpe, id, content)
    }
    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        self.deref().remove(tpe, id)
    }
}

impl ReadBackend for Arc<dyn WriteBackend> {
    fn location(&self) -> String {
        self.deref().location()
    }
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.deref().list_with_size(tpe)
    }
    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        self.deref().list(tpe)
    }
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.deref().read_partial(tpe, id, offset, length)
    }
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.deref().read_full_at_most(tpe, id, limit)
    }
    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        self.deref()
            .read_full_verified_at_most(tpe, id, limit, warnings)
    }
    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        self.deref().read_full_into(tpe, id, sink)
    }
    fn read_partial_checked(
        &self,
        file: BackendFile,
        id: &Id,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        self.deref()
            .read_partial_checked(file, id, offset, length, check, warnings)
    }
}

impl std::fmt::Debug for dyn WriteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WriteBackend{{{}}}", self.location())
    }
}

/// Information about an entry to be able to open it.
///
/// # Type Parameters
///
/// * `O` - The type of the open information.
#[derive(Debug, Clone)]
pub struct ReadSourceEntry<O> {
    /// Logical path used for tree placement, independent of how `open` finds the data.
    pub path: PathBuf,

    /// The node information of the entry.
    pub node: Node,

    /// Information about how to open the entry.
    pub open: Option<O>,
}

impl<O> ReadSourceEntry<O> {
    /// A directory entry for `path` with made-up metadata, for a source that cannot read the
    /// directory. `None` for the Unix root directory, which has no node.
    ///
    /// The directory must be traversable. On Unix its owner is the backup process, as with a
    /// directory it creates: without explicit ids, restic restores it as UID and GID 0, which
    /// may be unmapped.
    ///
    /// Nothing here may look read. The node has no inode and no times. A nonzero inode is the
    /// evidence that a directory's metadata was read from a real one, so a restore must leave
    /// the metadata of an existing directory alone where the node has none.
    #[must_use]
    pub fn synthesised_directory(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        let (uid, gid) = effective_owner();
        let meta = node::Metadata {
            mode: Some(0o755),
            #[cfg(unix)]
            uid: Some(uid),
            #[cfg(unix)]
            gid: Some(gid),
            ..node::Metadata::default()
        };
        let name = stored_name(path)?;
        Some(Self {
            path: path.to_path_buf(),
            node: Node::new_node(&name, node::NodeType::Dir, meta),
            open: None,
        })
    }

    /// [`Self::synthesised_directory`] for each directory from the top down to `path`, for
    /// sources that make up their entries.
    #[must_use]
    pub fn synthesised_directories(path: &Path) -> Vec<Self> {
        let mut entries: Vec<_> = path
            .ancestors()
            .filter_map(Self::synthesised_directory)
            .collect();
        entries.reverse();
        entries
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn effective_owner() -> (u32, u32) {
    // SAFETY: These functions have no arguments or caller preconditions.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

/// The name of the node that stores `path`: its last component, or a Windows drive's letter.
/// `None` for the Unix root directory, whose entries are the snapshot's root tree.
#[must_use]
pub fn stored_name(path: &Path) -> Option<std::borrow::Cow<'_, std::ffi::OsStr>> {
    crate::blob::tree::stored_names(path).last()
}

/// Trait for backends that can read and open sources.
/// This trait is implemented by all backends that can read data and open from a source.
pub trait ReadSourceOpen {
    /// The Reader used for this source
    type Reader: Read + Send + 'static;

    /// Opens the source.
    ///
    /// # Errors
    ///
    /// * If the source could not be opened.
    ///
    /// # Result
    ///
    /// The reader used to read from the source.
    fn open(self) -> RusticResult<Self::Reader>;
}

/// blanket implementation for readers
impl<T: Read + Send + 'static> ReadSourceOpen for T {
    type Reader = T;
    fn open(self) -> RusticResult<Self::Reader> {
        Ok(self)
    }
}

/// A scan failure and the logical source path at which it occurred.
#[derive(Debug)]
pub struct ReadSourceError {
    /// Logical source path, before mapping to a shadow or other read location.
    pub path: PathBuf,
    /// Details of the scan failure.
    pub error: Box<RusticError>,
}

/// Trait for backends that can read from a source.
///
/// This trait is implemented by all backends that can read data from a source.
pub trait ReadSource: Sync + Send {
    /// The type used to handle open source files
    type Open: ReadSourceOpen;
    /// The iterator we use to iterate over the source entries
    type Iter: Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

    /// The logical roots [`ReadSource::entries`] walks, in its order: the snapshot's
    /// `paths`. The archive takes them from here, so the paths a snapshot names and the
    /// roots it walked cannot be two lists.
    fn roots(&self) -> &[PathBuf];

    /// Entries must be unique logical paths, depth-first with each directory preceding
    /// its descendants and each subtree contiguous. That includes the directories above the
    /// roots: an entry whose directory did not come before it stops the backup. Sibling
    /// order is free: the parent
    /// looks nodes up by name, and tree serialization orders decoded names by bytes.
    ///
    /// One thread at a time runs the iterator, ahead of the files being read: up to
    /// [`MAX_UNOPENED_ENTRIES`](crate::MAX_UNOPENED_ENTRIES) entries it gave out wait to be
    /// opened. What an entry's `open` holds is held that many times.
    fn entries(&self) -> Self::Iter;
}

#[cfg(test)]
mod atomic_file_tests {
    use super::*;
    use hodd_test_fixture::TestDir;
    use std::fs;

    #[test]
    fn failed_writes_remove_the_temporary_file() -> anyhow::Result<()> {
        struct BrokenReader;

        impl Read for BrokenReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }

        let dir = TestDir::new()?;
        let target = dir.path().join("store");
        fs::write(&target, b"old")?;
        let reader = Read::chain(b"partial".as_slice(), BrokenReader);
        assert!(write_atomically(dir.path(), "store", &target, reader, None, true, None).is_err());
        let missing_parent = target.join("missing");
        let file = AtomicFile::new(dir.path(), "store", None)?;
        assert!(file.commit(&missing_parent, true).is_err());
        assert_eq!(fs::read(&target)?, b"old");
        assert_eq!(
            fs::read_dir(dir.path())?
                .collect::<io::Result<Vec<_>>>()?
                .len(),
            1
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn atomic_no_replace_publishes_once_and_cleans_up_after_collision() -> anyhow::Result<()> {
        let dir = TestDir::new()?;
        let target = dir.path().join("store");
        for (content, published) in [(b"first".as_slice(), true), (b"second".as_slice(), false)] {
            assert_eq!(
                write_atomically(dir.path(), "store", &target, content, None, false, None)?,
                published
            );
            assert_eq!(fs::read(&target)?, b"first");
            let mut entries = fs::read_dir(dir.path())?;
            assert_eq!(
                entries.next().transpose()?.map(|entry| entry.path()),
                Some(target.clone())
            );
            assert!(entries.next().is_none());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replace_keeps_open_ntfs_reader_on_old_file() -> anyhow::Result<()> {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY;

        let dir = TestDir::new()?;
        let target = dir.path().join("store");
        fs::write(&target, b"old")?;
        // File::open shares read, write and delete on Windows.
        let mut reader = File::open(&target)?;
        let new = b"new".as_slice();
        assert!(!write_atomically(
            dir.path(),
            "store",
            &target,
            new,
            None,
            false,
            None
        )?);
        assert_eq!(fs::read(&target)?, b"old");
        assert!(write_atomically(
            dir.path(),
            "store",
            &target,
            new,
            None,
            true,
            None
        )?);
        let mut old = Vec::new();
        _ = reader.read_to_end(&mut old)?;
        assert_eq!(old, b"old");
        assert_eq!(fs::read(&target)?, b"new");
        assert_eq!(
            fs::metadata(&target)?.file_attributes() & FILE_ATTRIBUTE_TEMPORARY,
            0
        );
        assert_eq!(
            fs::read_dir(dir.path())?
                .collect::<io::Result<Vec<_>>>()?
                .len(),
            1
        );
        Ok(())
    }
}
