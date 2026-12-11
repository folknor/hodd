use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
};

use bytes::Bytes;
use dirs::cache_dir;
use lockable::LockPool;
use log::{trace, warn};

use crate::{
    backend::{
        BytesList, FileType, ReadBackend, WriteBackend,
        layout::{STALE_TEMP_AGE, list_files, remove_stale_cache_temps},
        slice_range, verify_file_id, verify_file_id_list, write_atomically,
    },
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::configfile::RepositoryId,
};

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

        if tpe.is_cacheable()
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
        if tpe.is_cacheable() {
            // Never serve or cache unverified data under a content id.
            self.read_full_verified(tpe, id)
        } else {
            self.be.read_full(tpe, id)
        }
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
    fn read_full_verified(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        if !tpe.is_cacheable() {
            return self.be.read_full_verified(tpe, id);
        }
        let from_cache = || match self.cache.read_full(tpe, id) {
            Ok(Some(data)) => verify_file_id(tpe, id, &data).map(|()| Some(data)),
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        // Hits are read without the lock: publishing is an atomic replace.
        if let Ok(Some(data)) = from_cache() {
            return Ok(data);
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
            .read_full(tpe, id)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        verify_file_id(tpe, id, &data)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        self.publish(tpe, id, &data);
        Ok(data)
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
        if !(cacheable || tpe.is_cacheable()) {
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
        let data = self
            .be
            .read_full(tpe, id)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        // A store copy that fails its id is refused as a whole, even if the requested
        // range would pass `check`: the caller's check is not required to prove anything.
        verify_file_id(tpe, id, &data)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))?;
        self.publish(tpe, id, &data);
        slice_range(&data, offset, length)
            .map_err(|err| {
                err.attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                    .prepend_guidance_line(format!("Reading {tpe}:{id} failed."))
            })
            .and_then(check)
            .map_err(|err| with_cached_failure(err, cached_failure.as_deref()))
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
        if !(cacheable || tpe.is_cacheable()) {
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
    /// If the file is cacheable, it will also be removed from the cache.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        if cacheable || tpe.is_cacheable() {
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
    /// If no path is given, the cache will be created in the default cache directory.
    ///
    /// # Arguments
    ///
    /// * `id` - The id of the cache.
    /// * `path` - The path to the cache.
    ///
    /// # Errors
    ///
    /// * If no path is given and the default cache directory could not be determined.
    /// * If the cache directory could not be created.
    pub fn new(id: RepositoryId, path: Option<PathBuf>) -> RusticResult<Self> {
        let mut path = if let Some(p) = path {
            p
        } else {
            let mut dir = cache_dir().ok_or_else(||
                RusticError::new(
                    ErrorKind::Backend,
                    "Cache directory could not be determined, please set the environment variable XDG_CACHE_HOME or HOME!" 
                )
            )?;
            dir.push("rustic");
            dir
        };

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
        // removes them, and the per-type purge does not cover cached packs.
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
        let hex_id = id.to_hex();
        self.path.join(tpe.dirname()).join(&hex_id[0..2])
    }

    /// Returns the path to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    #[must_use]
    pub fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
        let hex_id = id.to_hex();
        self.path
            .join(tpe.dirname())
            .join(&hex_id[0..2])
            .join(hex_id)
    }

    /// Lists all files with their size of the given type.
    ///
    /// Strict like the repository listing ([`list_files`]): a cache folder that cannot be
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
        Ok(list_files(&self.path.join(tpe.dirname()), tpe, true, true)?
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
    pub fn remove_not_in_list(&self, tpe: FileType, list: &Vec<(Id, u32)>) -> RusticResult<()> {
        let mut list_cache = self.list_with_size(tpe)?;
        // remove present files from the cache list
        for (id, size) in list {
            if let Some(cached_size) = list_cache.remove(id)
                && &cached_size != size
            {
                // remove cache files with non-matching size
                self.remove(tpe, id)?;
            }
        }
        // remove all remaining (i.e. not present in repo) cache files
        for id in list_cache.keys() {
            self.remove(tpe, id)?;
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
    pub fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Option<Bytes>> {
        trace!("cache reading tpe: {tpe:?}, id: {id}");

        let path = self.path(tpe, id);

        match fs::read(&path) {
            Ok(data) => {
                trace!("cache hit!");
                Ok(Some(data.into()))
            }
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

        let dir = self.dir(tpe, id);

        // create parent directory if it does not exist
        fs::create_dir_all(&dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create directories at `{path}`",
                err,
            )
            .attach_context("path", dir.display().to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;

        let filename = self.path(tpe, id);
        write_atomically(
            &dir,
            id.to_hex().as_str(),
            &filename,
            content.clone().reader(),
            None,
            true,
        )
        .map(|_| ())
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
        let cache = Cache::new(
            RepositoryId::from(Id::random()),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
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
        let content: Bytes = (0..1 << 20)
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
