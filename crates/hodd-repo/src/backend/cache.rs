use std::{
    collections::HashMap,
    fmt::{self, Display},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
};

use bytes::Bytes;
use lockable::LockPool;
use log::{trace, warn};

use crate::{
    backend::{
        AtomicFile, BytesList, FileSink, FileType, ReadBackend, WriteBackend, check_at_most,
        check_id,
        layout::{RepoLayout, STALE_TEMP_AGE, ensure_shard_dir, remove_stale_cache_temps},
        verify_file_id, verify_file_id_list, write_atomically,
    },
    crypto::hasher::Hasher,
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::configfile::RepositoryId,
};

#[derive(Debug)]
struct CacheRemovalErrors(Vec<RusticError>);

impl Display for CacheRemovalErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} cache file(s) could not be removed", self.0.len())?;
        for (index, error) in self.0.iter().enumerate() {
            write!(f, "\n{}: {error}", index + 1)?;
        }
        Ok(())
    }
}

impl std::error::Error for CacheRemovalErrors {}

/// Backend that caches data.
///
/// This backend caches data in a directory.
/// It can be used to cache data from a remote backend.
///
/// # Type Parameters
///
/// * `BE` - The backend to cache.
#[derive(Clone, derive_more::Debug)]
pub struct CachedBackend {
    /// The backend to cache.
    be: Arc<dyn WriteBackend>,
    /// The cache.
    cache: Cache,
    /// we need some locking to prevent parallel write access on cache files
    #[debug(skip)]
    lock_pool: Arc<LockPool<Id>>,
}

impl CachedBackend {
    /// Create a new [`CachedBackend`] from a given backend.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend to cache.
    pub fn new_cache(be: Arc<dyn WriteBackend>, cache: Cache) -> Arc<dyn WriteBackend> {
        let lock_pool = Arc::new(LockPool::new());
        Arc::new(Self {
            be,
            cache,
            lock_pool,
        })
    }

    fn read_full_cached(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
        verify_store: bool,
    ) -> RusticResult<Bytes> {
        let from_store = || {
            if verify_store {
                self.be.read_full_verified_at_most(tpe, id, limit)
            } else {
                self.be.read_full_at_most(tpe, id, limit)
            }
        };
        if !tpe.admits_cache(true) {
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
            result if !tpe.admits_cache(false) => {
                let cached_failure = result.err();
                if let Some(err) = &cached_failure {
                    warn!(
                        "cached {tpe:?},{id} is unusable, reading it from the repository: {}",
                        err.display_log()
                    );
                }
                return from_store()
                    .map_err(|err| with_cached_failure(err, cached_failure.as_deref()));
            }
            _ => {}
        }
        // Under the lock, look again: another thread may have refilled it meanwhile.
        let _guard = self.lock_pool.blocking_lock(*id);
        let cached_failure = match from_cache() {
            Ok(Some(data)) => return Ok(data),
            Ok(None) => None,
            Err(err) => Some(err),
        };
        if let Some(err) = &cached_failure {
            warn!(
                "cached {tpe:?},{id} is unusable, reading it from the repository: {}",
                err.display_log()
            );
        }
        let data = self
            .be
            .read_full_at_most(tpe, id, limit)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        verify_file_id(tpe, id, &data)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        self.publish(tpe, id, &data);
        Ok(data)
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

        if tpe.admits_cache(true)
            && let Err(err) = self.cache.remove_not_in_list(tpe, &list)
        {
            warn!(
                "Error in cache backend removing files {tpe:?}: {}",
                err.display_log()
            );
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
    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.read_full_at_most(tpe, id, u32::MAX)
    }

    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.read_full_cached(tpe, id, limit, false)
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
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.be.read_partial(tpe, id, cacheable, offset, length)
    }

