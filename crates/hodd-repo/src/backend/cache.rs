use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use bytes::Bytes;
use log::trace;

use crate::{
    ReadWarningSink, RepositoryWarning,
    backend::{
        AtomicFile, BackendFile, BytesList, FileSink, FileType, ReadBackend, ReadFault,
        WriteBackend, check_id, check_range, ensure_type_dir, io_err,
        keyed_lock::KeyedLock,
        layout::{
            CACHEDIR_TAG_TEMP_PREFIX, PreparedDirs, RepoLayout, STALE_TEMP_AGE, ensure_shard_dir,
            is_link, remove_stale_cache_temps,
        },
        read_file_at_most, read_file_range, read_twice_if_bad, read_verified, report_reread,
        verify_file_id, verify_file_id_list, with_first_failure, write_atomically,
    },
    crypto::hasher::Hasher,
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::configfile::RepositoryId,
};

/// Contents of `CACHEDIR.TAG`: the signature line of the Cache Directory Tagging
/// specification (bford.info/cachedir), then a comment.
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by hodd.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";

/// Makes `dir`'s `CACHEDIR.TAG` begin with the specification's signature line: a tag
/// that does is kept as it is, anything else (missing, or left empty or torn by a
/// failed write) is replaced atomically with [`CACHEDIR_TAG`].
fn ensure_cachedir_tag(dir: &Path, warnings: &ReadWarningSink) -> io::Result<()> {
    use std::io::{Read, Write};
    let path = dir.join("CACHEDIR.TAG");
    let signature = CACHEDIR_TAG.lines().next().unwrap_or_default().as_bytes();
    let mut head = Vec::with_capacity(signature.len());
    match File::open(&path) {
        Ok(file) => {
            _ = file
                .take(u64::try_from(signature.len()).unwrap_or(u64::MAX))
                .read_to_end(&mut head)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if head == signature {
        return Ok(());
    }
    let mut tmp = crate::durable::TempFile::create(dir, CACHEDIR_TAG_TEMP_PREFIX)?
        .report_cleanup_to(Some(report_leftover(warnings)));
    tmp.write_all(CACHEDIR_TAG.as_bytes())?;
    _ = tmp.commit(&path, true)?;
    Ok(())
}

/// Backend that caches data.
///
/// This backend caches data in a directory.
/// It can be used to cache data from a remote backend.
///
/// # Type Parameters
///
/// * `BE` - The backend to cache.
#[derive(Clone)]
pub struct CachedBackend {
    /// The backend to cache.
    be: Arc<dyn WriteBackend>,
    /// The cache.
    cache: Cache,
    /// Serializes cache changes for the same id. A fill holds the guard across the
    /// store read, including network retries and backoff, through cache publication.
    /// A removal of that id waits for the fill; other ids can proceed.
    lock_pool: Arc<KeyedLock<Id>>,
    /// Packs whose content was wrong on both reads of a fill. Every tree wanted from such
    /// a pack downloads it whole, so later fills read it once, which still notices a store
    /// that recovered, until one succeeds.
    reread_spent: Arc<Mutex<HashSet<Id>>>,
    /// Receives the events of operations that are not given a sink of their own.
    read_warnings: ReadWarningSink,
}

impl fmt::Debug for CachedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedBackend")
            .field("be", &self.be)
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl CachedBackend {
    /// Create a new [`CachedBackend`] from a given backend.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend to cache.
    pub fn new_cache(
        be: Arc<dyn WriteBackend>,
        cache: Cache,
        read_warnings: ReadWarningSink,
    ) -> Arc<dyn WriteBackend> {
        let lock_pool = Arc::new(KeyedLock::default());
        Arc::new(Self {
            be,
            cache,
            lock_pool,
            reread_spent: Arc::default(),
            read_warnings,
        })
    }

    fn read_full_cached(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
        verify_store: bool,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        let from_store = || {
            if verify_store {
                self.be.read_full_verified_at_most(tpe, id, limit, warnings)
            } else {
                self.be.read_full_at_most(tpe, id, limit)
            }
        };
        if !tpe.may_be_cached() {
            return from_store();
        }
        let from_cache = || match self.cache.read_full_at_most(tpe, id, limit) {
            Ok(Some(data)) => verify_file_id(tpe, id, &data).map(|()| Some(data)),
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        // A full read has no pack hint. A verified existing pack is usable, but a
        // miss cannot admit another pack without knowing its blob type.
        match from_cache() {
            Ok(Some(data)) => return Ok(data),
            result if !BackendFile::from(tpe).admits_cache() => {
                let cached_failure = result.err();
                let data = from_store()
                    .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
                report_recovered_read(warnings, tpe, id, cached_failure.as_deref());
                return Ok(data);
            }
            _ => {}
        }
        // Under the lock, look again: another thread may have refilled it meanwhile.
        let guard = self.lock_pool.lock(*id);
        let cached_failure = match from_cache() {
            Ok(Some(data)) => return Ok(data),
            Ok(None) => None,
            Err(err) => Some(err),
        };
        let (data, first) = read_verified(&*self.be, tpe, id, limit)
            .map_err(|fault| with_cached_failure(fault.into_error(), cached_failure.as_deref()))?;
        // Failures only warn, the data is still returned.
        if let Err(err) = self
            .cache
            .write_bytes(tpe, id, &data.clone().into(), warnings)
        {
            report_cache_write_failure(warnings, tpe, id, &err);
        }
        drop(guard);
        report_recovered_read(warnings, tpe, id, cached_failure.as_deref());
        report_reread(warnings, tpe, id, first.as_deref());
        Ok(data)
    }

    /// Streams a whole file from the store through a hasher into a temporary cache file,
    /// keeping only the range in memory. Content that does not hash to `id` is read once
    /// more, unless that was tried before (see `reread_spent`). The caller holds the lock
    /// of `id`.
    fn fill(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
        warnings: &ReadWarningSink,
    ) -> RusticResult<(Filled, Option<Box<RusticError>>)> {
        let read = || {
            let mut sink = Fill {
                cache: &self.cache,
                read_warnings: warnings,
                tpe,
                id,
                file: None,
                hasher: Hasher::new(),
                len: 0,
                start: u64::from(offset),
                end: u64::from(offset) + u64::from(length),
                range: Vec::new(),
            };
            self.be.read_full_into(tpe, id, &mut sink)?;
            // A store copy that fails its id is refused as a whole, even if the requested
            // range would pass the caller's check, which is not required to prove anything.
            // The temporary file is dropped, and so removed, unpublished.
            check_id(tpe, id, sink.hasher.finalize()).map_err(ReadFault::BadBytes)?;
            Ok(Filled {
                file: sink.file,
                len: sink.len,
                range: sink.range,
            })
        };
        let spent = || {
            self.reread_spent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let once = spent().contains(id);
        let filled = if once {
            read().map(|filled| (filled, None))
        } else {
            read_twice_if_bad(read)
        };
        match filled {
            Ok(filled) => {
                if once {
                    _ = spent().remove(id);
                }
                Ok(filled)
            }
            Err(fault) => {
                if matches!(fault, ReadFault::BadBytes(_)) {
                    _ = spent().insert(*id);
                }
                Err(fault.into_error())
            }
        }
    }
}

/// Reports a read served by the store because the cached copy was unusable.
fn report_recovered_read(
    warnings: &ReadWarningSink,
    tpe: FileType,
    id: &Id,
    cached_failure: Option<&RusticError>,
) {
    if let Some(err) = cached_failure {
        warnings(RepositoryWarning::RecoveredRead {
            message: format!(
                "read {tpe}:{id} from the repository after the cached copy failed: {}",
                err.display_log()
            ),
        });
    }
}

impl ReadBackend for CachedBackend {
    /// Returns the location of the backend as a String.
    fn location(&self) -> String {
        self.be.location()
    }

    /// Lists all files with their size of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the backend does not support listing files.
    ///
    /// # Returns
    ///
    /// A vector of tuples containing the id and size of the files.
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        let list = self.be.list_with_size(tpe)?;

        if tpe.may_be_cached()
            && let Err(err) = self
                .cache
                .remove_not_in_list(tpe, &list, &self.read_warnings)
        {
            (self.read_warnings)(RepositoryWarning::CacheMaintenanceFailed {
                message: format!(
                    "cache: cannot list cached {tpe} files: {}",
                    err.display_log()
                ),
            });
        }

        Ok(list)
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
    ///
    /// # Returns
    ///
    /// The data read.
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.read_full_cached(tpe, id, limit, false, &self.read_warnings)
    }

    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        self.be.read_full_into(tpe, id, sink)
    }

    /// Reads partial data of the given file, bypassing the cache.
    ///
    /// A range cannot be checked against the id of the whole file, so an unchecked partial
    /// read neither uses nor fills the cache; cached ranges are served only through
    /// [`ReadBackend::read_partial_checked`].
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.be.read_partial(tpe, id, offset, length)
    }

    /// Reads and verifies the given file, from the cache if the cached copy verifies.
    ///
    /// This read path leaves an unusable cached copy in place until it can replace it
    /// with a verified store copy, for file types eligible to fill the cache. Cache
    /// eviction runs separately and can remove a copy another process just published
    /// if it acts on an older store listing or index view.
    ///
    /// A cached copy longer than `limit` is unusable like a damaged one.
    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        self.read_full_cached(tpe, id, limit, true, warnings)
    }

    /// Reads a range through `check`, from the cache if the cached range passes it.
    ///
    /// On a miss, or if the cached range fails `check`, the whole file is read from the
    /// store, and once more if it does not hash to its id, unless both reads of an earlier
    /// fill had failed so already (see `reread_spent`). If it still does not, it is
    /// refused (and not cached). Otherwise it replaces the cached copy whether or not the
    /// requested range then passes `check` (a damaged index entry does not make a good pack
    /// bad). A range that fails then is not read again: the pack is known to be intact.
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
        if !file.admits_cache() {
            return self
                .be
                .read_partial_checked(file, id, offset, length, check, warnings);
        }
        let from_cache = || match self.cache.read_partial(tpe, id, offset, length) {
            Ok(Some(data)) => check(data).map(Some),
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        // Hits are read without the lock: publishing is an atomic replace.
        if let Ok(Some(result)) = from_cache() {
            return Ok(result);
        }
        // Under the lock, look again: another thread may have refilled it meanwhile.
        let guard = self.lock_pool.lock(*id);
        let cached_failure = match from_cache() {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => None,
            Err(err) => Some(err),
        };
        let (filled, first) = self
            .fill(tpe, id, offset, length, warnings)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        if let Some(file) = filled.file
            && let Err(err) = self.cache.commit(tpe, id, file)
        {
            report_cache_write_failure(warnings, tpe, id, &err);
        }
        let range = check_range(tpe, id, offset, length, filled.len)
            .and_then(|()| check(filled.range.into()))
            .map_err(|err| {
                let err = match &first {
                    Some(first) => with_first_failure(err, first),
                    None => err,
                };
                with_cached_failure(err, cached_failure.as_deref())
            })?;
        drop(guard);
        report_recovered_read(warnings, tpe, id, cached_failure.as_deref());
        report_reread(warnings, tpe, id, first.as_deref());
        Ok(range)
    }
}

