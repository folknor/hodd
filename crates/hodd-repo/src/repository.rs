pub(crate) mod credentials;
pub(crate) mod lock;
pub(crate) mod status;

pub use status::*;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use log::debug;

use crate::{
    Id, ReadSource, RusticError,
    backend::{
        FileType, ReadBackend, WriteBackend,
        cache::{Cache, CachedBackend},
        decrypt::{
            DecryptBackend, DecryptReadBackend, DecryptWriteBackend, decode_decrypted_file,
            decrypt_file,
        },
        node::Node,
    },
    blob::tree::TreeId,
    commands::{self, backup::BackupOptions, config::ConfigOptions, key::KeyOptions},
    crypto::{aespoly1305::Key, hasher::hash},
    error::{ErrorCode, ErrorKind, RusticResult},
    index::{GlobalIndex, ReadGlobalIndex},
    repofile::{
        AbsentPath, ConfigFile, LockFile, LockId, RepoConfig, SnapshotFile, StoredTree,
        configfile::ConfigId,
        keyfile::{check_config_framing, find_key},
        snapshotfile::{SnapshotId, SnapshotListing},
    },
    repository::{
        credentials::Credentials,
        lock::{LockError, LockOwner, LockWaits, RepositoryLock},
    },
};

/// A repository event that can be reported without changing the operation's outcome.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RepositoryWarning {
    /// A read succeeded through another copy or on a second read of the same copy.
    RecoveredRead {
        /// Identifies the failed copy and the recovery.
        message: String,
    },
    /// A configured cache could not be initialized and the open proceeded without it.
    CacheInitFailed {
        /// Identifies the cache path and the cause.
        message: String,
    },
    /// A best-effort cache write failed.
    CacheWriteFailed {
        /// Identifies the file and the cause.
        message: String,
    },
    /// A best-effort cache listing or cleanup failed.
    CacheMaintenanceFailed {
        /// Identifies the operation and the cause.
        message: String,
    },
    /// A REST retry was scheduled.
    RestRetry {
        /// Identifies the cause and retry delay.
        message: String,
    },
}

/// Receives repository warnings, possibly concurrently on repository threads.
///
/// It must not use the repository it reports on: some warnings are sent while the cache
/// holds the lock of a file.
pub type ReadWarningSink = Arc<dyn Fn(RepositoryWarning) + Send + Sync>;

/// Logs repository warnings for callers without a status sink.
pub fn log_read_warning(warning: RepositoryWarning) {
    let message = match warning {
        RepositoryWarning::RecoveredRead { message }
        | RepositoryWarning::CacheInitFailed { message }
        | RepositoryWarning::CacheWriteFailed { message }
        | RepositoryWarning::CacheMaintenanceFailed { message }
        | RepositoryWarning::RestRetry { message } => message,
    };
    log::warn!("{message}");
}

#[derive(Clone, Debug, Default)]
enum CacheChoice {
    #[default]
    Off,
    At(PathBuf),
}

/// Options for using and opening a [`Repository`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RepositoryOptions {
    cache: CacheChoice,
}

impl RepositoryOptions {
    /// Enables the disk cache at the supplied directory. The default leaves it off.
    #[must_use]
    pub fn cache_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.cache = CacheChoice::At(path.into());
        self
    }
}

#[derive(Debug, Clone)]
/// A `Repository` allows all kind of actions to be performed.
///
/// # Type Parameters
///
/// * `S` - The type of the status
///
/// # Notes
///
/// A repository can be in different states and allows some actions only when in certain state(s).
pub struct Repository<S> {
    /// The name of the repository
    pub name: String,

    /// The backend for this repository
    pub(crate) be: Arc<dyn WriteBackend>,

    /// The options used for this repository
    opts: RepositoryOptions,

    /// The status
    status: S,
}

