pub(crate) mod command_input;
pub(crate) mod credentials;
pub(crate) mod status;

pub use status::*;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use log::{info, warn};

use crate::{
    Id, ReadSource, RepositoryBackends, RusticError,
    backend::{
        FileType, MAX_STORED_CONFIG, ReadBackend, WriteBackend,
        cache::{Cache, CachedBackend},
        decrypt::{DecryptBackend, DecryptWriteBackend, decrypt_file},
        node::Node,
    },
    blob::tree::TreeId,
    commands::{self, backup::BackupOptions, config::ConfigOptions, key::KeyOptions},
    crypto::aespoly1305::Key,
    error::{ErrorKind, RusticResult},
    index::{GlobalIndex, ReadGlobalIndex},
    progress::{NoProgressBars, Progress, ProgressBars, ProgressType},
    repofile::{
        ConfigFile, SnapshotFile, Tree,
        configfile::ConfigId,
        keyfile::{check_config_framing, find_key},
        snapshotfile::{SnapshotId, SnapshotListing},
    },
    repository::credentials::Credentials,
};

/// A repository event that can be reported without changing the operation's outcome.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RepositoryWarning {
    /// A read succeeded through another copy.
    RecoveredRead {
        /// Identifies the failed copy and the recovery.
        message: String,
    },
    /// A configured cache could not be initialized and the open proceeded without it.
    CacheInitFailed {
        /// Identifies the cache path and the cause.
        message: String,
    },
    /// A best-effort cache write failed. Details are already in the log.
    CacheWriteFailed,
    /// A REST retry was scheduled. Details are already in the log.
    RestRetry,
}

/// Receives repository warnings, possibly concurrently on repository threads.
pub type ReadWarningSink = Arc<dyn Fn(RepositoryWarning) + Send + Sync>;

/// Logs warnings with details. Producers log the details of countable events directly.
#[allow(clippy::needless_pass_by_value)] // must match `ReadWarningSink`'s callback
pub fn log_read_warning(warning: RepositoryWarning) {
    if let RepositoryWarning::RecoveredRead { message }
    | RepositoryWarning::CacheInitFailed { message } = warning
    {
        log::warn!("{message}");
    }
}

#[derive(Clone, Debug, Default)]
enum CacheChoice {
    #[default]
    Off,
    At(PathBuf),
}

/// Options for using and opening a [`Repository`].
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(from = "RepositoryOptionsSerde", into = "RepositoryOptionsSerde")]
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

// Preserve the serialized options accepted before the cache became a single choice.
#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct RepositoryOptionsSerde {
    no_cache: bool,
    cache_dir: Option<PathBuf>,
}

impl From<RepositoryOptionsSerde> for RepositoryOptions {
    fn from(options: RepositoryOptionsSerde) -> Self {
        match (options.no_cache, options.cache_dir) {
            (false, Some(path)) => Self::default().cache_dir(path),
            _ => Self::default(),
        }
    }
}

impl From<RepositoryOptions> for RepositoryOptionsSerde {
    fn from(options: RepositoryOptions) -> Self {
        match options.cache {
            CacheChoice::Off => Self::default(),
            CacheChoice::At(path) => Self {
                no_cache: false,
                cache_dir: Some(path),
            },
        }
    }
}

#[derive(Debug, Clone)]
/// A `Repository` allows all kind of actions to be performed.
///
/// # Type Parameters
///
/// * `P` - The type of the progress bar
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

    /// The progress bar to use
    pb: Arc<dyn ProgressBars>,

    /// The status
    status: S,
}

impl Repository<()> {
    /// Create a new repository from the given [`RepositoryOptions`] (without progress bars)
    ///
    /// # Arguments
    ///
    /// * `opts` - The options to use for the repository
    /// * `backends` - The backends to create/access a repository on
    ///
    /// # Errors
    ///
    /// * If no repository is given
    /// * If the specified backend cannot be loaded, e.g. is not supported
    pub fn new(opts: &RepositoryOptions, backends: &RepositoryBackends) -> RusticResult<Self> {
        Self::new_with_progress(opts, backends, NoProgressBars {})
    }