/// A file read whole and checked against its id by a cache fill.
struct Filled {
    /// The complete cache file, unless writing it failed.
    file: Option<AtomicFile>,
    len: u64,
    /// The bytes of the requested range that lie within the file.
    range: Vec<u8>,
}

/// The sink of a cache fill: hashes the file, writes it to a temporary cache file and
/// keeps the bytes in `start..end`. A failing cache file is given up (and removed) without
/// failing the read; the hash and the range do not depend on it.
struct Fill<'a> {
    cache: &'a Cache,
    read_warnings: &'a ReadWarningSink,
    tpe: FileType,
    id: &'a Id,
    file: Option<AtomicFile>,
    hasher: Hasher,
    len: u64,
    start: u64,
    end: u64,
    range: Vec<u8>,
}

impl FileSink for Fill<'_> {
    fn restart(&mut self) -> RusticResult<()> {
        // a fresh temporary file: the old one, with whatever a broken attempt left in it,
        // is removed when dropped
        self.file = None;
        self.file = match self
            .cache
            .begin_write(self.tpe, self.id, self.read_warnings)
        {
            Ok(file) => Some(file),
            Err(err) => {
                report_cache_write_failure(self.read_warnings, self.tpe, self.id, &err);
                None
            }
        };
        self.hasher = Hasher::new();
        self.len = 0;
        self.range = Vec::new();
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> RusticResult<()> {
        self.hasher.update(data);
        let from = self.len;
        let to = from + data.len() as u64;
        // the overlap of this piece with the requested range, grown only as bytes arrive
        let (lo, hi) = (from.max(self.start), to.min(self.end));
        if lo < hi {
            #[allow(clippy::cast_possible_truncation)] // within data.len()
            self.range
                .extend_from_slice(&data[(lo - from) as usize..(hi - from) as usize]);
        }
        self.len = to;
        if let Some(file) = &mut self.file
            && let Err(err) = file.write(data)
        {
            report_cache_write_failure(self.read_warnings, self.tpe, self.id, &err);
            self.file = None;
        }
        Ok(())
    }
}