impl Repository<()> {
    /// Set up a repository handle with the given options and write backend.
    /// Nothing is read until [`Self::open`] or [`Self::init`].
    #[must_use]
    pub fn new(opts: &RepositoryOptions, be: Arc<dyn WriteBackend>) -> Self {
        Self {
            name: be.location(),
            be,
            opts: opts.clone(),
            status: (),
        }
    }
}

impl<S> Repository<S> {
    /// Returns the Id of the config file
    ///
    /// # Errors
    ///
    /// * If listing the repository config file failed
    /// * If there is more than one repository config file
    ///
    /// # Returns
    ///
    /// The id of the config file or `None` if no config file is found
    pub(crate) fn config_id(&self) -> RusticResult<Option<ConfigId>> {
        let config_ids = self.be.list(FileType::Config)?;
        match config_ids.len() {
            1 => Ok(Some(ConfigId::from(config_ids[0]))),
            0 => Ok(None),
            _ => Err(RusticError::new(
                ErrorKind::Configuration,
                "The backend for `{name}` listed more than one repository config file.",
            )
            .attach_context("name", self.name.clone())),
        }
    }

    /// Open the repository with a given credentials.
    ///
    /// This gets the decryption key and reads the config file
    ///
    /// Uses the logger for recovered-read warnings.
    ///
    /// # Errors
    ///
    /// * If no repository config file is found
    /// * If the password is incorrect
    /// * If no suitable key is found
    /// * If listing the repository config file failed
    /// * If there is more than one repository config file
    /// * If the config fails [`RepoConfig::parse`]: one stock restic refuses (version,
    ///   reducible chunker polynomial) or hodd cannot back up into
    pub fn open(self, credentials: &Credentials) -> RusticResult<Repository<OpenStatus>> {
        self.open_with_read_warnings(credentials, Arc::new(log_read_warning))
    }