    /// Reads and verifies the given file, from the cache if the cached copy verifies.
    ///
    /// A cached copy that fails the check (or cannot be read) is not removed: the file is
    /// read from the store, and only if that copy verifies does it replace the cached one.
    /// Nothing is deleted, so concurrent readers, in this or another process, can never
    /// remove a good copy another reader just published.
    ///
    /// A cached copy longer than `limit` is unusable like a damaged one.
    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
    ) -> RusticResult<Bytes> {
        self.read_full_cached(tpe, id, limit, true)
    }

    /// Reads a range through `check`, from the cache if the cached range passes it.
    ///
    /// On a miss, or if the cached range fails `check`, the whole file is read from the
    /// store. If it does not hash to its id it is refused (and not cached). Otherwise it
    /// replaces the cached copy whether or not the requested range then passes `check` (a
    /// damaged index entry does not make a good pack bad).
    fn read_partial_checked(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
    ) -> RusticResult<Bytes> {
        if !tpe.admits_cache(cacheable) {
            return self
                .be
                .read_partial_checked(tpe, id, cacheable, offset, length, check);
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
        let _guard = self.lock_pool.blocking_lock(*id);
        let cached_failure = match from_cache() {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => None,
            Err(err) => Some(err),
        };
        if let Some(err) = &cached_failure {
            warn!(
                "cached range of {tpe:?},{id} is unusable, reading it from the repository: {}",
                err.display_log()
            );
        }
        // The whole file streams through a hasher into a temporary cache file, keeping only
        // the requested range in memory.
        let mut fill = Fill {
            cache: &self.cache,
            tpe,
            id,
            file: None,
            hasher: Hasher::new(),
            len: 0,
            start: u64::from(offset),
            end: u64::from(offset) + u64::from(length),
            range: Vec::new(),
        };
        self.be
            .read_full_into(tpe, id, &mut fill)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        // A store copy that fails its id is refused as a whole, even if the requested
        // range would pass `check`: the caller's check is not required to prove anything.
        // The temporary file is dropped, and so removed, unpublished.
        check_id(tpe, id, fill.hasher.finalize())
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        if let Some(file) = fill.file.take()
            && let Err(err) = self.cache.commit(tpe, id, file)
        {
            warn!(
                "Error in cache backend writing {tpe:?},{id}: {}",
                err.display_log()
            );
        }
        if fill.end > fill.len {
            let err = RusticError::new(
                ErrorKind::Backend,
                "Range {offset}+{length} is outside of the file of length {file_length}.",
            )
            .attach_context("offset", offset.to_string())
            .attach_context("length", length.to_string())
            .attach_context("file_length", fill.len.to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
            .prepend_guidance_line(format!("Reading {tpe}:{id} failed."));
            return Err(with_cached_failure(err, cached_failure.as_deref()));
        }
        check(fill.range.into()).map_err(|err| with_cached_failure(err, cached_failure.as_deref()))
    }
}

/// The sink of a cache fill: hashes the file, writes it to a temporary cache file and
/// keeps the bytes in `start..end`. A failing cache file is given up (and removed) without
/// failing the read; the hash and the range do not depend on it.
struct Fill<'a> {
    cache: &'a Cache,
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
        self.file = match self.cache.begin_write(self.tpe, self.id) {
            Ok(file) => Some(file),
            Err(err) => {
                warn!(
                    "Error in cache backend writing {:?},{}: {}",
                    self.tpe,
                    self.id,
                    err.display_log()
                );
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
            warn!(
                "Error in cache backend writing {:?},{}: {}",
                self.tpe,
                self.id,
                err.display_log()
            );
            self.file = None;
        }
        Ok(())
    }
}

impl CachedBackend {
    /// Writes verified data to the cache; failures only warn, the data is still returned.
    fn publish(&self, tpe: FileType, id: &Id, data: &Bytes) {
        if let Err(err) = self.cache.write_bytes(tpe, id, &data.clone().into()) {
            warn!(
                "Error in cache backend writing {tpe:?},{id}: {}",
                err.display_log()
            );
        }
    }
}