fn report_cache_write_failure(
    read_warnings: &ReadWarningSink,
    tpe: FileType,
    id: &Id,
    err: &RusticError,
) {
    read_warnings(RepositoryWarning::CacheWriteFailed {
        message: format!("cache: cannot write {tpe}:{id}: {}", err.display_log()),
    });
}

fn report_cache_removal_failure(
    read_warnings: &ReadWarningSink,
    tpe: FileType,
    id: &Id,
    err: &RusticError,
) {
    read_warnings(RepositoryWarning::CacheMaintenanceFailed {
        message: format!("cache: cannot remove {tpe}:{id}: {}", err.display_log()),
    });
}

/// Reports a temporary cache file that a drop could not remove.
fn report_leftover(warnings: &ReadWarningSink) -> crate::durable::CleanupReport {
    let warnings = Arc::clone(warnings);
    Box::new(move |message| {
        warnings(RepositoryWarning::CacheMaintenanceFailed {
            message: format!("cache: {message}"),
        });
    })
}

/// Adds the failure of the cached copy to the error of the store copy.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
fn with_cached_failure(err: Box<RusticError>, cached: Option<&RusticError>) -> Box<RusticError> {
    match cached {
        Some(cached) => err
            .append_guidance_line("The cached copy was unusable as well: {cached_failure}")
            .attach_context("cached_failure", cached.display_log()),
        None => err,
    }
}

impl WriteBackend for CachedBackend {
    /// Creates the backend.
    fn create(&self) -> RusticResult<()> {
        self.be.create()
    }

    /// Writes the given data to the given file.
    ///
    /// For content-addressed files, verifies the hash against `id` before writing to
    /// the store. Eligible files are cached only after the store write succeeds.
    ///
    /// # Arguments
    ///
    /// * `file` - The file being written.
    /// * `id` - The id of the file.
    /// * `content` - The data to write.
    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        let tpe = file.file_type();
        verify_file_id_list(tpe, id, &content)?;
        if !file.admits_cache() {
            return self.be.write_bytes(file, id, content);
        }
        self.be.write_bytes(file, id, content.clone())?;
        let _guard = self.lock_pool.lock(*id);
        if let Err(err) = self
            .cache
            .write_bytes(tpe, id, &content, &self.read_warnings)
        {
            report_cache_write_failure(&self.read_warnings, tpe, id, &err);
        }
        Ok(())
    }

    /// Publishes a new file in the store; nothing is cached.
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.be.write_new(tpe, id, content)
    }

    /// Removes the given file.
    ///
    /// Evicts any copy the cache could have admitted.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        if tpe.may_be_cached() {
            let _guard = self.lock_pool.lock(*id);
            if let Err(err) = self.cache.remove(tpe, id) {
                report_cache_removal_failure(&self.read_warnings, tpe, id, &err);
            }
        }
        self.be.remove(tpe, id)
    }
}

/// Backend that caches data in a directory.
#[derive(Clone, Debug)]
pub(crate) struct Cache {
    /// The path to the cache.
    path: PathBuf,
    /// The shard directories already created and checked. A cache write syncs none.
    prepared: PreparedDirs,
}