    /// Opens the repository and sends recovered-read and cache-write warnings to the supplied sink.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::open`].
    ///
    /// The crypto layer receives ciphertext only. The repository open path owns the
    /// backend location and the stored config id for any file-specific diagnostic.
    pub fn open_with_read_warnings(
        self,
        credentials: &Credentials,
        read_warnings: ReadWarningSink,
    ) -> RusticResult<Repository<OpenStatus>> {
        let config_id = self.config_id()?.ok_or_else(|| {
            RusticError::new(
                ErrorKind::Configuration,
                "No repository config file found for `{name}`. Please check the repository.",
            )
            .attach_context("name", self.name.clone())
            .attach_error_code(ErrorCode::RepositoryConfigMissing)
        })?;
        // Read once: every key is tried against these same bytes. The password
        // search checks framing before it tries any key.
        let stored = self.be.read_full_at_most(
            FileType::Config,
            &config_id,
            FileType::Config.max_stored(),
        )?;
        let (key, passed_over, plain) = match credentials {
            Credentials::Password(password) => {
                let found = find_key(&self.be, password.as_ref(), &stored, &read_warnings)?;
                debug!("repository {}: password is correct.", self.name);
                // Key selection already authenticated the config: decode its plaintext.
                let plain = decode_decrypted_file(found.config);
                (found.key, found.passed_over, plain)
            }
            Credentials::Masterkey(key) => {
                check_config_framing(&stored)?;
                key.validate().map_err(|problem| {
                    RusticError::new(ErrorKind::Credentials, "The master key {problem}.")
                        .attach_context("problem", problem)
                })?;
                let plain = decrypt_file(key, &stored);
                (key.clone(), Vec::new(), plain)
            }
        };
        let config = plain
            .and_then(|plain| {
                serde_json::from_slice::<ConfigFile>(&plain).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Repository,
                        "The repository config is not valid JSON.",
                        err,
                    )
                })
            })
            .map_err(|err| {
                err.prepend_guidance_line(
                    "Reading repository config file `{id}` from backend `{backend}` failed.",
                )
                .attach_context("id", hash(&stored).to_hex().as_str().to_owned())
                .attach_context("backend", self.name.clone())
            })?;
        let config = RepoConfig::parse(&config)?;
        let mut open = self.open_raw(key, config, read_warnings);
        open.status.passed_over = passed_over;
        Ok(open)
    }

    /// Initialize a new repository with a password and options.
    ///
    /// The repository gets one key, for `password`: a repository stock restic can open
    /// needs one. Init publishes the key before the config. If init stops after publishing
    /// the key, retry with the same password to reuse that key. Run only one initializer
    /// at a time for a given backend.
    ///
    /// This returns an open repository which can be directly used.
    ///
    /// # Arguments
    ///
    /// * `password` - The password bytes for the repository's key, used as supplied
    /// * `key_opts` - The options for a newly created key
    /// * `config_opts` - The options to use for the config
    ///
    /// # Errors
    ///
    /// * If config or snapshot files exist, or an existing key cannot be resumed
    /// * If the config options are invalid
    /// * If writing fails, or another writer published a conflicting config or key
    pub fn init(
        self,
        password: impl AsRef<[u8]>,
        key_opts: &KeyOptions,
        config_opts: &ConfigOptions,
    ) -> RusticResult<Repository<OpenStatus>> {
        let (key, config) = commands::init::init(&self, password.as_ref(), key_opts, config_opts)?;
        Ok(self.open_raw(key, config, Arc::new(log_read_warning)))
    }

    /// Open the repository with given [`Key`] and parsed config.
    fn open_raw(
        mut self,
        key: Key,
        config: RepoConfig,
        read_warnings: ReadWarningSink,
    ) -> Repository<OpenStatus> {
        let cache = match &self.opts.cache {
            CacheChoice::Off => None,
            CacheChoice::At(path) => Cache::new(config.id, path.clone(), &read_warnings)
                .inspect_err(|err| {
                    read_warnings(RepositoryWarning::CacheInitFailed {
                        message: format!(
                            "Could not initialize repository cache at {}; using no cache. {}",
                            path.display(),
                            err.display_log()
                        ),
                    });
                })
                .ok(),
        };

        if let Some(cache) = &cache {
            self.be =
                CachedBackend::new_cache(self.be.clone(), cache.clone(), read_warnings.clone());
            debug!("using cache at {}", cache.location().display());
        } else {
            debug!("using no cache");
        }

        let dbe = DecryptBackend::new(self.be.clone(), key, &config, read_warnings);

        let open = OpenStatus {
            dbe,
            config,
            passed_over: Vec::new(),
            cache,
        };

        Repository {
            name: self.name,
            be: self.be,
            opts: self.opts,
            status: open,
        }
    }
}

impl<S: Open> Repository<S> {
    /// Get the repository configuration
    pub fn config(&self) -> &RepoConfig {
        &self.status.open_status().config
    }

    /// The backend that reads and decrypts files using the open repository's key.
    pub(crate) fn dbe(&self) -> &DecryptBackend<Key> {
        &self.status.open_status().dbe
    }

    /// Key files [`Repository::open`] passed over before the key that opened the
    /// repository, each with why it could not be used (full id, reason). The library does
    /// not log them; reporting is the caller's.
    ///
    /// These are observations of one successful password open, nothing more: files listed
    /// after the key that opened are never examined, and a repository opened by `init` or
    /// with a master key has none. An empty slice does not mean the key directory is clean.
    /// Stock restic stops at a key file it cannot read or parse, and at the first key the
    /// password opens, so a listed file may break an unhinted restic open.
    pub fn passed_over_keys(&self) -> &[(Id, String)] {
        &self.status.open_status().passed_over
    }

    /// Share the master key this repository is open with. It can reopen the
    /// repository without a key file or a KDF, and remains valid regardless of
    /// changes to the key files.
    #[must_use]
    pub fn master_key(&self) -> Key {
        self.dbe().key().clone()
    }