    /// Create a new repository from the given [`RepositoryOptions`] with given progress bars
    ///
    /// # Type Parameters
    ///
    /// * `P` - The type of the progress bar
    ///
    /// # Arguments
    ///
    /// * `opts` - The options to use for the repository
    /// * `backends` - The backends to create/access a repository on
    /// * `pb` - The progress bars to use
    ///
    /// # Errors
    ///
    /// * If no repository is given
    /// * If the specified backend cannot be loaded, e.g. is not supported
    pub fn new_with_progress<P: ProgressBars>(
        opts: &RepositoryOptions,
        backends: &RepositoryBackends,
        pb: P,
    ) -> RusticResult<Self> {
        let be = backends.repository();
        Ok(Self {
            name: be.location(),
            be,
            opts: opts.clone(),
            pb: Arc::new(pb),
            status: (),
        })
    }
}

impl<S> Repository<S> {
    /// Start a new progress which counts something
    ///
    /// # Arguments
    ///
    /// * `prefix` - The prefix of the progress
    pub fn progress_counter(&self, prefix: &str) -> Progress {
        self.pb.progress(ProgressType::Counter, prefix)
    }

    // Backup requests byte progress from the caller-supplied progress provider.
    /// Start a new progress which counts bytes
    ///
    /// # Arguments
    ///
    /// * `prefix` - The prefix of the progress
    pub(crate) fn progress_bytes(&self, prefix: &str) -> Progress {
        self.pb.progress(ProgressType::Bytes, prefix)
    }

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
    pub fn config_id(&self) -> RusticResult<Option<ConfigId>> {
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
    /// * If the config fails [`ConfigFile::validate`]: one stock restic refuses (version,
    ///   reducible chunker polynomial) or hodd cannot back up into
    pub fn open(self, credentials: &Credentials) -> RusticResult<Repository<OpenStatus>> {
        self.open_with_read_warnings(credentials, Arc::new(log_read_warning))
    }

    /// Opens the repository and sends recovered-read and cache-write warnings to the supplied sink.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::open`].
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
        })?;
        // Read once: every key is tried against these same bytes.
        let stored = self
            .be
            .read_full_at_most(FileType::Config, &config_id, MAX_STORED_CONFIG)?;
        check_config_framing(&stored)?;
        let (key, passed_over) = match credentials {
            Credentials::Password(password) => {
                let found = find_key(&self.be, password, &stored)?;
                info!("repository {}: password is correct.", self.name);
                (found.key, found.passed_over)
            }
            Credentials::Masterkey(key) => (
                Key::from_bytes_checked(&key.0).map_err(|problem| {
                    RusticError::new(ErrorKind::Credentials, "The master key {problem}.")
                        .attach_context("problem", problem)
                })?,
                Vec::new(),
            ),
        };
        let config = decrypt_file(&key, &stored)
            .and_then(|plain| {
                serde_json::from_slice(&plain).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Repository,
                        "The repository config is not valid JSON.",
                        err,
                    )
                })
            })
            .map_err(|err| err.prepend_guidance_line("Reading the repository config failed."))?;
        let mut open = self.open_raw(key, config, read_warnings)?;
        open.status.passed_over = passed_over;
        Ok(open)
    }

    /// Initialize a new repository with a password and options.
    ///
    /// The repository gets one key, for `password`: a repository stock restic can open
    /// needs one, so there is no master-key-only init. See `commands::init::init` for the
    /// write order and what an interrupted or concurrent init leaves behind.
    ///
    /// This returns an open repository which can be directly used.
    ///
    /// # Arguments
    ///
    /// * `password` - The password bytes for the repository's key, used as supplied
    /// * `key_opts` - The options to use for the key
    /// * `config_opts` - The options to use for the config
    ///
    /// # Errors
    ///
    /// * If the repository already holds config, key or snapshot files
    /// * If the config options are invalid
    /// * If writing fails, or another writer published a config or key first
    pub fn init(
        self,
        password: impl AsRef<[u8]>,
        key_opts: &KeyOptions,
        config_opts: &ConfigOptions,
    ) -> RusticResult<Repository<OpenStatus>> {
        let (key, config) = commands::init::init(&self, password.as_ref(), key_opts, config_opts)?;
        self.open_raw(key, config, Arc::new(log_read_warning))
    }

    /// Open the repository with given [`Key`] and [`ConfigFile`].
    ///
    /// # Type Parameters
    ///
    /// * `P` - The type of the progress bar
    ///
    /// # Arguments
    ///
    /// * `key` - The key to use
    /// * `config` - The config file to use
    ///
    /// # Errors
    ///
    /// * If the config fails [`ConfigFile::validate`]
    fn open_raw(
        mut self,
        key: Key,
        config: ConfigFile,
        read_warnings: ReadWarningSink,
    ) -> RusticResult<Repository<OpenStatus>> {
        config.validate()?;

        let cache = match &self.opts.cache {
            CacheChoice::Off => None,
            CacheChoice::At(path) => Cache::new(config.id, path.clone())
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
            info!("using cache at {}", cache.location().display());
        } else {
            info!("using no cache");
        }

        let dbe = DecryptBackend::new(self.be.clone(), key, &config, read_warnings)?;

        let open = OpenStatus {
            dbe,
            config,
            passed_over: Vec::new(),
            cache,
        };

        Ok(Repository {
            name: self.name,
            be: self.be,
            opts: self.opts,
            pb: self.pb,
            status: open,
        })
    }
}

