//! Module for backend related functionality.
pub(crate) mod cache;
pub(crate) mod decrypt;
pub(crate) mod dry_run;
pub(crate) mod layout;
pub(crate) mod node;

use std::{
    io::Read,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

use bytes::{Buf, Bytes, buf::Reader};
use enum_map::Enum;
use log::trace;

#[cfg(test)]
use mockall::mock;

use serde_derive::{Deserialize, Serialize};

use crate::{
    backend::node::Node,
    crypto::hasher::{Hasher, hash},
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
};

/// Error code of a repository file whose stored bytes do not hash to its id.
pub const FILE_ID_MISMATCH: &str = "C004";
/// Error code of a blob whose plaintext does not hash to its id.
pub const BLOB_ID_MISMATCH: &str = "C005";
/// Error code of [`WriteBackend::write_new`] finding a different file under the name.
pub const FILE_EXISTS: &str = "C008";
/// Error code of a repository file that was read but cannot be decrypted, decompressed or
/// parsed.
pub const FILE_UNDECODABLE: &str = "C009";
/// Error code of a repository file that exceeds its read ceiling.
pub const FILE_TOO_LARGE: &str = "C010";

const TEMP_INFIX: &str = "-tmp-";

/// Checks the bytes found under a name [`WriteBackend::write_new`] could not claim.
///
/// # Errors
///
/// * If `existing` is not `content` (code [`FILE_EXISTS`]).
pub fn check_existing(tpe: FileType, id: &Id, existing: &[u8], content: &[u8]) -> RusticResult<()> {
    if existing == content {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::Backend,
        "{tpe}:{id} already exists with other content. Another writer got there first.",
    )
    .attach_context("tpe", tpe.to_string())
    .attach_context("id", id.to_hex().to_string())
    .attach_error_code(FILE_EXISTS))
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
    let mut hasher = Hasher::new();
    data.slice().iter().for_each(|b| hasher.update(b));
    check_id(tpe, id, hasher.finalize())
}