    /// Takes a shared restic lock, as a stock restic backup does. See [`RepositoryLock`].
    ///
    /// `be` must lead to this repository. The lock gets a backend of its own because it is
    /// refreshed and released when a deadline of the other work may have passed, and because
    /// the backend must send each upload once at most: it must not retry.
    ///
    /// # Errors
    ///
    /// * [`LockError::Exclusive`] if another process holds an exclusive lock, however old.
    /// * [`LockError::Failed`] if the lock could not be written and seen in the listing, or if
    ///   another lock could not be read. It may be an exclusive one.
    pub fn lock(
        &self,
        be: Arc<dyn WriteBackend>,
        owner: LockOwner,
        waits: LockWaits,
    ) -> Result<(RepositoryLock, Vec<(LockId, LockFile)>), LockError> {
        let status = self.status.open_status();
        let be = DecryptBackend::new(
            be,
            status.dbe.key().clone(),
            &status.config,
            status.dbe.read_warnings().clone(),
        );
        RepositoryLock::take(be, owner, waits)
    }

    /// Reads the snapshot with exactly this id.
    ///
    /// It is bounded by the same stored-size ceiling ([`FileType::max_stored`]) as the
    /// listing and the write, so a snapshot [`Self::get_all_snapshots`] returns is one
    /// this reads.
    ///
    /// # Errors
    ///
    /// * If the snapshot cannot be read or decoded, or exceeds the ceiling.
    pub fn get_snapshot(&self, id: &SnapshotId) -> RusticResult<SnapshotFile> {
        SnapshotFile::from_backend(self.dbe(), id)
    }

    /// Reads every snapshot file in the repository.
    ///
    /// A snapshot file whose bytes are bad is reported in the listing's `unreadable`
    /// rather than failing the whole listing; see [`SnapshotListing`].
    ///
    /// # Errors
    ///
    /// * If the snapshot files could not be listed, or one could not be read at all.
    pub fn get_all_snapshots(&self) -> RusticResult<SnapshotListing> {
        SnapshotFile::list_all(self.dbe())
    }

    /// Turn the repository into the [`IndexedIdsStatus`] state by reading and storing a size-optimized index
    ///
    /// # Errors
    ///
    /// Returns an error if the index files cannot be listed, or one cannot be read.
    ///
    /// # Returns
    ///
    /// The repository in the [`IndexedIdsStatus`] state
    ///
    /// # Note
    ///
    /// This saves only the `Id`s for data blobs. Therefore, not all operations are possible on the repository.
    /// However, operations which add data are fully functional.
    ///
    /// With a disk cache, a successful load also evicts cached packs that no loaded
    /// index names, as restic does after loading its index. This can reclaim packs
    /// deleted by a prune without waiting for a store pack listing. Candidates are
    /// limited to IDs observed in the cache before the load. Eviction is best effort
    /// and can cost a cache hit if another process refills a candidate before removal.
    pub fn to_indexed_ids(self) -> RusticResult<Repository<IndexedIdsStatus>> {
        let cache = self.status.open_status().cache.clone();
        let read_warnings = self.dbe().read_warnings();
        let mut unreferenced: HashSet<Id> = cache
            .as_ref()
            .and_then(|cache| {
                cache
                    .list_with_size(FileType::Pack)
                    .inspect_err(|err| {
                        read_warnings(RepositoryWarning::CacheMaintenanceFailed {
                            message: format!(
                                "cache: cannot list cached packs, none evicted: {}",
                                err.display_log()
                            ),
                        });
                    })
                    .ok()
            })
            .map_or_else(HashSet::new, |list| list.into_keys().collect());
        let index = GlobalIndex::load(self.dbe(), &mut unreferenced)?;
        if let Some(cache) = &cache {
            for id in &unreferenced {
                if let Err(err) = cache.remove(FileType::Pack, id) {
                    read_warnings(RepositoryWarning::CacheMaintenanceFailed {
                        message: format!(
                            "cache: cannot evict unindexed pack {id}: {}",
                            err.display_log()
                        ),
                    });
                }
            }
            if !unreferenced.is_empty() {
                debug!(
                    "cache: attempted to evict {} unindexed packs",
                    unreferenced.len()
                );
            }
        }
        Ok(self.into_indexed_ids_with_index(index))
    }

