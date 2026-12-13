pub(crate) mod file_archiver;
pub(crate) mod parent;
pub(crate) mod tree;
pub(crate) mod tree_archiver;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

use crate::{
    DataId,
    observe::{Observer, Stage, Work},
    parallelism::Parallelism,
};

use crate::{
    Progress,
    archiver::{
        file_archiver::{FileArchiver, FileError},
        parent::Parent,
        tree::TreeIterator,
        tree_archiver::TreeArchiver,
    },
    backend::{ReadSource, ReadSourceEntry, ReadSourceError, decrypt::DecryptFullBackend},
    blob::{
        BlobType,
        packer::{Cancel, Cancelled},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{
        ReadGlobalIndex,
        indexer::{Indexer, SharedIndexer},
    },
    repofile::{
        RepoConfig,
        snapshotfile::{SnapshotFile, UNREPAIRED_TREES_TAG},
    },
};

/// Report a source-file error, count it, and continue the backup.
fn report_source_error(
    p: &Progress,
    errors: &AtomicU64,
    path: Option<&str>,
    during: &'static str,
    err: &RusticError,
) {
    _ = errors.fetch_add(1, Ordering::Relaxed);
    p.error(path, during, &err.display_log());
}

/// Rejects Windows paths whose prefix is not a plain drive letter (`C:`): verbatim
/// (`\\?\`), device namespace (`\\.\`, `\\?\GLOBALROOT\...`) and UNC prefixes. Snapshot
/// paths and tree positions must be the logical drive-absolute paths restic restores to;
/// a shadow-copy device or share path would otherwise be recorded as if it were one.
/// Paths off Windows have no prefixes and always pass.
///
/// # Errors
///
/// * If `path` starts with an unsupported Windows prefix.
#[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
pub(crate) fn check_path_prefix(path: &std::path::Path) -> RusticResult<()> {
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && !matches!(prefix.kind(), std::path::Prefix::Disk(_))
    {
        return Err(RusticError::new(
            ErrorKind::InvalidInput,
            "Path `{path}` has an unsupported Windows prefix; only drive-letter paths can be archived.",
        )
        .attach_context("path", path.display().to_string()));
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

/// Stops pulling from a stage when the backup has been cancelled.
fn until_cancelled<I: Iterator>(
    cancel: &Cancel,
    mut iter: I,
) -> impl Iterator<Item = I::Item> + use<I> {
    let cancel = cancel.clone();
    std::iter::from_fn(move || if cancel.is_set() { None } else { iter.next() })
}

#[derive(thiserror::Error, Debug, displaydoc::Display)]
/// Tree stack empty
pub struct TreeStackEmptyError;

/// The `Archiver` is responsible for archiving files and trees.
/// It will read the file, chunk it, and write the chunks to the backend.
///
/// # Type Parameters
///
/// * `BE` - The backend type.
/// * `I` - The index to read from.
#[allow(missing_debug_implementations)]
#[allow(clippy::struct_field_names)]
pub struct Archiver<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> {
    /// The `FileArchiver` is responsible for archiving files.
    file_archiver: FileArchiver<'a, I>,

    /// The `TreeArchiver` is responsible for archiving trees.
    tree_archiver: TreeArchiver<'a, I>,

    /// The parent snapshot to use.
    parent: Parent,

    /// The `SharedIndexer` is used to index the data.
    indexer: SharedIndexer<BE>,

    /// The backend to write to.
    be: BE,

    /// The backend to write to.
    index: &'a I,

    /// The `SnapshotFile` to write to.
    snap: SnapshotFile,

    /// The backup's stop signal, shared with both archivers and their packers.
    cancel: Cancel,

    /// Monotonic origins of the summary's `total_duration` (the archive operation,
    /// parent-tree setup included) and `backup_duration` (this archiver). Durations are
    /// measured on the monotonic clock, as Go's `time.Since` does for restic, so a
    /// wall-clock step during the backup cannot distort them.
    started: Instant,
    backup_started: Instant,

    /// Files read and chunked at once (`Parallelism::file_readers`).
    file_readers: usize,
}

impl<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> Archiver<'a, BE, I> {
    /// Creates a new `Archiver`.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `index` - The index to read from.
    /// * `config` - The config file.
    /// * `parent` - The parent snapshot to use.
    /// * `snap` - The `SnapshotFile` to write to.
    /// * `started` - When the archive operation began, the origin of `total_duration`.
    /// * `observer` - Watches this archive's pipeline; `None` for an unobserved backup.
    /// * `widths` - The file readers and both packers' compressors. The public backup
    ///   entry passes [`Parallelism::host`]; tests and the verifier pin a host size.
    ///
    /// # Errors
    ///
    /// * If the repository chunker parameters are unsupported.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        be: BE,
        index: &'a I,
        config: &RepoConfig,
        parent: Parent,
        mut snap: SnapshotFile,
        started: Instant,
        observer: Option<Arc<dyn Observer>>,
        widths: Parallelism,
    ) -> RusticResult<Self> {
        let chunker = config.chunker().for_backup()?;
        let indexer = Indexer::new(be.clone()).into_shared();
        let mut summary = snap.summary.take().unwrap_or_default();
        summary.backup_start = crate::repofile::snapshotfile::now_utc();
        let backup_started = Instant::now();

        let cancel = Cancel::observed(observer);
        let file_archiver = FileArchiver::new(
            be.clone(),
            index,
            indexer.clone(),
            config,
            chunker,
            cancel.clone(),
            widths.compressors(BlobType::Data),
        );
        let tree_archiver = TreeArchiver::new(
            be.clone(),
            index,
            indexer.clone(),
            config,
            summary,
            parent.live_read_failures(),
            cancel.clone(),
            widths.compressors(BlobType::Tree),
        );

        Ok(Self {
            file_archiver,
            tree_archiver,
            parent,
            indexer,
            be,
            index,
            snap,
            cancel,
            started,
            backup_started,
            file_readers: widths.file_readers,
        })
    }

    /// Archives the given source.
    ///
    /// This will archive all files and trees in the given source.
    ///
    /// # Type Parameters
    ///
    /// * `R` - The type of the source.
    ///
    /// # Arguments
    ///
    /// * `src` - The source to archive.
    /// * `skip_identical_parent` - Skip saving an identical tree when no trees are unrepaired.
    /// * `p` - The progress bar.
    ///
    /// # Errors
    ///
    /// * The first fatal error of the backup: a failed pack write, a failed index or
    ///   snapshot write, an error building the trees. Per-entry source errors are not
    ///   fatal; they are counted in the summary's `error_count`.
    ///
    /// A fatal error stops the backup promptly: no source entry is pulled after the stop
    /// is seen, a file being read stops at its next chunk, and no pack write starts (see
    /// [`Cancel`]). Reads already under way finish before the error is returned.
    pub fn archive<R>(
        self,
        src: &R,
        skip_identical_parent: bool,
        p: &Progress,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        let result = self.run(src, skip_identical_parent, p);
        if let Some(observer) = cancel.observer() {
            observer.archive_returning(cancel.is_set());
        }
        // `self` is gone with every packer joined, so nothing records a cause any more.
        result.map_err(|err| cancel.take_cause().unwrap_or(err))
    }

    /// Reads the source and builds its trees; stops early once `self.cancel` is set.
    fn walk<R>(&mut self, src: &R, p: &Progress, error_count: &AtomicU64) -> Result<(), Cancelled>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        let readers = self.file_readers;
        let result = crate::pipeline::run(&cancel, None, |pipeline| -> Result<(), Cancelled> {
            let entries = until_cancelled(&cancel, src.entries());
            let path_cancel = cancel.clone();
            let iter = entries.filter_map(move |item| match item {
                Err(ReadSourceError { path, error }) => {
                    let path = path.to_string_lossy();
                    report_source_error(p, error_count, Some(&path), "scan", &error);
                    None
                }
                Ok(ReadSourceEntry { path, node, open }) => {
                    if let Err(err) = check_path_prefix(&path) {
                        let path = path.to_string_lossy();
                        report_source_error(p, error_count, Some(&path), "scan", &err);
                        return None;
                    }
                    let directory = if node.is_dir() {
                        path
                    } else if let Some(parent) = path.parent() {
                        parent.to_path_buf()
                    } else {
                        path_cancel.fail(
                            RusticError::new(
                                ErrorKind::InvalidInput,
                                "Source entry `{path}` has no parent directory.",
                            )
                            .attach_context("path", path.display().to_string()),
                        );
                        return None;
                    };
                    Some((directory, node, open))
                }
            });
            // handle beginning and ending of trees
            let iter = TreeIterator::new(iter);

            // use parent snapshot; a directory closed that was never opened breaks the
            // walk's contract, so the backup stops rather than drop the entry
            let parent_cancel = cancel.clone();
            let (parent, be, index) = (&mut self.parent, &self.be, self.index);
            let iter = iter.map_while(move |item| {
                parent.process(be, index, item).ok().or_else(|| {
                    parent_cancel.fail(RusticError::new(
                        ErrorKind::Internal,
                        "The backup walk closed a directory it had not opened.",
                    ));
                    None
                })
            });
            let observer = cancel.observer();
            let iter = iter.map(move |item| Work::track(observer, Stage::Files, item, 0));
            // archive files in parallel
            let iter = pipeline.ordered_map(
                iter,
                readers,
                |item| {
                    item.run(
                        |item| self.file_archiver.process(item, p),
                        file_output_bytes,
                    )
                },
                Work::yielded,
            );
            let iter = pipeline.readahead(iter).map(Work::consume);
            iter.filter_map(|item| match item {
                Ok(item) => Some(item),
                // not a property of the file: the cause is recorded in `cancel`
                Err(FileError::Cancelled) => None,
                Err(FileError::Source(err)) => {
                    report_source_error(
                        p,
                        error_count,
                        err.context_value("path"),
                        "archival",
                        &err,
                    );
                    None
                }
            })
            .try_for_each(|item| {
                if cancel.is_set() {
                    return Err(Cancelled);
                }
                self.tree_archiver.add(item).map_err(|err| {
                    cancel.fail(err);
                    Cancelled
                })
            })
        });
        if let Some(observer) = cancel.observer() {
            observer.joined(Stage::Files);
        }
        result
    }

    /// [`Archiver::archive`], with every fatal error recorded in `self.cancel`.
    fn run<R>(
        mut self,
        src: &R,
        skip_identical_parent: bool,
        p: &Progress,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let error_count = AtomicU64::new(0);
        let cancel = self.cancel.clone();

        let walked = self.walk(src, p, &error_count);
        if let Some(observer) = cancel.observer() {
            observer.walk_finished();
        }
        // A stopped walk may end like a complete one (the source returned no more
        // entries), so the flag decides, here and before each later step.
        let stopped = || -> RusticResult<()> {
            if walked.is_err() || cancel.is_set() {
                Err(Cancel::stopped())
            } else {
                Ok(())
            }
        };
        stopped()?;

        let stats = self
            .file_archiver
            .finalize()
            .map_err(|err| cancel.record(err))?;
        stopped()?;
        let (id, mut summary, unrepaired) = self
            .tree_archiver
            .finalize(self.parent.loaded_root())
            .map_err(|err| cancel.record(err))?;
        stats.apply(&mut summary, BlobType::Data);
        summary.error_count = error_count.load(Ordering::Relaxed);
        summary.parent_tree_read_failures = self.parent.tree_read_failures;
        summary.parent_nodes_rejected = self.parent.nodes_rejected;
        summary.unrepaired_trees = unrepaired.len() as u64;
        self.snap.tree = id;
        stopped()?;

        self.indexer.finalize().map_err(|err| cancel.record(err))?;
        // both packers are joined: a failure of either is recorded by now
        stopped()?;

        // One monotonic end for both durations. Timing ends before the snapshot write.
        let end = Instant::now();
        summary.finalize(
            crate::repofile::snapshotfile::now_utc(),
            end.saturating_duration_since(self.backup_started),
            end.saturating_duration_since(self.started),
        );
        self.snap.summary = Some(summary);
        if unrepaired.is_empty() {
            _ = self.snap.tags.0.remove(UNREPAIRED_TREES_TAG);
        } else {
            _ = self.snap.tags.0.insert(UNREPAIRED_TREES_TAG.to_owned());
        }

        // Only against a root that was read: a parent whose root failed compared
        // nothing, so an identical rebuilt root is still published.
        // Publish the diagnostic marker even when the tree matches the parent.
        if !skip_identical_parent
            || !unrepaired.is_empty()
            || Some(self.snap.tree) != self.parent.loaded_root()
        {
            let id = self
                .be
                .save_file(&self.snap)
                .map_err(|err| cancel.record(err))?;
            self.snap.id = id.into();
        }

        // The summary and tag carry the warning to the caller. Keep a bounded
        // sample for debugging repository damage.
        if !unrepaired.is_empty() {
            let sample: Vec<_> = unrepaired
                .iter()
                .take(5)
                .map(|id| id.to_hex().as_str().to_owned())
                .collect();
            log::debug!("unrepaired tree IDs (sample): {}", sample.join(", "));
        }

        p.finish();
        Ok(self.snap)
    }
}