/// Adds the failure of the cached copy to the error of the store copy.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
fn with_cached_failure(err: Box<RusticError>, cached: Option<&RusticError>) -> Box<RusticError> {
    match cached {
        Some(cached) => err.append_guidance_line(format!(
            "The cached copy was unusable as well: {}",
            cached.display_log()
        )),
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
    /// If the file is cacheable, it will also be written to the cache, after the store
    /// write succeeded (so a failed write leaves no cache-only file) and only if the
    /// content hashes to `id`.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    /// * `buf` - The data to write.
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        if !tpe.admits_cache(cacheable) {
            return self.be.write_bytes(tpe, id, cacheable, content);
        }
        self.be.write_bytes(tpe, id, cacheable, content.clone())?;
        if let Err(err) = verify_file_id_list(tpe, id, &content) {
            warn!("not caching {tpe:?},{id}: {}", err.display_log());
            return Ok(());
        }
        let _guard = self.lock_pool.blocking_lock(*id);
        if let Err(err) = self.cache.write_bytes(tpe, id, &content) {
            warn!(
                "Error in cache backend writing {tpe:?},{id}: {}",
                err.display_log()
            );
        }
        Ok(())
    }

    /// Publishes a new file in the store; nothing is cached.
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.be.write_new(tpe, id, content)
    }

    /// Removes the given file.
    ///
    /// Evicts any copy the cache could have admitted, regardless of this call's hint.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        if tpe.admits_cache(true) {
            let _guard = self.lock_pool.blocking_lock(*id);
            if let Err(err) = self.cache.remove(tpe, id) {
                warn!(
                    "Error in cache backend removing {tpe:?},{id}: {}",
                    err.display_log()
                );
            }
        }
        self.be.remove(tpe, id, cacheable)
    }
}

/// Backend that caches data in a directory.
#[derive(Clone, Debug)]
pub struct Cache {
    /// The path to the cache.
    path: PathBuf,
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
    /// * If the cache directory could not be created.
    pub fn new(id: RepositoryId, mut path: PathBuf) -> RusticResult<Self> {
        fs::create_dir_all(&path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create cache directory at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("id", id.to_string())
        })?;