pub(crate) fn check_id(tpe: FileType, id: &Id, actual: Id) -> RusticResult<()> {
    if actual == *id {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::Verification,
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
/// The cache evicts such leftovers when it is opened (`layout::remove_stale_cache_temps`).
/// In a local repository hodd leaves them alone on purpose: restic writes temporary files
/// there under the same `<name>-tmp-` prefix, and an age cutoff cannot prove a writer of
/// either tool dead, so a backup client deleting them could break a live writer.
///
/// This does not sync the directory; a caller that needs the rename to survive a crash
/// syncs it afterwards (`layout::sync_dir`), as the local backend does on Unix (on Windows
/// `sync_dir` does nothing).
///
/// On Unix the file gets mode 0666 less the umask, as a plain file creation would (and not
/// tempfile's owner-only default), so files stay readable for the other accounts the
/// umask allows, e.g. a group sharing a local repository.
///
/// With `replace` the rename replaces an existing `target`. Without it the rename fails if
/// `target` exists (no-replace rename on Linux and Windows, link and unlink elsewhere), and
/// the function returns `Ok(false)` without touching `target`; otherwise it returns
/// `Ok(true)`.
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
) -> RusticResult<bool> {
    let mut file = AtomicFile::new(dir, stem)?;
    let tmp = &mut file.tmp;
    if let Some(length) = length {
        tmp.as_file()
            .set_len(length)
            .map_err(|err| io_err("Failed to set the length of `{path}`.", tmp.path(), err))?;
    }
    _ = std::io::copy(&mut reader, tmp.as_file_mut())
        .map_err(|err| io_err("Failed to write to `{path}`.", tmp.path(), err))?;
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
/// [`AtomicFile::commit`] (see [`write_atomically`]); dropping it removes it.
#[derive(Debug)]
pub(crate) struct AtomicFile {
    tmp: tempfile::NamedTempFile,
}

fn io_err(what: &'static str, path: &Path, err: std::io::Error) -> Box<RusticError> {
    RusticError::with_source(ErrorKind::InputOutput, what, err)
        .attach_context("path", path.display().to_string())
}

impl AtomicFile {
    /// Creates the temporary file `<stem>-tmp-<random>` in `dir`.
    ///
    /// # Errors
    ///
    /// * If the file could not be created.
    pub(crate) fn new(dir: &Path, stem: &str) -> RusticResult<Self> {
        let prefix = format!("{stem}{TEMP_INFIX}");
        let mut builder = tempfile::Builder::new();
        _ = builder.prefix(&prefix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // tempfile passes the mode to open(2), so the umask still applies
            _ = builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let tmp = builder
            .tempfile_in(dir)
            .map_err(|err| io_err("Failed to create a temporary file in `{path}`.", dir, err))?;
        Ok(Self { tmp })
    }

    /// Appends `data`.
    ///
    /// # Errors
    ///
    /// * If the write failed.
    pub(crate) fn write(&mut self, data: &[u8]) -> RusticResult<()> {
        use std::io::Write;
        self.tmp
            .as_file_mut()
            .write_all(data)
            .map_err(|err| io_err("Failed to write to `{path}`.", self.tmp.path(), err))
    }

    /// Syncs the file and renames it to `target`; see [`write_atomically`] for `replace`
    /// and the result. On error the temporary file is removed.
    ///
    /// # Errors
    ///
    /// * If the file could not be synced or renamed.
    pub(crate) fn commit(self, target: &Path, replace: bool) -> RusticResult<bool> {
        let tmp = self.tmp;
        tmp.as_file()
            .sync_all()
            .map_err(|err| io_err("Failed to sync `{path}` to disk.", tmp.path(), err))?;
        // On error the temporary file is removed when `tmp` (or `err.file`) is dropped.
        let persisted = if replace {
            tmp.persist(target)
        } else {
            tmp.persist_noclobber(target)
        };
        match persisted {
            Ok(_) => Ok(true),
            Err(err) if !replace && err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok(false)
            }
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to move `{path_tmp}` to `{path}`",
                err.error,
            )
            .attach_context("path_tmp", err.file.path().display().to_string())
            .attach_context("path", target.display().to_string())
            .ask_report()),
        }
    }
}

/// All repository file types.
pub const ALL_FILE_TYPES: [FileType; 4] = [
    FileType::Key,
    FileType::Snapshot,
    FileType::Index,
    FileType::Pack,
];

/// Type for describing the kind of a file that can occur.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum, derive_more::Display)]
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
    /// Snapshots
    #[serde(rename = "snapshot")]
    Snapshot,
    /// Data
    #[serde(rename = "pack")]
    Pack,
}

impl FileType {
    /// Returns the directory name of the file type.
    #[must_use]
    pub const fn dirname(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Snapshot => "snapshots",
            Self::Index => "index",
            Self::Key => "keys",
            Self::Pack => "data",
        }
    }

    /// Returns if the file type is cacheable.
    const fn is_cacheable(self) -> bool {
        match self {
            Self::Config | Self::Key | Self::Pack => false,
            Self::Snapshot | Self::Index => true,
        }
    }
}