impl Cache {
    /// Creates a new [`Cache`] with the given id.
    ///
    /// # Arguments
    ///
    /// * `id` - The id of the cache.
    /// * `path` - The path to the cache.
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be prepared or is a link or repository root.
    pub(crate) fn new(
        id: RepositoryId,
        mut path: PathBuf,
        read_warnings: &ReadWarningSink,
    ) -> RusticResult<Self> {
        // Inherited directory ACLs are acceptable for the encrypted cache files.
        fs::create_dir_all(&path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create cache directory at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("id", id.to_string())
        })?;

        // Directories of other repository ids are never removed. One cache root can serve
        // several live repositories (configs may share a state directory), `hodd
        // snapshots` opens the cache without the run lock, and with no lease an age stamp
        // shows only when a directory was last used, not that nobody is using it now.
        // They grow per repository ever opened here, not per run.
        path.push(id.to_hex());

        let check_root = || {
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_dir() || is_link(&meta) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cache root must be a directory without a symlink or reparse point",
                ));
            }
            match fs::symlink_metadata(path.join(FileType::CONFIG_NAME)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cache root contains a local repository config",
                )),
            }
        };
        check_root().map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to prepare cache directory with id `{id}` at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("id", id.to_string())
        })?;

        if let Some(cache_base) = path.parent() {
            ensure_cachedir_tag(cache_base, read_warnings).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to ensure cache directory tag at `{path}`",
                    err,
                )
                .attach_context("path", cache_base.display().to_string())
                .attach_context("id", id.to_string())
            })?;
        }

        // Sweep the shared base and this repository only where traversal can be pinned.
        remove_stale_cache_temps(&path, STALE_TEMP_AGE, read_warnings.as_ref());

        Ok(Self {
            path,
            prepared: PreparedDirs::default(),
        })
    }

    /// Returns the path to the location of this [`Cache`].
    #[must_use]
    pub(crate) fn location(&self) -> &Path {
        &self.path
    }

    /// Returns the path to the directory of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the directory.
    /// * `id` - The id of the directory.
    #[must_use]
    fn dir(&self, tpe: FileType, id: &Id) -> PathBuf {
        RepoLayout::Cache.file_dir(&self.path, tpe, id)
    }

    /// Returns the path to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    #[must_use]
    pub(crate) fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
        RepoLayout::Cache.file_path(&self.path, tpe, id)
    }

    /// Lists all files with their size of the given type.
    ///
    /// Strict like the repository listing ([`RepoLayout::list`]): a cache folder that cannot be
    /// read, or a file whose size cannot be, is an error rather than a short list or a size
    /// of 0, so [`Cache::remove_not_in_list`] never removes a file on a failed observation.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be listed completely.
    pub(crate) fn list_with_size(&self, tpe: FileType) -> RusticResult<HashMap<Id, u32>> {
        Ok(RepoLayout::Cache
            .list(&self.path, tpe, true)?
            .into_iter()
            .collect())
    }

    /// Removes cached files absent from the given list or whose size differs.
    ///
    /// Removal failures go to the warning sink and all removals are attempted.
    /// The list reflects an earlier observation of the store. A concurrent fill
    /// can publish a good copy that this pass then evicts.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files.
    /// * `list` - The list of files.
    /// * `read_warnings` - Receives each failed removal.
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be read.
    fn remove_not_in_list(
        &self,
        tpe: FileType,
        list: &[(Id, u32)],
        read_warnings: &ReadWarningSink,
    ) -> RusticResult<()> {
        let mut list_cache = self.list_with_size(tpe)?;
        for (id, size) in list {
            if list_cache
                .remove(id)
                .is_some_and(|cached_size| cached_size != *size)
                && let Err(err) = self.remove(tpe, id)
            {
                report_cache_removal_failure(read_warnings, tpe, id, &err);
            }
        }
        for id in list_cache.keys() {
            if let Err(err) = self.remove(tpe, id) {
                report_cache_removal_failure(read_warnings, tpe, id, &err);
            }
        }
        Ok(())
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
    #[cfg(test)]
    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Option<Bytes>> {
        self.read_full_at_most(tpe, id, u32::MAX)
    }

    /// Reads a file of at most `limit` bytes: a longer cached file is
    /// refused before it is read (and reading stops one byte past `limit` should it grow).
    ///
    /// # Errors
    ///
    /// * If the file could not be read or is longer than `limit`.
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Option<Bytes>> {
        trace!("cache reading tpe: {tpe:?}, id: {}", id.short());

        let path = self.path(tpe, id);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(io_err("Failed to open the file `{path}`.", &path, err)
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string()));
            }
        };
        let data = read_file_at_most(file, &path, tpe, id, limit)?;
        trace!("cache hit!");
        Ok(Some(data))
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
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Option<Bytes>> {
        trace!(
            "cache reading tpe: {tpe:?}, id: {}, offset: {offset}",
            id.short()
        );

        let path = self.path(tpe, id);

        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(io_err("Failed to open the file `{path}`.", &path, err)
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                    .attach_context("offset", offset.to_string())
                    .attach_context("length", length.to_string()));
            }
        };
        read_file_range(file, &path, tpe, id, offset, length).map(Some)
    }

    /// Writes the given data to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `content` - The data to write.
    /// * `warnings` - Receives a temporary file that could not be removed.
    ///
    /// # Errors
    ///
    /// * If the file could not be written.
    pub(crate) fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        content: &BytesList,
        warnings: &ReadWarningSink,
    ) -> RusticResult<()> {
        trace!("cache writing tpe: {tpe:?}, id: {}", id.short());
        let dir = self.create_dir(tpe, id)?;
        let filename = self.path(tpe, id);
        write_atomically(
            &dir,
            &RepoLayout::Cache.filename(tpe, id),
            &filename,
            content.clone().reader(),
            None,
            true,
            Some(report_leftover(warnings)),
        )
        .map(|_| ())
    }

    /// Creates the directory of the given file if it does not exist, and returns it.
    fn create_dir(&self, tpe: FileType, id: &Id) -> RusticResult<PathBuf> {
        let dir = self.dir(tpe, id);
        self.prepared
            .ensure(&dir, false, || {
                ensure_type_dir(&RepoLayout::Cache.type_dir(&self.path, tpe))?;
                ensure_shard_dir(&dir)
            })
            .map_err(|err| {
                err.attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
            })?;
        Ok(dir)
    }

    /// Starts writing the given file as it arrives: the returned temporary file becomes
    /// the cached copy only through [`Cache::commit`], and is removed if dropped. If that
    /// fails, `warnings` is told.
    ///
    /// # Errors
    ///
    /// * If the temporary file could not be created.
    fn begin_write(
        &self,
        tpe: FileType,
        id: &Id,
        warnings: &ReadWarningSink,
    ) -> RusticResult<AtomicFile> {
        AtomicFile::new(
            &self.create_dir(tpe, id)?,
            &RepoLayout::Cache.filename(tpe, id),
            Some(report_leftover(warnings)),
        )
    }

    /// Publishes a file started with [`Cache::begin_write`], replacing any cached copy.
    ///
    /// # Errors
    ///
    /// * If the file could not be synced or renamed.
    fn commit(&self, tpe: FileType, id: &Id, file: AtomicFile) -> RusticResult<()> {
        file.commit(&self.path(tpe, id), true).map(|_| ())
    }

    /// Removes the given cache file. A missing file counts as already removed.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    pub(crate) fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        trace!("cache removing tpe: {tpe:?}, id: {}", id.short());
        let filename = self.path(tpe, id);
        match fs::remove_file(&filename) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to remove file at `{path}`",
                err,
            )
            .attach_context("path", filename.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::{
        backend::{
            FILE_ID_MISMATCH,
            scripted::{Call, Reply, ScriptedBackend},
        },
        crypto::hasher::hash,
    };

    const TREE_PACK: BackendFile = BackendFile::Pack(crate::BlobType::Tree);

    fn test_warning_sink() -> ReadWarningSink {
        Arc::new(crate::repository::log_read_warning)
    }

    #[test]
    fn a_torn_cachedir_tag_is_repaired_and_a_good_one_kept() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let tag = dir.path().join("CACHEDIR.TAG");
        fs::write(&tag, "Signature: 8a47")?;
        ensure_cachedir_tag(dir.path(), &test_warning_sink())?;
        assert_eq!(fs::read_to_string(&tag)?, CACHEDIR_TAG);
        let custom = "Signature: 8a477f597d28d172789f06886806bc55\n# mine\n";
        fs::write(&tag, custom)?;
        ensure_cachedir_tag(dir.path(), &test_warning_sink())?;
        assert_eq!(fs::read_to_string(&tag)?, custom);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_root_refuses_a_symlink_to_a_repository() -> anyhow::Result<()> {
        use std::{fs::FileTimes, os::unix::fs::symlink, time::SystemTime};

        let cache = hodd_test_fixture::TestDir::new()?;
        let repo = hodd_test_fixture::TestDir::new()?;
        let shard = RepoLayout::Local
            .type_dir(repo.path(), FileType::Pack)
            .join("aa");
        fs::create_dir_all(&shard)?;
        let temp = shard.join(format!("{}-tmp-live", "a".repeat(64)));
        File::create(&temp)?.set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        let id = RepositoryId::default();
        symlink(repo.path(), cache.path().join(id.to_hex()))?;

        assert!(Cache::new(id, cache.path().to_path_buf(), &test_warning_sink()).is_err());
        assert!(temp.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn cache_root_refuses_a_directory_junction() -> anyhow::Result<()> {
        use std::process::Command;

        let base = hodd_test_fixture::TestDir::new()?;
        let id = RepositoryId::default();
        let name = id.to_hex();
        let root = base.path().join(name.as_str());
        let target = base.path().join("target");
        fs::create_dir(&target)?;
        fs::write(target.join("marker"), b"untouched")?;
        let output = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/j", name.as_str(), "target"])
            .current_dir(base.path())
            .output()?;
        anyhow::ensure!(output.status.success(), "mklink /j failed: {output:?}");

        let metadata = fs::symlink_metadata(&root);
        let result = Cache::new(id, base.path().to_path_buf(), &test_warning_sink());
        fs::remove_dir(root)?;
        assert!(is_link(&metadata?));
        assert!(result.is_err());
        assert!(!base.path().join("CACHEDIR.TAG").exists());
        assert_eq!(fs::read(target.join("marker"))?, b"untouched");
        Ok(())
    }

    fn cache() -> anyhow::Result<(hodd_test_fixture::TestDir, Cache)> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let cache = Cache::new(
            RepositoryId::default(),
            dir.path().to_path_buf(),
            &test_warning_sink(),
        )?;
        Ok((dir, cache))
    }

    #[test]
    fn a_cache_write_does_not_recreate_a_missing_root() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        fs::remove_dir(cache.location())?;
        let id = Id::random()?;
        let content = Bytes::from_static(b"pack").into();
        assert!(
            cache
                .write_bytes(FileType::Pack, &id, &content, &test_warning_sink())
                .is_err()
        );
        assert!(!cache.location().exists());
        Ok(())
    }

    /// A cached backend whose store serves `stored` for every full read, `reads` times.
    fn cached(cache: &Cache, stored: Bytes, reads: usize) -> Arc<dyn WriteBackend> {
        let mock = ScriptedBackend::new(move |call| match *call {
            Call::Read(tpe, id, limit) => {
                crate::check_at_most(tpe, &id, stored.len() as u64, limit)?;
                Ok(Reply::Bytes(stored.clone()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(reads);
        CachedBackend::new_cache(
            Arc::new(mock),
            cache.clone(),
            Arc::new(crate::repository::log_read_warning),
        )
    }

    #[test]
    fn a_damaged_cached_file_is_read_from_the_store_and_replaced() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let good = Bytes::from_static(b"the stored snapshot file");
        let id = hash(&good);
        // same length, so the size comparison against the listing would not catch it
        let bad = vec![0_u8; good.len()];
        cache
            .write_bytes(FileType::Snapshot, &id, &bad.into(), &test_warning_sink())
            .unwrap();

        let be = cached(&cache, good.clone(), 1);
        assert_eq!(
            be.read_full_at_most(FileType::Snapshot, &id, u32::MAX)
                .unwrap(),
            good
        );
        assert_eq!(
            cache.read_full(FileType::Snapshot, &id).unwrap(),
            Some(good.clone())
        );
        // now served from the cache: the store expectation allows only one read
        assert_eq!(
            be.read_full_verified_at_most(FileType::Snapshot, &id, u32::MAX, &test_warning_sink())
                .unwrap(),
            good
        );
        Ok(())
    }

    #[test]
    fn a_damaged_store_file_is_refused_and_not_cached() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let id = hash(b"what the file should contain");
        let be = cached(&cache, Bytes::from_static(b"something else"), 2);

        let err = be
            .read_full_verified_at_most(FileType::Index, &id, u32::MAX, &test_warning_sink())
            .unwrap_err();
        assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
        let message = err.display_log();
        assert!(message.contains(id.to_hex().as_str()), "{message}");
        assert!(
            message.contains(hash(b"something else").to_hex().as_str()),
            "{message}"
        );
        assert_eq!(cache.read_full(FileType::Index, &id).unwrap(), None);
        Ok(())
    }

    #[test]
    fn full_pack_reads_use_an_existing_copy_without_filling_on_a_miss() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack = Bytes::from_static(b"a pack");
        let id = hash(&pack);
        let be = cached(&cache, pack.clone(), 1);

        assert_eq!(
            be.read_full_at_most(FileType::Pack, &id, u32::MAX).unwrap(),
            pack
        );
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), None);

        cache
            .write_bytes(
                FileType::Pack,
                &id,
                &pack.clone().into(),
                &test_warning_sink(),
            )
            .unwrap();
        assert_eq!(
            be.read_full_at_most(FileType::Pack, &id, u32::MAX).unwrap(),
            pack
        );
        Ok(())
    }

    #[test]
    fn pack_listing_evicts_a_cached_pack_missing_from_the_store() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack = Bytes::from_static(b"a pack");
        let id = hash(&pack);
        cache.write_bytes(FileType::Pack, &id, &pack.into(), &test_warning_sink())?;

        let mock = ScriptedBackend::new(|call| match call {
            Call::List(FileType::Pack) => Ok(Reply::List(Vec::new())),
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(1);
        let be = CachedBackend::new_cache(
            Arc::new(mock),
            cache.clone(),
            Arc::new(crate::repository::log_read_warning),
        );

        assert_eq!(be.list_with_size(FileType::Pack)?, Vec::new());
        assert_eq!(cache.read_full(FileType::Pack, &id)?, None);
        Ok(())
    }

    #[test]
    fn cache_listing_failure_reaches_the_sink_without_failing_the_store_listing()
    -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack_dir = RepoLayout::Cache.type_dir(cache.location(), FileType::Pack);
        fs::create_dir(&pack_dir)?;
        fs::write(pack_dir.join("aa"), b"not a shard directory")?;
        let mock = ScriptedBackend::new(|call| match call {
            Call::List(FileType::Pack) => Ok(Reply::List(Vec::new())),
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(1);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let warnings = warnings.clone();
            Arc::new(move |warning: RepositoryWarning| warnings.lock().unwrap().push(warning))
        };
        let be = CachedBackend::new_cache(Arc::new(mock), cache, sink);

        assert_eq!(be.list_with_size(FileType::Pack)?, []);
        assert!(matches!(
            warnings.lock().unwrap().as_slice(),
            [RepositoryWarning::CacheMaintenanceFailed { message }]
                if message.contains("cannot list cached")
        ));
        Ok(())
    }

    #[test]
    fn removing_a_cache_entry_twice_succeeds() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let data = Bytes::from_static(b"a pack");
        let id = hash(&data);
        cache.write_bytes(FileType::Pack, &id, &data.into(), &test_warning_sink())?;

        cache.remove(FileType::Pack, &id)?;
        cache.remove(FileType::Pack, &id)?;
        assert_eq!(cache.read_full(FileType::Pack, &id)?, None);
        Ok(())
    }

    #[test]
    fn a_mismatched_write_never_reaches_the_store() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let mock = ScriptedBackend::new(|call| panic!("unexpected backend call: {call:?}"))
            .with_call_count(0);
        let be = CachedBackend::new_cache(
            Arc::new(mock),
            cache.clone(),
            Arc::new(crate::repository::log_read_warning),
        );
        let id = hash(b"expected contents");
        let data = Bytes::from_static(b"different contents");

        for file in [
            BackendFile::Pack(crate::BlobType::Tree),
            BackendFile::Pack(crate::BlobType::Data),
        ] {
            let err = be.write_bytes(file, &id, data.clone().into()).unwrap_err();
            assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
            assert_eq!(cache.read_full(file.file_type(), &id)?, None);
        }
        Ok(())
    }

    #[test]
    fn a_damaged_cached_pack_range_is_read_from_the_store_and_replaced() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        cache
            .write_bytes(
                FileType::Pack,
                &id,
                &vec![0_u8; pack.len()].into(),
                &test_warning_sink(),
            )
            .unwrap();
        let wanted = pack.slice(10..20);
        let check = |data: Bytes| {
            if data == wanted {
                Ok(data)
            } else {
                Err(RusticError::new(ErrorKind::Verification, "wrong range"))
            }
        };

        let be = cached(&cache, pack.clone(), 1);
        let got = be
            .read_partial_checked(
                BackendFile::Pack(crate::BlobType::Tree),
                &id,
                10,
                10,
                &check,
                &test_warning_sink(),
            )
            .unwrap();
        assert_eq!(got, wanted);
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
        // served from the cache now
        let got = be
            .read_partial_checked(
                BackendFile::Pack(crate::BlobType::Tree),
                &id,
                10,
                10,
                &check,
                &test_warning_sink(),
            )
            .unwrap();
        assert_eq!(got, wanted);
        Ok(())
    }

    #[test]
    fn a_fill_keeps_only_the_range_of_its_last_attempt() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Vec<u8> = (0..100_u8).collect();
        let id = hash(&pack);
        let read_warnings: ReadWarningSink = Arc::new(crate::repository::log_read_warning);
        let mut fill = Fill {
            cache: &cache,
            read_warnings: &read_warnings,
            tpe: FileType::Pack,
            id: &id,
            file: None,
            hasher: Hasher::new(),
            len: 0,
            start: 25,
            end: 35,
            range: Vec::new(),
        };
        // a broken attempt that delivered more than the good one will
        fill.restart().unwrap();
        fill.write(&[7; 120]).unwrap();
        // the good attempt, in pieces straddling the range
        fill.restart().unwrap();
        for piece in [&pack[..20], &pack[20..30], &pack[30..31], &pack[31..]] {
            fill.write(piece).unwrap();
        }
        assert_eq!(fill.len, 100);
        assert_eq!(fill.range, &pack[25..35]);
        check_id(FileType::Pack, &id, fill.hasher.finalize()).unwrap();
        cache
            .commit(FileType::Pack, &id, fill.file.take().unwrap())
            .unwrap();
        assert_eq!(
            cache.read_full(FileType::Pack, &id).unwrap(),
            Some(Bytes::from(pack))
        );
        Ok(())
    }

    #[test]
    fn a_cached_range_past_the_end_of_the_cached_file_is_refused_before_reading()
    -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let id = Id::random()?;
        cache
            .write_bytes(
                FileType::Pack,
                &id,
                &vec![0_u8; 100].into(),
                &test_warning_sink(),
            )
            .unwrap();
        assert_eq!(
            cache.read_partial(FileType::Pack, &id, 90, 10).unwrap(),
            Some(Bytes::from(vec![0_u8; 10]))
        );
        // a damaged index length is refused, not allocated
        assert!(
            cache
                .read_partial(FileType::Pack, &id, 90, u32::MAX)
                .is_err()
        );
        assert!(cache.read_partial(FileType::Pack, &id, 90, 11).is_err());
        Ok(())
    }

    #[test]
    fn a_truncated_cached_pack_is_read_from_the_store_and_replaced() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        cache
            .write_bytes(
                FileType::Pack,
                &id,
                &pack.slice(..50).into(),
                &test_warning_sink(),
            )
            .unwrap();

        let be = cached(&cache, pack.clone(), 1);
        let got = be
            .read_partial_checked(TREE_PACK, &id, 60, 10, &Ok, &test_warning_sink())
            .unwrap();
        assert_eq!(got, pack.slice(60..70));
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
        Ok(())
    }

    #[test]
    fn a_store_pack_with_a_damaged_sibling_is_refused_and_not_cached() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        let mut damaged = pack.to_vec();
        damaged[50] ^= 1; // outside the requested range
        let be = cached(&cache, damaged.into(), 2);

        let err = be
            .read_partial_checked(TREE_PACK, &id, 10, 10, &Ok, &test_warning_sink())
            .unwrap_err();
        assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), None);
        Ok(())
    }

    /// Serves the packs in `replies` one per full read.
    fn cached_replies(cache: &Cache, replies: Vec<Bytes>) -> Arc<dyn WriteBackend> {
        let count = replies.len();
        let replies = Mutex::new(replies.into_iter());
        let mock = ScriptedBackend::new(move |call| match call {
            Call::Read(..) => Ok(Reply::Bytes(
                replies
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .next()
                    .expect("no further read"),
            )),
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(count);
        CachedBackend::new_cache(Arc::new(mock), cache.clone(), test_warning_sink())
    }

    #[test]
    fn a_pack_damaged_on_the_way_is_read_again_cached_and_reported() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        let be = cached_replies(&cache, vec![pack.slice(..50), pack.clone()]);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let sink: ReadWarningSink = {
            let warnings = Arc::clone(&warnings);
            Arc::new(move |warning| warnings.lock().unwrap().push(warning))
        };

        let got = be.read_partial_checked(TREE_PACK, &id, 60, 10, &Ok, &sink)?;
        assert_eq!(got, pack.slice(60..70));
        assert_eq!(cache.read_full(FileType::Pack, &id)?, Some(pack));
        assert!(matches!(
            warnings.lock().unwrap().as_slice(),
            [RepositoryWarning::RecoveredRead { message }] if message.contains("C004")
        ));
        Ok(())
    }

    /// The pack is intact, so the index entry is wrong and another read cannot help.
    #[test]
    fn a_failing_range_of_an_intact_pack_is_not_read_again() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack = Bytes::from_static(b"an intact pack");
        let id = hash(&pack);
        let be = cached(&cache, pack, 1);
        let refuse = |_| Err(RusticError::new(ErrorKind::RepositoryDamage, "wrong blob"));
        let read = be.read_partial_checked(TREE_PACK, &id, 0, 4, &refuse, &test_warning_sink());
        assert!(read.is_err());
        Ok(())
    }

    /// The first read of a damaged pack takes two downloads and each later one takes one,
    /// until the store serves the pack intact; then the allowance is restored.
    #[test]
    fn a_pack_that_stays_damaged_spends_its_second_read_once() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack = Bytes::from_static(b"a pack");
        let bad = Bytes::from_static(b"a tack");
        let id = hash(&pack);
        let replies = [&bad, &bad, &bad, &pack, &bad, &pack];
        let be = cached_replies(&cache, replies.into_iter().cloned().collect());
        let read = || be.read_partial_checked(TREE_PACK, &id, 0, 6, &Ok, &test_warning_sink());

        assert!(read().unwrap_err().is_code(FILE_ID_MISMATCH));
        assert!(read().unwrap_err().is_code(FILE_ID_MISMATCH));
        assert_eq!(read()?, pack);
        cache.remove(FileType::Pack, &id)?;
        assert_eq!(read()?, pack);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn written_files_get_the_mode_of_a_plain_file_creation() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache) = cache()?;
        let content = Bytes::from_static(b"content");
        let id = hash(&content);
        cache
            .write_bytes(FileType::Index, &id, &content.into(), &test_warning_sink())
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        let plain = dir.path().join("plain");
        _ = File::create(&plain).unwrap();
        assert_eq!(mode(&cache.path(FileType::Index, &id)), mode(&plain));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn written_cache_file_inherits_the_shard_acl() -> anyhow::Result<()> {
        use std::process::Command;

        let (_dir, cache) = cache()?;
        let content = Bytes::from_static(b"content");
        let id = hash(&content);
        let shard = cache.dir(FileType::Index, &id);
        let cached = cache.path(FileType::Index, &id);
        let plain = shard.join("plain");
        fs::create_dir_all(&shard)?;
        let powershell = |script: &str| -> anyhow::Result<()> {
            let output = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                // A PSModulePath inherited from PowerShell 7 breaks 5.1's module autoload.
                .env_remove("PSModulePath")
                .env("HODD_TEST_ACL_SHARD", &shard)
                .env("HODD_TEST_ACL_CACHED", &cached)
                .env("HODD_TEST_ACL_PLAIN", &plain)
                .output()?;
            anyhow::ensure!(output.status.success(), "ACL fixture failed: {output:?}");
            Ok(())
        };
        // Give the shard a known, inheritable rule even under a restricted profile.
        powershell(
            r#"
            $ErrorActionPreference = 'Stop'
            $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
            $acl = Get-Acl -LiteralPath $env:HODD_TEST_ACL_SHARD
            $acl.SetSecurityDescriptorSddlForm("D:P(A;OICI;FA;;;${sid})(A;OIIO;FR;;;WD)", 'Access')
            Set-Acl -LiteralPath $env:HODD_TEST_ACL_SHARD -AclObject $acl
            "#,
        )?;
        _ = File::create(&plain)?;
        cache.write_bytes(FileType::Index, &id, &content.into(), &test_warning_sink())?;
        powershell(
            r"
            $ErrorActionPreference = 'Stop'
            $actual = Get-Acl -LiteralPath $env:HODD_TEST_ACL_CACHED
            $plain = Get-Acl -LiteralPath $env:HODD_TEST_ACL_PLAIN
            if ($actual.GetSecurityDescriptorSddlForm('Access') -ne
                $plain.GetSecurityDescriptorSddlForm('Access')) {
                throw 'Cached file DACL differs from a plain sibling'
            }
            $inherited = $actual.GetAccessRules($false, $true, [Security.Principal.SecurityIdentifier])
            if ('S-1-1-0' -notin $inherited.IdentityReference.Value) {
                throw 'Cached file is missing the inherited Everyone rule'
            }
            ",
        )?;
        Ok(())
    }

    #[test]
    fn a_range_past_the_end_of_the_pack_is_an_error() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        let be = cached(&cache, pack.clone(), 1);

        let res = be.read_partial_checked(TREE_PACK, &id, 90, 20, &Ok, &test_warning_sink());
        assert!(res.unwrap_err().is_code(crate::RANGE_PAST_END));
        // the pack itself is good, so it is cached anyway
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
        Ok(())
    }

    #[test]
    fn repeated_writes_from_multiple_threads_leave_one_complete_cache_file() -> anyhow::Result<()> {
        let (_dir, cache) = cache()?;
        let content: Bytes = (0..crate::units::MIB_U32)
            .map(|i: u32| (i % 251) as u8)
            .collect::<Vec<_>>()
            .into();
        let id = hash(&content);

        thread::scope(|s| {
            for _ in 0..8 {
                _ = s.spawn(|| {
                    for _ in 0..10 {
                        cache
                            .write_bytes(
                                FileType::Pack,
                                &id,
                                &content.clone().into(),
                                &test_warning_sink(),
                            )
                            .unwrap();
                    }
                });
            }
        });

        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(content));
        let names: Vec<_> = fs::read_dir(cache.dir(FileType::Pack, &id))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(id.to_hex().as_str())]);
        Ok(())
    }
}