/// The bytes a file stage result holds for the observer: its content list.
fn file_output_bytes(item: &Result<tree_archiver::TreeItem, FileError>) -> usize {
    match item {
        Ok(tree::TreeType::Other((_, node, _))) => node
            .content
            .as_ref()
            .map_or(0, |ids| ids.capacity() * size_of::<DataId>()),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        io::Cursor,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize},
        },
        time::{Duration, Instant},
    };

    use crate::ByteSize;
    use bytes::Bytes;

    use super::*;
    use crate::{
        BackendFile, BackupOptions, BytesList, ConfigOptions, FileType, Id, KeyOptions,
        ReadBackend, Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions,
        WriteBackend,
        backend::node::{Metadata, Node, NodeType},
        backends::LocalBackend,
        error::ErrorKind,
    };

    /// A local repository whose pack writes fail once `fail` is set; counts the failures.
    #[derive(Debug)]
    struct FailingPacks {
        inner: LocalBackend,
        fail: AtomicBool,
        failed: Arc<AtomicUsize>,
    }

    impl ReadBackend for FailingPacks {
        fn location(&self) -> String {
            self.inner.location()
        }

        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            self.inner.list_with_size(tpe)
        }

        fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
            self.inner.read_full_at_most(tpe, id, limit)
        }

        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            self.inner.read_partial(tpe, id, offset, length)
        }
    }

    impl WriteBackend for FailingPacks {
        fn create(&self) -> RusticResult<()> {
            self.inner.create()
        }

        fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
            if file.file_type() == FileType::Pack && self.fail.load(Ordering::SeqCst) {
                _ = self.failed.fetch_add(1, Ordering::SeqCst);
                return Err(RusticError::new(ErrorKind::Backend, "pack write failed"));
            }
            self.inner.write_bytes(file, id, content)
        }

        fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
            self.inner.write_new(tpe, id, content)
        }

        fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
            self.inner.remove(tpe, id)
        }
    }

    /// `files` files of `len` bytes each, the first `distinct` of them distinct and the
    /// rest copies of the first; counts the entries pulled. A copy is only handed out once
    /// `failed` is nonzero, so the copies cannot all be read before the failure.
    struct CountingSource {
        files: usize,
        distinct: usize,
        len: usize,
        pulled: Arc<AtomicUsize>,
        failed: Arc<AtomicUsize>,
    }

    impl ReadSource for CountingSource {
        type Open = Cursor<Vec<u8>>;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn entries(&self) -> Self::Iter {
            let (len, distinct, pulled) = (self.len, self.distinct, self.pulled.clone());
            let failed = self.failed.clone();
            Box::new((0..self.files).map(move |i| {
                _ = pulled.fetch_add(1, Ordering::SeqCst);
                if i >= distinct {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while failed.load(Ordering::SeqCst) == 0 {
                        assert!(Instant::now() < deadline, "no pack write failed");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                // a cheap generator, seeded per distinct file
                let seed = if i < distinct { i } else { 0 };
                let mut x = (seed as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let data: Vec<u8> = (0..len)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x.to_le_bytes()[0]
                    })
                    .collect();
                let meta = Metadata {
                    size: len as u64,
                    ..Metadata::default()
                };
                let name = OsString::from(format!("f{i:05}"));
                Ok(ReadSourceEntry {
                    path: PathBuf::from("/src").join(&name),
                    node: Node::new_node(&name, NodeType::File, meta),
                    open: Some(Cursor::new(data)),
                })
            }))
        }
    }

    /// [`assert_backup_stops_at`] at the widths of a 1-, 2- and 4-core host, each on a
    /// fresh repository and source (the source's copy gate opens on the backend's first
    /// failure, so nothing may carry over between widths).
    fn assert_backup_stops(files: usize, distinct: usize) -> anyhow::Result<()> {
        for cores in [1, 2, 4] {
            assert_backup_stops_at(files, distinct, Parallelism::for_cores(cores))
                .map_err(|e| e.context(format!("at {cores} cores")))?;
        }
        Ok(())
    }

    /// Runs a backup of `files` 16 KiB files, `distinct` of them distinct, into a
    /// repository with 1 MiB data packs whose pack writes all fail, at `widths`. Asserts
    /// it fails with the write error, read less than half the source and saved no
    /// snapshot.
    fn assert_backup_stops_at(
        files: usize,
        distinct: usize,
        widths: Parallelism,
    ) -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(FailingPacks {
            inner: LocalBackend::new(dir.path().to_str().unwrap()),
            fail: AtomicBool::new(false),
            failed: Arc::new(AtomicUsize::new(0)),
        });
        let backends = RepositoryBackends::new(backend.clone());
        let config = ConfigOptions {
            set_datapack_size: Some(ByteSize::mib(1)),
            set_datapack_growfactor: Some(0),
            set_datapack_size_limit: Some(ByteSize::mib(1)),
            ..ConfigOptions::default()
        };
        let repo = Repository::new(&RepositoryOptions::default(), &backends)
            .unwrap()
            .init("test", &KeyOptions::cheap_kdf(), &config)
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        backend.fail.store(true, Ordering::SeqCst);

        let pulled = Arc::new(AtomicUsize::new(0));
        let src = CountingSource {
            files,
            distinct,
            len: 16 * 1024,
            pulled: pulled.clone(),
            failed: backend.failed.clone(),
        };
        let snap = SnapshotOptions::default().to_snapshot().unwrap();
        let opts = BackupOptions::default();
        let err = crate::commands::backup::archive_with_parent_outcome(
            &repo,
            &opts,
            None,
            &src,
            snap,
            &[PathBuf::from("/src")],
            None,
            widths,
        )
        .unwrap_err();

        assert!(err.to_string().contains("pack write failed"), "{err}");
        let pulled = pulled.load(Ordering::SeqCst);
        assert!(pulled < files / 2, "{pulled} of {files} entries were read");
        let snapshots = backend.inner.list_with_size(FileType::Snapshot).unwrap();
        assert_eq!(snapshots.len(), 0, "a snapshot was saved");
        Ok(())
    }

    /// A failed pack write stops the backup: 64 MiB of distinct data, the first pack fails.
    #[test]
    fn a_failed_pack_write_stops_the_backup() -> anyhow::Result<()> {
        assert_backup_stops(4096, 4096)
    }

    /// The writer's failure stops the backup by itself: after the first full pack, the
    /// source only repeats data, so no later pack is submitted that could notice it.
    #[test]
    fn a_failed_last_pack_write_stops_the_backup() -> anyhow::Result<()> {
        // 400 distinct files fill a 1 MiB pack even though the generated data compresses
        assert_backup_stops(4096, 400)
    }

    /// Files whose stat size is not the length their reader returns: each pair is
    /// (stat size, bytes).
    struct MisstatedSource(Vec<(u64, usize)>);

    impl ReadSource for MisstatedSource {
        type Open = Cursor<Vec<u8>>;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn entries(&self) -> Self::Iter {
            let files = self.0.clone();
            Box::new(files.into_iter().enumerate().map(|(i, (stat, len))| {
                let meta = Metadata {
                    size: stat,
                    ..Metadata::default()
                };
                let name = OsString::from(format!("f{i}"));
                Ok(ReadSourceEntry {
                    path: PathBuf::from("/src").join(&name),
                    node: Node::new_node(&name, NodeType::File, meta),
                    open: Some(Cursor::new(vec![b'x'; len])),
                })
            }))
        }
    }

    /// A file node's size is the bytes read, not the stat size, whether the file shrank
    /// or grew after its stat.
    #[test]
    fn a_file_node_records_the_bytes_read_as_its_size() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backends =
            RepositoryBackends::new(Arc::new(LocalBackend::new(dir.path().to_str().unwrap())));
        let repo = Repository::new(&RepositoryOptions::default(), &backends)
            .unwrap()
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let src = MisstatedSource(vec![(100, 40), (10, 70), (0, 5)]);
        let snap = repo
            .archive(
                &BackupOptions::default(),
                None,
                &src,
                SnapshotOptions::default().to_snapshot().unwrap(),
                &[PathBuf::from("/src")],
            )
            .unwrap();
        let repo = Repository::new(&RepositoryOptions::default(), &backends)
            .unwrap()
            .open(&crate::Credentials::password("test"))
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        for (i, len) in [40, 70, 5].into_iter().enumerate() {
            let node = repo
                .node_from_snapshot_and_path(&snap, &format!("src/f{i}"))
                .unwrap();
            assert_eq!(node.meta.size, len, "f{i}");
        }
        assert_eq!(snap.summary.unwrap().total_bytes_processed, 115);
        Ok(())
    }

    /// A parent whose root tree cannot be read is not recorded as the parent, and an
    /// unchanged source that rebuilds the same root is still published (with the root
    /// written again) under `skip_if_unchanged`: nothing was compared against it.
    #[test]
    fn a_parent_whose_root_cannot_be_read_is_not_the_parent() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backends =
            RepositoryBackends::new(Arc::new(LocalBackend::new(dir.path().to_str().unwrap())));
        let options = RepositoryOptions::default();
        let open = || {
            Repository::new(&options, &backends)
                .unwrap()
                .open(&crate::Credentials::password("test"))
                .unwrap()
                .to_indexed_ids()
                .unwrap()
        };
        let repo = Repository::new(&options, &backends)
            .unwrap()
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let source = || CountingSource {
            files: 2,
            distinct: 2,
            len: 1024,
            pulled: Arc::new(AtomicUsize::new(0)),
            failed: Arc::new(AtomicUsize::new(1)),
        };
        let paths = [PathBuf::from("/src")];
        let opts = BackupOptions::default();
        let first = repo
            .archive(
                &opts,
                None,
                &source(),
                SnapshotOptions::default().to_snapshot().unwrap(),
                &paths,
            )
            .unwrap();

        let repo = open();
        let root_blob = crate::blob::BlobId::from(*first.tree);
        let packs: Vec<_> =
            crate::index::ReadIndex::get_ids(repo.index(), BlobType::Tree, &root_blob)
                .into_iter()
                .map(|e| e.pack.to_hex())
                .collect();
        assert_eq!(packs.len(), 1);
        std::fs::remove_file(
            dir.path()
                .join("data")
                .join(&packs[0][..2])
                .join(&*packs[0]),
        )
        .unwrap();

        let mut opts = opts;
        opts.parent_opts.skip_if_unchanged = true;
        let (second, outcome) = repo
            .archive_with_parent_outcome(
                &opts,
                Some(&first),
                &source(),
                SnapshotOptions::default().to_snapshot().unwrap(),
                &paths,
            )
            .unwrap();
        assert_eq!(outcome.unreadable_root().unwrap().0, first.id);
        assert_eq!(
            second.summary.as_ref().unwrap().parent_tree_read_failures,
            1
        );
        assert_eq!(second.tree, first.tree);
        assert_eq!(second.parent, None);
        assert_eq!(second.parents, []);
        // saved, not skipped (a skipped snapshot keeps the null id)
        assert_ne!(
            second.id,
            crate::repofile::snapshotfile::SnapshotId::default()
        );

        let repo = open();
        let saved = repo.get_snapshot(&second.id, 1 << 20).unwrap();
        assert_eq!(saved.parent, None);
        // the root (holding `src`) was written again and reads
        assert_eq!(repo.get_tree(&first.tree).unwrap().nodes.len(), 1);
        Ok(())
    }
}