/// Trait for backends that can read.
///
/// This trait is implemented by all backends that can read data.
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

    /// Reads full data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes>;

    /// Reads partial data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file should be cached.
    /// * `offset` - The offset to read from.
    /// * `length` - The length to read.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes>;

    /// Reads full data of the given file and checks it against its id (see
    /// [`verify_file_id`]).
    ///
    /// A caching backend serves a cached copy only if it passes the check, falls back to
    /// the store otherwise, and caches only data that passed.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If the data does not match the id.
    fn read_full_verified(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.read_full_verified_at_most(tpe, id, u32::MAX)
    }

    /// Reads full data of the given file, refusing a file longer than `limit` bytes.
    ///
    /// `limit` is a ceiling, not the expected size: a shorter file is returned. A backend
    /// that can learn the length before reading the body (REST) refuses a longer file
    /// without buffering it; the default reads the file and then checks its length.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If it is longer than `limit` (code [`FILE_TOO_LARGE`]).
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        let data = self.read_full(tpe, id)?;
        check_at_most(tpe, id, data.len() as u64, limit)?;
        Ok(data)
    }

    /// [`ReadBackend::read_full_verified`] with the ceiling of
    /// [`ReadBackend::read_full_at_most`].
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
    ) -> RusticResult<Bytes> {
        let data = self.read_full_at_most(tpe, id, limit)?;
        verify_file_id(tpe, id, &data)?;
        Ok(data)
    }

    /// Reads full data of the given file into `sink`, in pieces as it arrives.
    ///
    /// [`FileSink::restart`] is called before each attempt hands over its first byte, so a
    /// backend that retries a broken transfer gives the sink a clean start; the sink holds
    /// only what the last attempt delivered once this returns `Ok`. An attempt that fails
    /// before its body (a refused reply, a transport error) may leave the sink as the
    /// previous attempt left it. The default reads the whole
    /// file and hands it over in one piece; a backend that can stream (REST) does not
    /// hold the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If `sink` fails; that ends the read without a retry.
    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        let data = self.read_full(tpe, id)?;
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
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If `check` fails.
    fn read_partial_checked(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
    ) -> RusticResult<Bytes> {
        check(self.read_partial(tpe, id, cacheable, offset, length)?)
    }
}

/// Trait for Searching in a backend.
///
/// This trait is implemented by all backends that can be searched in.
///
/// # Note
///
/// This trait is used to find the id of a snapshot that contains a given file name.
pub trait FindInBackend: ReadBackend {
    /// Finds the id of the file starting with the given string.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The type of the strings.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `vec` - The strings to search for.
    ///
    /// # Errors
    ///
    /// * If no id could be found.
    /// * If the id is not unique.
    ///
    /// # Note
    ///
    /// This function is used to find the id of a snapshot.
    fn find_starts_with<T: AsRef<str>>(&self, tpe: FileType, vec: &[T]) -> RusticResult<Vec<Id>> {
        Id::find_starts_with_from_iter(vec, self.list(tpe)?)
    }

    /// Finds the ids of the files starting with the given strings.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The type of the strings.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `ids` - The strings to search for.
    ///
    /// # Errors
    ///
    /// * If the string is not a valid hexadecimal string
    /// * If no id could be found.
    /// * If the id is not unique.
    fn find_ids<T: AsRef<str>>(&self, tpe: FileType, ids: &[T]) -> RusticResult<Vec<Id>> {
        ids.iter()
            .map(|id| id.as_ref().parse())
            .collect::<RusticResult<Vec<_>>>()
            .or_else(|err|{
                trace!("no valid IDs given: {err}, searching for ID starting with given strings instead");
                self.find_starts_with(tpe, ids)})
    }
}

impl<T: ReadBackend> FindInBackend for T {}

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
    /// Turn this `BytesList` into  `Vec<Bytes>`
    #[must_use]
    pub fn into_vec(self) -> Vec<Bytes> {
        self.0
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

    /// Turn this `BytesList` into a `Read`er
    #[must_use]
    pub fn reader(self) -> BytesListReader {
        let mut remaining = self.0.into_iter();
        let reader = remaining.next().unwrap_or_default().reader();
        BytesListReader { remaining, reader }
    }
}

#[derive(Debug)]
pub struct BytesListReader {
    remaining: std::vec::IntoIter<Bytes>,
    reader: Reader<Bytes>,
}