        cachedir::ensure_tag(&path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to ensure cache directory tag at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("id", id.to_string())
        })?;

        path.push(id.to_hex());

        fs::create_dir_all(&path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create cache directory with id `{id}` at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("id", id.to_string())
        })?;

        // Best-effort eviction of temporary files of killed writers: nothing else ever
        // removes them.
        remove_stale_cache_temps(&path, STALE_TEMP_AGE);

        Ok(Self { path })
    }

    /// Returns the path to the location of this [`Cache`].
    ///
    /// # Panics
    ///
    /// * Panics if the path is not valid unicode.
    // TODO: Does this need to panic? Result?
    #[must_use]
    pub fn location(&self) -> &str {
        self.path.to_str().unwrap()
    }

    /// Returns the path to the directory of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the directory.
    /// * `id` - The id of the directory.
    #[must_use]
    pub fn dir(&self, tpe: FileType, id: &Id) -> PathBuf {
        RepoLayout::Cache.file_dir(&self.path, tpe, id)
    }

    /// Returns the path to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    #[must_use]
    pub fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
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
    pub fn list_with_size(&self, tpe: FileType) -> RusticResult<HashMap<Id, u32>> {
        Ok(RepoLayout::Cache
            .list(&self.path, tpe, true)?
            .into_iter()
            .collect())
    }

    /// Removes all files from the cache that are not in the given list.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files.
    /// * `list` - The list of files.
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be read.
    /// * If one or more cache files could not be removed (all removals are attempted).
    pub fn remove_not_in_list(&self, tpe: FileType, list: &Vec<(Id, u32)>) -> RusticResult<()> {
        let mut list_cache = self.list_with_size(tpe)?;
        let mut errors = Vec::new();
        // remove present files from the cache list
        for (id, size) in list {
            if let Some(cached_size) = list_cache.remove(id)
                && &cached_size != size
            {
                // remove cache files with non-matching size
                if let Err(err) = self.remove(tpe, id) {
                    errors.push(*err);
                }
            }
        }
        // remove all remaining (i.e. not present in repo) cache files
        for id in list_cache.keys() {
            if let Err(err) = self.remove(tpe, id) {
                errors.push(*err);
            }
        }
        if !errors.is_empty() {
            return Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to remove some files from the cache.",
                CacheRemovalErrors(errors),
            ));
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
    pub fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Option<Bytes>> {
        self.read_full_at_most(tpe, id, u32::MAX)
    }

    /// [`Cache::read_full`] of a file of at most `limit` bytes: a longer cached file is
    /// refused before it is read (and reading stops one byte past `limit` should it grow).
    ///
    /// # Errors
    ///
    /// * If the file could not be read or is longer than `limit`.
    pub fn read_full_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
    ) -> RusticResult<Option<Bytes>> {
        trace!("cache reading tpe: {tpe:?}, id: {id}");

        let path = self.path(tpe, id);
        let read = || -> io::Result<Result<Vec<u8>, u64>> {
            let file = File::open(&path)?;
            let len = file.metadata()?.len();
            if len > u64::from(limit) {
                return Ok(Err(len));
            }
            #[allow(clippy::cast_possible_truncation)] // at most u32::MAX
            let mut data = Vec::with_capacity(len as usize);
            _ = file.take(u64::from(limit) + 1).read_to_end(&mut data)?;
            if data.len() as u64 > u64::from(limit) {
                return Ok(Err(data.len() as u64));
            }
            Ok(Ok(data))
        };

        match read() {
            Ok(Ok(data)) => {
                trace!("cache hit!");
                Ok(Some(data.into()))
            }
            Ok(Err(len)) => check_at_most(tpe, id, len, limit).map(|()| None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read full data of file at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())),
        }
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
    pub fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Option<Bytes>> {
        trace!("cache reading tpe: {tpe:?}, id: {id}, offset: {offset}");

        let path = self.path(tpe, id);

        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to open file at `{path}`",
                    err,
                )
                .attach_context("path", path.display().to_string())
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string()));
            }
        };

        _ = file
            .seek(SeekFrom::Start(u64::from(offset)))
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to seek to `{offset}` in file `{path}`",
                    err,
                )
                .attach_context("path", path.display().to_string())
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_context("offset", offset.to_string())
            })?;

        // `length` comes from the index and may be damaged: refuse a range the file
        // cannot hold before allocating for it.
        let file_len = file.metadata().map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to get the metadata of file `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;
        if u64::from(offset) + u64::from(length) > file_len.len() {
            return Err(RusticError::new(
                ErrorKind::InputOutput,
                "Range `{offset}`+`{length}` is past the end of file `{path}` ({file_len} bytes)",
            )
            .attach_context("path", path.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
            .attach_context("offset", offset.to_string())
            .attach_context("length", length.to_string())
            .attach_context("file_len", file_len.len().to_string()));
        }

        let mut vec = vec![0; length as usize];

        file.read_exact(&mut vec).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read at offset `{offset}` from file at `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
            .attach_context("offset", offset.to_string())
            .attach_context("length", length.to_string())
        })?;

        trace!("cache hit!");

        Ok(Some(vec.into()))
    }

    /// Writes the given data to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `buf` - The data to write.
    ///
    /// # Errors
    ///
    /// * If the file could not be written.
    pub fn write_bytes(&self, tpe: FileType, id: &Id, content: &BytesList) -> RusticResult<()> {
        trace!("cache writing tpe: {tpe:?}, id: {id}");
        let dir = self.create_dir(tpe, id)?;
        let filename = self.path(tpe, id);
        write_atomically(
            &dir,
            &RepoLayout::Cache.filename(tpe, id),
            &filename,
            content.clone().reader(),
            None,
            true,
        )
        .map(|_| ())
    }

    /// Creates the directory of the given file if it does not exist, and returns it.
    fn create_dir(&self, tpe: FileType, id: &Id) -> RusticResult<PathBuf> {
        let dir = self.dir(tpe, id);
        let type_dir = RepoLayout::Cache.type_dir(&self.path, tpe);
        fs::create_dir_all(&type_dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create directories at `{path}`",
                err,
            )
            .attach_context("path", type_dir.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;
        ensure_shard_dir(&dir).map_err(|err| {
            err.attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
        })?;
        Ok(dir)
    }

    /// Starts writing the given file as it arrives: the returned temporary file becomes
    /// the cached copy only through [`Cache::commit`], and is removed if dropped.
    ///
    /// # Errors
    ///
    /// * If the temporary file could not be created.
    fn begin_write(&self, tpe: FileType, id: &Id) -> RusticResult<AtomicFile> {
        AtomicFile::new(
            &self.create_dir(tpe, id)?,
            &RepoLayout::Cache.filename(tpe, id),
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

    /// Removes the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    pub fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        trace!("cache writing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        fs::remove_file(&filename).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to remove file at `{path}`",
                err,
            )
            .attach_context("path", filename.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::{
        backend::{FILE_ID_MISMATCH, MockBackend},
        crypto::hasher::hash,
    };

    fn cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(RepositoryId::from(Id::random()), dir.path().to_path_buf()).unwrap();
        (dir, cache)
    }

    /// A cached backend whose store serves `stored` for every full read, `reads` times.
    fn cached(cache: &Cache, stored: Bytes, reads: usize) -> Arc<dyn WriteBackend> {
        let mut mock = MockBackend::new();
        _ = mock
            .expect_read_full()
            .times(reads)
            .returning(move |_, _| Ok(stored.clone()));
        CachedBackend::new_cache(Arc::new(mock), cache.clone())
    }

    #[test]
    fn a_damaged_cached_file_is_read_from_the_store_and_replaced() {
        let (_dir, cache) = cache();
        let good = Bytes::from_static(b"the stored snapshot file");
        let id = hash(&good);
        // same length, so the size comparison against the listing would not catch it
        let bad = vec![0_u8; good.len()];
        cache
            .write_bytes(FileType::Snapshot, &id, &bad.into())
            .unwrap();

        let be = cached(&cache, good.clone(), 1);
        assert_eq!(be.read_full(FileType::Snapshot, &id).unwrap(), good);
        assert_eq!(
            cache.read_full(FileType::Snapshot, &id).unwrap(),
            Some(good.clone())
        );
        // now served from the cache: the store expectation allows only one read
        assert_eq!(
            be.read_full_verified(FileType::Snapshot, &id).unwrap(),
            good
        );
    }

    #[test]
    fn a_damaged_store_file_is_refused_and_not_cached() {
        let (_dir, cache) = cache();
        let id = hash(b"what the file should contain");
        let be = cached(&cache, Bytes::from_static(b"something else"), 1);

        let err = be.read_full_verified(FileType::Index, &id).unwrap_err();
        assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
        assert_eq!(cache.read_full(FileType::Index, &id).unwrap(), None);
    }

    #[test]
    fn full_pack_reads_use_an_existing_copy_without_filling_on_a_miss() {
        let (_dir, cache) = cache();
        let pack = Bytes::from_static(b"a pack");
        let id = hash(&pack);
        let be = cached(&cache, pack.clone(), 1);

        assert_eq!(be.read_full(FileType::Pack, &id).unwrap(), pack);
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), None);

        cache
            .write_bytes(FileType::Pack, &id, &pack.clone().into())
            .unwrap();
        assert_eq!(be.read_full(FileType::Pack, &id).unwrap(), pack);
    }

    #[test]
    fn pack_listing_evicts_a_cached_pack_missing_from_the_store() {
        let (_dir, cache) = cache();
        let pack = Bytes::from_static(b"a pack");
        let id = hash(&pack);
        cache
            .write_bytes(FileType::Pack, &id, &pack.into())
            .unwrap();

        let mut mock = MockBackend::new();
        _ = mock
            .expect_list_with_size()
            .withf(|tpe| *tpe == FileType::Pack)
            .once()
            .returning(|_| Ok(Vec::new()));
        let be = CachedBackend::new_cache(Arc::new(mock), cache.clone());

        assert_eq!(be.list_with_size(FileType::Pack).unwrap(), Vec::new());
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), None);
    }

    #[test]
    fn a_damaged_cached_pack_range_is_read_from_the_store_and_replaced() {
        let (_dir, cache) = cache();
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        cache
            .write_bytes(FileType::Pack, &id, &vec![0_u8; pack.len()].into())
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
            .read_partial_checked(FileType::Pack, &id, true, 10, 10, &check)
            .unwrap();
        assert_eq!(got, wanted);
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
        // served from the cache now
        let got = be
            .read_partial_checked(FileType::Pack, &id, true, 10, 10, &check)
            .unwrap();
        assert_eq!(got, wanted);
    }

    #[test]
    fn a_fill_keeps_only_the_range_of_its_last_attempt() {
        let (_dir, cache) = cache();
        let pack: Vec<u8> = (0..100_u8).collect();
        let id = hash(&pack);
        let mut fill = Fill {
            cache: &cache,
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
    }

    #[test]
    fn a_cached_range_past_the_end_of_the_cached_file_is_refused_before_reading() {
        let (_dir, cache) = cache();
        let id = Id::random();
        cache
            .write_bytes(FileType::Pack, &id, &vec![0_u8; 100].into())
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
    }

    #[test]
    fn a_truncated_cached_pack_is_read_from_the_store_and_replaced() {
        let (_dir, cache) = cache();
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        cache
            .write_bytes(FileType::Pack, &id, &pack.slice(..50).into())
            .unwrap();

        let be = cached(&cache, pack.clone(), 1);
        let got = be
            .read_partial_checked(FileType::Pack, &id, true, 60, 10, &Ok)
            .unwrap();
        assert_eq!(got, pack.slice(60..70));
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
    }

    #[test]
    fn a_store_pack_with_a_damaged_sibling_is_refused_and_not_cached() {
        let (_dir, cache) = cache();
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        let mut damaged = pack.to_vec();
        damaged[50] ^= 1; // outside the requested range
        let be = cached(&cache, damaged.into(), 1);

        let err = be
            .read_partial_checked(FileType::Pack, &id, true, 10, 10, &Ok)
            .unwrap_err();
        assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn written_files_get_the_mode_of_a_plain_file_creation() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache) = cache();
        let content = Bytes::from_static(b"content");
        let id = hash(&content);
        cache
            .write_bytes(FileType::Index, &id, &content.into())
            .unwrap();
        let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode();
        let plain = dir.path().join("plain");
        _ = File::create(&plain).unwrap();
        assert_eq!(mode(&cache.path(FileType::Index, &id)), mode(&plain));
    }

    #[test]
    fn a_range_past_the_end_of_the_pack_is_an_error() {
        let (_dir, cache) = cache();
        let pack: Bytes = (0..100_u8).collect::<Vec<_>>().into();
        let id = hash(&pack);
        let be = cached(&cache, pack.clone(), 1);

        let res = be.read_partial_checked(FileType::Pack, &id, true, 90, 20, &Ok);
        assert!(res.is_err());
        // the pack itself is good, so it is cached anyway
        assert_eq!(cache.read_full(FileType::Pack, &id).unwrap(), Some(pack));
    }

    #[test]
    fn concurrent_writes_of_one_file_all_succeed_and_leave_the_content() {
        let (_dir, cache) = cache();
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
                            .write_bytes(FileType::Pack, &id, &content.clone().into())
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
    }
}