    // helper function to deduplicate code
    fn into_indexed_ids_with_index(self, index: GlobalIndex) -> Repository<IndexedIdsStatus> {
        let status = IndexedIdsStatus {
            open: self.status.into_open_status(),
            index,
        };
        Repository {
            name: self.name,
            be: self.be,
            opts: self.opts,
            status,
        }
    }
}

impl Repository<IndexedIdsStatus> {
    /// Get a [`StoredTree`] by its id from the repository.
    ///
    /// The backup path does not need it; it is kept on purpose as the one-tree
    /// read that tests and a future restore or browse start from, and it costs
    /// nothing beyond `StoredTree::from_backend`.
    ///
    /// # Errors
    ///
    /// * If the tree ID is not found in the backend.
    /// * If deserialization fails.
    pub fn get_tree(&self, id: &TreeId) -> RusticResult<StoredTree> {
        StoredTree::from_backend(self.dbe(), self.index(), *id)
    }

    pub(crate) fn index(&self) -> &impl ReadGlobalIndex {
        &self.status.index
    }

    /// Get a [`Node`] from a [`SnapshotFile`] and a `path`
    ///
    /// This traverses cached or stored trees starting from the supplied snapshot.
    /// It checks no file data and gives no proof that the store can still serve
    /// the snapshot, its index or the whole path.
    ///
    /// # Arguments
    ///
    /// * `snap` - The snapshot to use
    /// * `path` - The path to the node
    ///
    /// # Errors
    ///
    /// The inner error means that the trees were read and nothing is stored at the path. The
    /// outer one leaves that open: a tree could not be read or decoded, or the path meets an
    /// entry that cannot be used.
    pub fn node_from_snapshot_and_path(
        &self,
        snap: &SnapshotFile,
        path: &str,
    ) -> RusticResult<Result<Node, AbsentPath>> {
        StoredTree::node_from_path(self.dbe(), self.index(), snap.tree, Path::new(path))
    }
}

impl Repository<IndexedIdsStatus> {
    /// Run a backup of `src` into `snap` (prefilled, modified and saved) with the parent
    /// the caller chose. There is no parent selection here: the caller picks the parent.
    ///
    /// `parent` is trusted as a snapshot of this repository, already read (for example
    /// with [`Repository::get_snapshot`]); `None` archives without a parent. The saved
    /// snapshot's `parent` and `parents` name `parent` if its root tree could be read,
    /// and are empty otherwise: then nothing was compared against it, every file was
    /// read, and a caller that passed a parent sees it missing from the result.
    ///
    /// # Errors
    ///
    /// * An invalid-input error if `src` declares no roots ([`ReadSource::roots`]).
    /// * The first fatal error of the backup, or [`ErrorKind::Stopped`] on cancellation.
    ///
    /// Skipped entries and changed file lengths go to `diagnostics`. Check the returned
    /// summary for the source error count and unrepaired trees.
    pub fn archive<R>(
        &self,
        opts: &BackupOptions,
        parent: Option<&SnapshotFile>,
        src: &R,
        snap: SnapshotFile,
        diagnostics: &dyn crate::BackupDiagnostics,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        self.prepare_archive(opts, parent)?
            .run(src, snap, diagnostics)
            .0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Id,
        backends::LocalBackend,
        crypto::{CryptoKey, hasher::hash},
        repofile::configfile::RepositoryId,
    };

    /// An irreducible polynomial of degree 53, as init draws.
    const POLY: u64 = 0x003D_A335_8B4D_C173;

    /// The error `open` gives for a repository holding only `config`.
    fn open_error(config: &ConfigFile) -> anyhow::Result<String> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(dir.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let repo = Repository::new(&RepositoryOptions::default(), backend);
        let key = Key::new()?;
        let credentials = Credentials::Masterkey(key.clone());
        repo.be.create()?;
        let plain = serde_json::to_vec(config).unwrap();
        let stored = key.encrypt_data(&plain)?;
        repo.be
            .write_new(FileType::Config, &hash(&stored), stored.into())?;
        Ok(repo.open(&credentials).unwrap_err().display_log())
    }