impl<S: Open> Repository<S> {
    /// Get the repository configuration
    pub fn config(&self) -> &ConfigFile {
        &self.status.open_status().config
    }

    // TODO: add documentation!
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

    /// The master key this repository is open with, in a buffer wiped on drop, for
    /// [`Credentials::master_key`]: another process can open the repository with it
    /// without a key file or a KDF. It is the repository's whole secret; a leaked copy
    /// stays valid whatever is done to the key files.
    #[must_use]
    pub fn master_key(&self) -> zeroize::Zeroizing<[u8; 64]> {
        self.dbe().key().bytes()
    }

    /// Reads the snapshot with exactly this id and a ceiling on its stored size.
    ///
    /// # Errors
    ///
    /// * If the snapshot cannot be read or decoded, or exceeds `limit`.
    pub fn get_snapshot(&self, id: &SnapshotId, limit: u32) -> RusticResult<SnapshotFile> {
        SnapshotFile::from_backend(self.dbe(), id, limit)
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
        let p = self.progress_counter("getting snapshots...");
        let result = SnapshotFile::list_all(self.dbe(), &p);
        p.finish();
        result
    }

    /// Turn the repository into the `IndexedIds` state by reading and storing a size-optimized index
    ///
    /// # Errors
    ///
    // TODO: Document errors
    ///
    /// # Returns
    ///
    /// The repository in the `IndexedIds` state
    ///
    /// # Note
    ///
    /// This saves only the `Id`s for data blobs. Therefore, not all operations are possible on the repository.
    /// However, operations which add data are fully functional.
    ///
    /// With a disk cache, a successful load also evicts cached packs that no index file
    /// names, as restic does after loading its index: the cache admits tree packs and
    /// nothing else ever removes them, so packs a prune deleted would stay forever.
    /// Candidates are the packs cached before the load, so a pack another process fills
    /// meanwhile is not a candidate. Eviction is best effort and only costs cache hits;
    /// a copy another process refills between the load and the removal can still go.
    pub fn to_indexed_ids(self) -> RusticResult<Repository<IndexedIdsStatus>> {
        let cache = self.status.open_status().cache.clone();
        let mut unreferenced: HashSet<Id> = cache
            .as_ref()
            .and_then(|cache| {
                cache
                    .list_with_size(FileType::Pack)
                    .inspect_err(|err| {
                        warn!(
                            "cache: cannot list cached packs, none evicted: {}",
                            err.display_log()
                        );
                    })
                    .ok()
            })
            .map_or_else(HashSet::new, |list| list.into_keys().collect());
        let index = GlobalIndex::only_full_trees_with_unreferenced(
            self.dbe(),
            &self.progress_counter(""),
            &mut unreferenced,
        )?;
        if let Some(cache) = &cache {
            for id in &unreferenced {
                if let Err(err) = cache.remove(FileType::Pack, id) {
                    warn!(
                        "cache: cannot evict unindexed pack {id}: {}",
                        err.display_log()
                    );
                }
            }
            if !unreferenced.is_empty() {
                info!("cache: evicted {} packs no index names", unreferenced.len());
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
            pb: self.pb,
            status,
        }
    }
}

impl<S: IndexedTree> Repository<S> {
    /// Get a [`Tree`] by its id from the repository.
    ///
    /// The backup path does not need it; it is kept on purpose as the one-tree
    /// read that tests and a future restore or browse start from, and it costs
    /// nothing beyond `Tree::from_backend`.
    ///
    /// # Errors
    ///
    /// * If the tree ID is not found in the backend.
    /// * If deserialization fails.
    pub fn get_tree(&self, id: &TreeId) -> RusticResult<Tree> {
        Tree::from_backend(self.dbe(), self.index(), *id)
    }