impl Read for BytesListReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.reader.read(buf) {
                Ok(0) => match self.remaining.next() {
                    None => break Ok(0),
                    Some(bytes) => self.reader = bytes.reader(),
                },
                result => break result,
            }
        }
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
    fn create(&self) -> RusticResult<()> {
        Ok(())
    }

    /// Writes bytes to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the data can be cached.
    /// * `buf` - The data to write.
    ///
    /// # Errors
    ///
    /// * If the data could not be written.
    ///
    /// # Returns
    ///
    /// The result of the write.
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()>;

    /// Publishes a file that must not exist yet, as `init` does with the config and key.
    ///
    /// The file is created only if the name is free; an existing file is never replaced.
    /// If the name is taken, the call succeeds only if the stored bytes equal `content`, so
    /// a retry after a lost reply (or a re-run of the same write) is idempotent while a
    /// file another writer published makes it fail. Durability errors are never excused:
    /// a write that may not survive a crash fails even if the bytes are already in place.
    ///
    /// # Errors
    ///
    /// * If the file could not be written.
    /// * If a different file already exists under the name (code [`FILE_EXISTS`]).
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()>;

    /// Removes the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    ///
    /// # Returns
    ///
    /// The result of the removal.
    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()>;
}

#[cfg(test)]
mock! {
    pub(crate) Backend {}

    impl ReadBackend for Backend{
        fn location(&self) -> String;
        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>>;
        fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes>;
        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            cacheable: bool,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes>;
    }

    impl WriteBackend for Backend {
        fn create(&self) -> RusticResult<()>;
        fn write_bytes(&self, tpe: FileType, id: &Id, cacheable: bool, content: BytesList) -> RusticResult<()>;
        fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()>;
        fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()>;
    }
}

impl WriteBackend for Arc<dyn WriteBackend> {
    fn create(&self) -> RusticResult<()> {
        self.deref().create()
    }
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        self.deref().write_bytes(tpe, id, cacheable, content)
    }
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.deref().write_new(tpe, id, content)
    }
    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        self.deref().remove(tpe, id, cacheable)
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
    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.deref().read_full(tpe, id)
    }
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.deref()
            .read_partial(tpe, id, cacheable, offset, length)
    }
    fn read_full_verified(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.deref().read_full_verified(tpe, id)
    }
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.deref().read_full_at_most(tpe, id, limit)
    }
    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
    ) -> RusticResult<Bytes> {
        self.deref().read_full_verified_at_most(tpe, id, limit)
    }
    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        self.deref().read_full_into(tpe, id, sink)
    }
    fn read_partial_checked(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
    ) -> RusticResult<Bytes> {
        self.deref()
            .read_partial_checked(tpe, id, cacheable, offset, length, check)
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
    /// The path of the entry.
    pub path: PathBuf,

    /// The node information of the entry.
    pub node: Node,

    /// Information about how to open the entry.
    pub open: Option<O>,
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

/// Trait for backends that can read from a source.
///
/// This trait is implemented by all backends that can read data from a source.
pub trait ReadSource: Sync + Send {
    /// The type used to handle open source files
    type Open: ReadSourceOpen;
    /// The iterator we use to iterate over the source entries
    type Iter: Iterator<Item = RusticResult<ReadSourceEntry<Self::Open>>>;

    /// Returns the size of the source.
    ///
    /// # Errors
    ///
    /// * If the size could not be determined.
    ///
    /// # Returns
    ///
    /// The size of the source, if it is known.
    fn size(&self) -> RusticResult<Option<u64>>;

    /// Returns an iterator over the entries of the source.
    fn entries(&self) -> Self::Iter;
}

/// The backends a repository can be initialized and operated on
///
/// # Note
///
/// This struct is used to initialize a [`Repository`].
///
/// [`Repository`]: crate::Repository
#[derive(Debug, Clone)]
pub struct RepositoryBackends {
    /// The main repository of this [`RepositoryBackends`].
    repository: Arc<dyn WriteBackend>,
}

impl RepositoryBackends {
    /// Creates a new [`RepositoryBackends`].
    ///
    /// # Arguments
    ///
    /// * `repository` - The main repository of this [`RepositoryBackends`].
    pub fn new(repository: Arc<dyn WriteBackend>) -> Self {
        Self { repository }
    }

    /// Returns the repository of this [`RepositoryBackends`].
    #[must_use]
    pub fn repository(&self) -> Arc<dyn WriteBackend> {
        self.repository.clone()
    }
}