    #[test]
    fn index_load_evicts_cached_packs_no_index_names() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let cache_root = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(dir.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let opts = RepositoryOptions::default().cache_dir(cache_root.path());
        let repo = Repository::new(&opts, backend);
        let key = Key::new()?;
        let credentials = Credentials::Masterkey(key.clone());
        repo.be.create()?;
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()?), POLY);
        let stored = key.encrypt_data(&serde_json::to_vec(&config).unwrap())?;
        repo.be
            .write_new(FileType::Config, &hash(&stored), stored.into())?;
        let repo = repo.open(&credentials)?;
        let cache = repo.status.open_status().cache.clone().unwrap();
        let stale = Id::random()?;
        cache.write_bytes(
            FileType::Pack,
            &stale,
            &bytes::Bytes::from_static(b"pack").into(),
            repo.dbe().read_warnings(),
        )?;
        assert!(cache.path(FileType::Pack, &stale).exists());
        let _indexed = repo.to_indexed_ids()?;
        assert!(!cache.path(FileType::Pack, &stale).exists());
        Ok(())
    }

    struct OneDir([PathBuf; 1]);

    impl ReadSource for OneDir {
        type Open = std::io::Cursor<&'static [u8]>;
        type Iter =
            std::vec::IntoIter<Result<crate::ReadSourceEntry<Self::Open>, crate::ReadSourceError>>;

        fn roots(&self) -> &[PathBuf] {
            &self.0
        }

        fn entries(&self) -> Self::Iter {
            let path = self.0[0].clone();
            let name = path.file_name().unwrap().to_owned();
            let node = Node::new_node(
                &name,
                crate::backend::node::NodeType::Dir,
                crate::backend::node::Metadata::default(),
            );
            let open = None;
            vec![Ok(crate::ReadSourceEntry { path, node, open })].into_iter()
        }
    }

    /// Through the whole read stack of an open repository, a sound cached file serves the read
    /// even if the store's copy is damaged, and a damaged one is replaced from the store. Only
    /// if both are damaged does the read fail.
    #[test]
    fn a_damaged_cached_file_is_replaced_from_the_store() -> anyhow::Result<()> {
        use crate::backend::layout::RepoLayout;
        use std::sync::{Mutex, PoisonError};

        let dir = hodd_test_fixture::TestDir::new()?;
        let cache_root = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let repo = Repository::new(&RepositoryOptions::default(), backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let snapshot = repo.archive(
            &BackupOptions::default(),
            None,
            &OneDir([PathBuf::from("/src")]),
            crate::SnapshotOptions::default().to_snapshot()?,
            &crate::diagnostics::Recorded::default(),
        )?;

        // Opens the repository afresh and reads one file of each cached type.
        let read = || -> (RusticResult<()>, Vec<String>) {
            let recovered = Arc::new(Mutex::new(Vec::new()));
            let sink = recovered.clone();
            let warnings: ReadWarningSink = Arc::new(move |warning| {
                let RepositoryWarning::RecoveredRead { message } = warning else {
                    panic!("unexpected warning: {warning:?}");
                };
                sink.lock().unwrap().push(message);
            });
            let options = RepositoryOptions::default().cache_dir(cache_root.path());
            let result = (|| {
                let repo = Repository::new(&options, backend.clone())
                    .open_with_read_warnings(&Credentials::password("test"), warnings)?;
                assert_eq!(repo.get_snapshot(&snapshot.id)?.tree, snapshot.tree);
                let tree = repo.to_indexed_ids()?.get_tree(&snapshot.tree)?;
                assert_eq!(tree.nodes().len(), 1);
                assert_eq!(tree.nodes()[0].name, "src");
                Ok(())
            })();
            let recovered =
                std::mem::take(&mut *recovered.lock().unwrap_or_else(PoisonError::into_inner));
            (result, recovered)
        };
        let (result, recovered) = read();
        result?;
        assert!(recovered.is_empty(), "{recovered:?}");

        let cache = cache_root.path().join(repo.config().id.to_hex().as_str());
        for tpe in [FileType::Snapshot, FileType::Index, FileType::Pack] {
            let ids: Vec<Id> = backend.list(tpe)?;
            assert_eq!(ids.len(), 1, "{tpe}");
            let id = ids[0];
            let stored = RepoLayout::Local.file_path(dir.path(), tpe, &id);
            let cached = RepoLayout::Cache.file_path(&cache, tpe, &id);
            let good = std::fs::read(&stored)?;
            assert_eq!(std::fs::read(&cached)?, good, "{tpe}");
            let inverted: Vec<u8> = good.iter().map(|byte| !byte).collect();

            // A listing drops a cached file of another size without reading it, and only the
            // index is listed here.
            for (bad, reported) in [(&inverted[..], true), (&good[..10], tpe != FileType::Index)] {
                std::fs::write(&cached, bad)?;
                let (result, recovered) = read();
                result?;
                assert_eq!(recovered.len(), usize::from(reported), "{recovered:?}");
                if reported {
                    assert!(
                        recovered[0].contains(&format!("{tpe}:{id}")),
                        "{recovered:?}"
                    );
                }
                assert_eq!(std::fs::read(&cached)?, good, "{tpe}");
            }

            std::fs::write(&stored, &inverted)?;
            let (result, recovered) = read();
            result?;
            assert!(recovered.is_empty(), "{recovered:?}");
            std::fs::write(&cached, &inverted)?;
            let err = read().0.unwrap_err().display_log();
            assert!(err.contains(id.to_hex().as_str()), "{err}");

            std::fs::write(&stored, &good)?;
            read().0?;
        }
        Ok(())
    }

    #[test]
    fn open_rejects_hot_only_repository() -> anyhow::Result<()> {
        let mut config = ConfigFile::new(2, RepositoryId::from(Id::random()?), POLY);
        config.is_hot = Some(true);
        assert!(open_error(&config)?.contains("hot part of a split repository"));
        Ok(())
    }

    #[test]
    fn open_rejects_a_polynomial_restic_rejects() -> anyhow::Result<()> {
        // even, so divisible by x
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()?), POLY ^ 1);
        assert!(open_error(&config)?.contains("is reducible"));
        Ok(())
    }

    #[test]
    fn open_rejects_a_polynomial_rabin_cannot_use() -> anyhow::Result<()> {
        // restic's predicate passes 0, but the Rabin chunker cannot divide by it
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()?), 0);
        assert!(open_error(&config)?.contains("needs 8 to 56"));
        Ok(())
    }

    #[test]
    fn open_rejects_a_compression_level_zstd_refuses() -> anyhow::Result<()> {
        let mut config = ConfigFile::new(2, RepositoryId::from(Id::random()?), POLY);
        config.compression = Some(99);
        assert!(open_error(&config)?.contains("compression level `99`"));
        Ok(())
    }

    #[test]
    fn open_wrong_master_key_identifies_config_and_backend() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(dir.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let repo = Repository::new(&RepositoryOptions::default(), backend);
        let location = repo.name.clone();
        let repository_key = Key::new()?;
        let wrong_key = Key::new()?;
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()?), POLY);
        let stored = repository_key.encrypt_data(&serde_json::to_vec(&config).unwrap())?;
        let id = hash(&stored);
        let id_hex = id.to_hex().as_str().to_owned();

        repo.be.create()?;
        repo.be.write_new(FileType::Config, &id, stored.into())?;

        let err = repo.open(&Credentials::Masterkey(wrong_key)).unwrap_err();
        assert!(err.is_code(ErrorCode::AuthenticationFailed), "{err}");
        let rendered = err.display_log();
        assert!(rendered.contains(&id_hex), "{rendered}");
        assert!(rendered.contains(&location), "{rendered}");
        Ok(())
    }
}