    pub(crate) fn index(&self) -> &impl ReadGlobalIndex {
        self.status.index()
    }

    /// Get a [`Node`] from a [`SnapshotFile`] and a `path`
    ///
    /// This traverses into the path to get the node.
    ///
    /// # Arguments
    ///
    /// * `snap` - The snapshot to use
    /// * `path` - The path to the node
    ///
    /// # Errors
    ///
    // TODO: Document errors
    pub fn node_from_snapshot_and_path(
        &self,
        snap: &SnapshotFile,
        path: &str,
    ) -> RusticResult<Node> {
        Tree::node_from_path(self.dbe(), self.index(), snap.tree, Path::new(path))
    }
}

impl<S: IndexedIds> Repository<S> {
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
    /// * An invalid-input error if `backup_paths` is empty.
    /// * The first fatal error of the backup.
    ///
    /// Check the returned summary for source errors and unrepaired trees.
    pub fn archive<R>(
        &self,
        opts: &BackupOptions,
        parent: Option<&SnapshotFile>,
        src: &R,
        snap: SnapshotFile,
        backup_paths: &[PathBuf],
    ) -> RusticResult<SnapshotFile>
    where
        S: IndexedIds,
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        commands::backup::archive(self, opts, parent, src, snap, backup_paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Id,
        backends::{LocalBackend, LocalHooks},
        crypto::{CryptoKey, hasher::hash},
        repofile::configfile::RepositoryId,
    };

    /// An irreducible polynomial of degree 53, as init draws.
    const POLY: u64 = 0x003D_A335_8B4D_C173;

    /// The error `open` gives for a repository holding only `config`.
    fn open_error(config: &ConfigFile) -> RusticResult<String> {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path().to_str().unwrap(), LocalHooks::default())?;
        let backends = RepositoryBackends::new(Arc::new(backend));
        let repo = Repository::new(&RepositoryOptions::default(), &backends)?;
        let key = Key::new();
        let credentials = Credentials::master_key(&key.bytes());
        repo.be.create()?;
        let plain = serde_json::to_vec(config).unwrap();
        let stored = key.encrypt_data(&plain)?;
        repo.be
            .write_new(FileType::Config, &hash(&stored), stored.into())?;
        Ok(repo.open(&credentials).unwrap_err().display_log())
    }

    #[test]
    fn index_load_evicts_cached_packs_no_index_names() -> RusticResult<()> {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path().to_str().unwrap(), LocalHooks::default())?;
        let backends = RepositoryBackends::new(Arc::new(backend));
        let opts = RepositoryOptions::default().cache_dir(cache_root.path());
        let repo = Repository::new(&opts, &backends)?;
        let key = Key::new();
        let credentials = Credentials::master_key(&key.bytes());
        repo.be.create()?;
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()), POLY);
        let stored = key.encrypt_data(&serde_json::to_vec(&config).unwrap())?;
        repo.be
            .write_new(FileType::Config, &hash(&stored), stored.into())?;
        let repo = repo.open(&credentials)?;
        let cache = repo.status.open_status().cache.clone().unwrap();
        let stale = Id::random();
        cache.write_bytes(
            FileType::Pack,
            &stale,
            &bytes::Bytes::from_static(b"pack").into(),
        )?;
        assert!(cache.path(FileType::Pack, &stale).exists());
        let _indexed = repo.to_indexed_ids()?;
        assert!(!cache.path(FileType::Pack, &stale).exists());
        Ok(())
    }

    #[test]
    fn open_rejects_hot_only_repository() -> RusticResult<()> {
        let mut config = ConfigFile::new(2, RepositoryId::from(Id::random()), POLY);
        config.is_hot = Some(true);
        assert!(open_error(&config)?.contains("hot part of a split repository"));
        Ok(())
    }

    #[test]
    fn open_rejects_a_polynomial_restic_rejects() -> RusticResult<()> {
        // even, so divisible by x
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()), POLY ^ 1);
        assert!(open_error(&config)?.contains("is reducible"));
        Ok(())
    }

    #[test]
    fn open_rejects_a_polynomial_rabin_cannot_use() -> RusticResult<()> {
        // restic's predicate passes 0, but the Rabin chunker cannot divide by it
        let config = ConfigFile::new(2, RepositoryId::from(Id::random()), 0);
        assert!(open_error(&config)?.contains("needs 8 to 56"));
        Ok(())
    }
}
