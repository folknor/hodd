pub(crate) mod expected;
pub(crate) mod file_archiver;
pub(crate) mod listed_trees;
pub(crate) mod parent;
pub(crate) mod tree;
pub(crate) mod tree_archiver;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::{
    DataId,
    observe::{Stage, Work},
    parallelism::{
        Parallelism,
        budget::{FILE_WINDOW_BYTES, FILE_WINDOW_ITEMS, RENDEZVOUS_CAPACITY, WALK_QUEUE},
    },
};

use crate::{
    archiver::{
        expected::ExpectedFiles,
        file_archiver::{FileArchiver, FileError},
        parent::{DirWithParent, Parent},
        tree::{TreeIterator, TreeType},
        tree_archiver::TreeArchiver,
    },
    backend::{
        ReadSource, ReadSourceEntry, ReadSourceError,
        decrypt::DecryptFullBackend,
        node::{Node, NodeType},
    },
    blob::{
        BlobType,
        packer::{Cancel, Cancelled},
    },
    diagnostics::{BackupDiagnostics, SourceStage},
    error::{ErrorKind, RusticError, RusticResult},
    index::{
        ReadGlobalIndex,
        indexer::{Indexer, SharedIndexer},
    },
    pipeline::Window,
    repofile::{
        RepoConfig,
        snapshotfile::{SnapshotFile, UNREPAIRED_TREES_TAG},
    },
};

/// Count a skipped entry and report it: the two always happen together, so a successful
/// archive reports exactly the entries its `error_count` counts.
fn report_source_error(
    diagnostics: &dyn BackupDiagnostics,
    errors: &AtomicU64,
    path: &std::path::Path,
    stage: SourceStage,
    err: &RusticError,
) {
    _ = errors.fetch_add(1, Ordering::Relaxed);
    diagnostics.source_error(path, stage, &err.display_log());
}

/// The walk contract for a non-directory entry, beyond what the source error type can
/// say: its path ends in the node's name (the archiver places the node in the tree under
/// its directory and reports it by `directory/name`), and a file brings its reader. A
/// violation stops the backup with an internal error rather than dropping the entry.
/// The check runs before the parent comparison, so a matching parent cannot hide it.
fn check_entry_contract(path: &std::path::Path, node: &Node, has_reader: bool) -> RusticResult<()> {
    let violation = if path.file_name() != Some(&*node.name()) {
        "Source entry `{path}` does not end in its node's name."
    } else if node.node_type == NodeType::File && !has_reader {
        "Backup traversal did not provide a reader for source file `{path}`."
    } else {
        return Ok(());
    };
    Err(RusticError::new(ErrorKind::Internal, violation)
        .attach_context("path", path.display().to_string())
        .ask_report())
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

/// Turns a source item into the directory it belongs to, its node and its opener. `None` leaves
/// it out: a scan failure is reported, and an entry against the walk contract stops the backup.
fn place_entry<O>(
    item: Result<ReadSourceEntry<O>, ReadSourceError>,
    diagnostics: &dyn BackupDiagnostics,
    errors: &AtomicU64,
    cancel: &Cancel,
) -> Option<(PathBuf, Node, Option<O>)> {
    let ReadSourceEntry { path, node, open } = match item {
        Ok(entry) => entry,
        Err(ReadSourceError { path, error }) => {
            report_source_error(diagnostics, errors, &path, SourceStage::Scan, &error);
            return None;
        }
    };
    if let Err(err) = check_path_prefix(&path) {
        report_source_error(diagnostics, errors, &path, SourceStage::Scan, &err);
        return None;
    }
    let directory = if node.is_dir() {
        path
    } else if let Some(parent) = path.parent() {
        if let Err(err) = check_entry_contract(&path, &node, open.is_some()) {
            cancel.fail(err);
            return None;
        }
        parent.to_path_buf()
    } else {
        // Other ReadSource implementations can supply an invalid non-directory root.
        cancel.fail(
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

/// Stops pulling from a stage when the backup has been cancelled.
fn until_cancelled<I: Iterator>(
    cancel: &Cancel,
    mut iter: I,
) -> impl Iterator<Item = I::Item> + use<I> {
    let cancel = cancel.clone();
    std::iter::from_fn(move || if cancel.is_set() { None } else { iter.next() })
}

/// The `Archiver` is responsible for archiving files and trees.
/// It will read the file, chunk it, and write the chunks to the backend.
///
/// # Type Parameters
///
/// * `BE` - The backend type.
/// * `I` - The index to read from.
#[allow(clippy::struct_field_names)]
pub(crate) struct Archiver<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> {
    /// The `FileArchiver` is responsible for archiving files.
    file_archiver: FileArchiver<'a, I>,

    /// The `TreeArchiver` is responsible for archiving trees.
    tree_archiver: TreeArchiver<'a, I>,

    /// The parent snapshot to use. Borrowed, so its counts outlive a failed archive.
    parent: &'a mut Parent,

    /// The `SharedIndexer` is used to index the data.
    indexer: SharedIndexer<BE>,

    /// The backend to write to.
    be: BE,

    /// The repository index the parent walk reads parent trees through.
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
    file_readers: NonZeroUsize,
}

impl<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> Archiver<'a, BE, I> {
    /// Creates an observed archiver for the pipeline benchmark.
    #[cfg(feature = "bench-harness")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        be: BE,
        index: &'a I,
        config: &RepoConfig,
        parent: &'a mut Parent,
        snap: SnapshotFile,
        started: Instant,
        observer: Option<std::sync::Arc<dyn crate::observe::Observer>>,
        widths: Parallelism,
    ) -> RusticResult<Self> {
        Self::with_cancel(
            be,
            index,
            config,
            parent,
            snap,
            started,
            Cancel::observed(observer),
            widths,
        )
    }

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
    /// * `cancel` - The archive stop signal and its optional observer.
    /// * `widths` - The file readers and both packers' compressors. The public backup
    ///   entry passes [`Parallelism::host`]; tests and the verifier pin a host size.
    ///
    /// # Errors
    ///
    /// * If the repository chunker parameters are unsupported or a packer thread
    ///   could not start.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_cancel(
        be: BE,
        index: &'a I,
        config: &RepoConfig,
        parent: &'a mut Parent,
        mut snap: SnapshotFile,
        started: Instant,
        cancel: Cancel,
        widths: Parallelism,
    ) -> RusticResult<Self> {
        let chunker = config.chunker().for_backup()?;
        let indexer = Indexer::observed(be.clone(), cancel.clone()).into_shared();
        let mut summary = snap.summary.take().unwrap_or_default();
        summary.backup_start = crate::repofile::snapshotfile::now_utc();
        let backup_started = Instant::now();

        let file_archiver = FileArchiver::new(
            be.clone(),
            index,
            indexer.clone(),
            config,
            chunker,
            cancel.clone(),
            widths.compressors(BlobType::Data),
        )?;
        let tree_archiver = TreeArchiver::new(
            be.clone(),
            index,
            indexer.clone(),
            config,
            summary,
            parent.root_failure.take(),
            cancel.clone(),
            widths.compressors(BlobType::Tree),
        )?;
        if cancel.is_set() {
            // Startup has admitted no input. Join the packers before taking the cause.
            drop(tree_archiver);
            drop(file_archiver);
            return Err(cancel.take_cause().unwrap_or_else(Cancel::stopped));
        }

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

    /// Has the summary say how many of `files` the snapshot's tree does not hold.
    pub(crate) fn expect_files(&mut self, files: &[(PathBuf, u64)]) {
        self.tree_archiver.expected = ExpectedFiles::new(files);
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
    /// * `diagnostics` - Receives each skipped entry, each changed file length and the
    ///   repository damage met on the way.
    ///
    /// # Errors
    ///
    /// * The first fatal error of the backup: a failed pack write, a failed index or
    ///   snapshot write, an error building the trees, a source entry breaking the walk
    ///   contract. Per-entry source errors are not fatal; they are counted in the
    ///   summary's `error_count` and reported to `diagnostics`.
    ///
    /// A fatal error stops the backup promptly: no source entry is pulled after the stop
    /// is seen, a file being read stops at its next chunk, and no pack write starts (see
    /// [`Cancel`]). Reads already under way finish before the error is returned. The
    /// archive joins the pack writers and attempts to save pending index entries for
    /// completed packs before returning. If that save fails, the error returned says so.
    pub(crate) fn archive<R>(
        self,
        src: &R,
        diagnostics: &dyn BackupDiagnostics,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        let result = self.run(src, diagnostics);
        if let Some(observer) = cancel.observer() {
            observer.archive_returning(cancel.is_set());
        }
        // `self` is gone with every packer joined, so nothing records a cause any more.
        result.map_err(|err| cancel.take_cause().unwrap_or(err))
    }

    /// Reads the source and builds its trees; stops early once `self.cancel` is set.
    fn walk<R>(
        &mut self,
        src: &R,
        diagnostics: &dyn BackupDiagnostics,
        error_count: &AtomicU64,
    ) -> Result<(), Cancelled>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        let readers = self.file_readers;
        let result = crate::pipeline::run(&cancel, None, |pipeline| -> Result<(), Cancelled> {
            let entries = until_cancelled(&cancel, src.entries());
            let entry_cancel = cancel.clone();
            let iter = entries
                .filter_map(move |item| place_entry(item, diagnostics, error_count, &entry_cancel));
            // handle beginning and ending of trees
            let order_cancel = cancel.clone();
            let iter = TreeIterator::new(iter)
                .map_while(move |item| item.map_err(|err| order_cancel.fail(err.into())).ok());

            // The walk is serial, and so is the match against the parent, which reads the
            // parent's trees from the repository. A thread and a queue for each let them
            // overlap each other and the file reads. In the file readers' input they would
            // run one after the other, each taking a reader away from its file.
            let iter = pipeline.readahead(iter, WALK_QUEUE);
            let parent_cancel = cancel.clone();
            let (parent, be, index) = (&mut *self.parent, &self.be, self.index);
            let iter = iter.map_while(move |item| {
                // The backup may have stopped while this waited for the item.
                if parent_cancel.is_set() {
                    return None;
                }
                parent
                    .process(be, index, item, diagnostics)
                    .map_err(|err| parent_cancel.fail(err))
                    .ok()
            });
            let iter = pipeline.readahead(iter, WALK_QUEUE);
            let observer = cancel.observer();
            let iter = iter.map(move |item| Work::track(observer, Stage::Files, item, 0));
            // Archive files in parallel. A finished result holds no file content, so many may
            // wait behind a long file while the readers go on past directory markers, reused
            // files and short ones to the next long file.
            let window = Window {
                items: FILE_WINDOW_ITEMS,
                bytes: FILE_WINDOW_BYTES,
                weigh: |item: &Work<_>| file_result_bytes(item.item()),
            };
            let iter = pipeline.ordered_window(
                iter,
                readers,
                window,
                |item| {
                    item.run(
                        |item| match item {
                            TreeType::NewTree(dir) => TreeType::NewTree(dir),
                            TreeType::EndTree => TreeType::EndTree,
                            TreeType::Other(entry) => {
                                TreeType::Other(self.file_archiver.process(entry, diagnostics))
                            }
                        },
                        file_result_bytes,
                    )
                },
                Work::yielded,
            );
            let mut iter = pipeline
                .readahead(iter, RENDEZVOUS_CAPACITY)
                .map(Work::consume);
            iter.try_for_each(|item| {
                let item = match item {
                    TreeType::NewTree(dir) => TreeType::NewTree(dir),
                    TreeType::EndTree => TreeType::EndTree,
                    TreeType::Other(Ok(entry)) => TreeType::Other(entry),
                    // not a property of the file: the cause is recorded in `cancel`
                    TreeType::Other(Err(FileError::Cancelled)) => return Err(Cancelled),
                    TreeType::Other(Err(FileError::Source { path, error })) => {
                        report_source_error(
                            diagnostics,
                            error_count,
                            &path,
                            SourceStage::Archival,
                            &error,
                        );
                        return Ok(());
                    }
                };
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
    fn run<R>(mut self, src: &R, diagnostics: &dyn BackupDiagnostics) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let error_count = AtomicU64::new(0);
        let cancel = self.cancel.clone();

        let walked = if cancel.is_set() {
            Err(Cancelled)
        } else {
            self.walk(src, diagnostics, &error_count)
        };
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
        let packed = stopped().and_then(|()| {
            let stats = self
                .file_archiver
                .finalize()
                .map_err(|err| cancel.record(err))?;
            stopped()?;
            let (id, summary, unrepaired) = self
                .tree_archiver
                .finalize(self.parent.loaded_root())
                .map_err(|err| cancel.record(err))?;
            Ok((stats, id, summary, unrepaired))
        });

        // The closure consumes both packers. On an early return their drops join the
        // writers and discard queued packs. Only successful writes reach the indexer.
        let saved = self.indexer.finalize();
        let (stats, id, mut summary, unrepaired) = match packed {
            Ok(packed) => {
                saved.map_err(|err| cancel.record(err))?;
                packed
            }
            Err(err) => {
                return Err(match saved {
                    Ok(()) => err,
                    // Every stage that records a cause is joined.
                    Err(save) => with_index_save_failure(cancel.take_cause().unwrap_or(err), &save),
                });
            }
        };
        stats.apply(&mut summary, BlobType::Data);
        summary.error_count = error_count.load(Ordering::Relaxed);
        summary.parent_tree_read_failures = self.parent.counts.tree_read_failures();
        summary.parent_nodes_rejected = self.parent.counts.nodes_rejected();
        summary.unrepaired_trees = unrepaired.len() as u64;
        self.snap.tree = id;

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

        // Admit the snapshot write only after the index is saved and the stop flag is clear.
        stopped()?;
        let id = self
            .be
            .save_file(&self.snap)
            .map_err(|err| cancel.record(err))?;
        self.snap.id = id.into();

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

        Ok(self.snap)
    }
}

/// Adds the failed index save of a stopped backup to the error that stopped it.
///
/// The detail is unused context, so it renders after the kind and code of `err` but before
/// its causes. It is cut to [`INDEX_SAVE_FAILURE_BYTES`] because the worker cuts the whole
/// report to a few KiB. That is best effort: a very long `err` can still lose its end.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
fn with_index_save_failure(err: Box<RusticError>, save: &RusticError) -> Box<RusticError> {
    let mut detail = save.display_log();
    detail.truncate(detail.floor_char_boundary(INDEX_SAVE_FAILURE_BYTES));
    err.append_guidance_line(
        "The index of packs already written could not be saved either, so the next backup may upload their content again.",
    )
    .attach_context("index_save_failure", detail)
}

/// The most of a failed index save that the error of a stopped backup quotes.
const INDEX_SAVE_FAILURE_BYTES: usize = 1024;

/// What a file stage result holds that can be large: the ids of its chunks, its attributes
/// (a Windows security descriptor is one) and the marked copy of a damaged parent tree.
fn file_result_bytes(
    item: &TreeType<Result<tree_archiver::FinishedEntry, FileError>, DirWithParent>,
) -> usize {
    let (node, marked) = match item {
        TreeType::NewTree((_, node, dir)) => (
            node,
            dir.failure
                .as_ref()
                .and_then(|failure| failure.marked.as_ref())
                .map_or(0, bytes::Bytes::len),
        ),
        TreeType::Other(Ok((_, node, _))) => (node, 0),
        TreeType::Other(Err(_)) | TreeType::EndTree => return 0,
    };
    let ids = node
        .content
        .as_ref()
        .map_or(0, |ids| ids.capacity() * size_of::<DataId>());
    let generic: usize = node
        .generic_attributes
        .values()
        .map(|value| value.get().len())
        .sum();
    let extended: usize = node
        .meta
        .extended_attributes
        .iter()
        .map(|attribute| attribute.name.len() + attribute.value.as_ref().map_or(0, Vec::len))
        .sum();
    ids + generic + extended + marked
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        io::Cursor,
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::AtomicUsize,
            mpsc::{self, Receiver, Sender},
        },
        time::Duration,
    };

    use crate::ByteSize;
    use bytes::Bytes;

    use super::*;

    /// The one root every test source declares.
    static SRC: std::sync::LazyLock<[PathBuf; 1]> =
        std::sync::LazyLock::new(|| [PathBuf::from("/src")]);

    type Items<O> = Box<dyn Iterator<Item = Result<ReadSourceEntry<O>, ReadSourceError>> + Send>;

    /// The root's own entry, then `items`, which lie below it.
    fn below_src<O: Send + 'static>(
        items: impl Iterator<Item = Result<ReadSourceEntry<O>, ReadSourceError>> + Send + 'static,
    ) -> Items<O> {
        let root = ReadSourceEntry::synthesised_directories(&SRC[0]);
        Box::new(root.into_iter().map(Ok).chain(items))
    }

    use crate::{
        ArchiveCancellation, BackendFile, BackupOptions, BytesList, ConfigOptions, FileType, Id,
        KeyOptions, ReadBackend, Repository, RepositoryOptions, SnapshotOptions, WriteBackend,
        backend::{
            decrypt::{DecryptReadBackend, DecryptWriteBackend, ListedFile},
            node::Metadata,
        },
        backends::LocalBackend,
        blob::packer::PACK_WRITER_QUEUE,
        crypto::OVERHEAD,
        error::ErrorKind,
        observe::Observer,
        repofile::{configfile::Chunker, indexfile::IndexFile},
    };

    /// A local repository that can fail pack writes or request cancellation after a write.
    #[derive(Debug)]
    struct FailingPacks {
        inner: LocalBackend,
        packs_before_failure: AtomicUsize,
        cancel_after_write: Option<(FileType, ArchiveCancellation)>,
        fail_index: bool,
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
            if file.file_type() == FileType::Pack
                && self
                    .packs_before_failure
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_err()
            {
                return Err(RusticError::new(ErrorKind::Backend, "pack write failed"));
            }
            if self.fail_index && file.file_type() == FileType::Index {
                return Err(RusticError::new(ErrorKind::Backend, "index write failed"));
            }
            self.inner.write_bytes(file, id, content)?;
            if let Some((kind, cancel)) = &self.cancel_after_write
                && file.file_type() == *kind
            {
                cancel.cancel();
            }
            Ok(())
        }

        fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
            self.inner.write_new(tpe, id, content)
        }

        fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
            self.inner.remove(tpe, id)
        }
    }

    /// Records the source position when the writer records its error.
    struct SignalCancellation {
        signal: Sender<()>,
        pulled: Arc<AtomicUsize>,
        at_failure: Arc<AtomicUsize>,
    }

    impl Observer for SignalCancellation {
        fn cancel_recorded(&self, _at: Instant) {
            self.at_failure
                .store(self.pulled.load(Ordering::SeqCst), Ordering::SeqCst);
            _ = self.signal.send(());
        }
    }

    /// Counts source pulls and optionally parks the first duplicate until cancellation.
    struct CountingSource {
        files: usize,
        distinct: usize,
        len: usize,
        pulled: Arc<AtomicUsize>,
        wait_for_cancel: Option<Arc<Mutex<Receiver<()>>>>,
    }

    impl ReadSource for CountingSource {
        type Open = Cursor<Vec<u8>>;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let (len, distinct, pulled) = (self.len, self.distinct, self.pulled.clone());
            let wait_for_cancel = self.wait_for_cancel.clone();
            below_src((0..self.files).map(move |i| {
                _ = pulled.fetch_add(1, Ordering::SeqCst);
                let name = OsString::from(format!("f{i:05}"));
                let path = PathBuf::from("/src").join(&name);
                if i == distinct
                    && let Some(wait) = &wait_for_cancel
                    && wait
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .is_err()
                {
                    return Err(ReadSourceError {
                        path,
                        error: RusticError::new(ErrorKind::Internal, "no cancellation recorded"),
                    });
                }
                // Stored without compression in the failure tests. A distinct prefix
                // gives each file its own chunk id.
                let seed = if i < distinct { i } else { 0 };
                let mut data = vec![0; len];
                data[..size_of::<usize>()].copy_from_slice(&seed.to_le_bytes());
                let meta = Metadata {
                    size: len as u64,
                    ..Metadata::default()
                };
                Ok(ReadSourceEntry {
                    path,
                    node: Node::new_node(&name, NodeType::File, meta),
                    open: Some(Cursor::new(data)),
                })
            }))
        }
    }

    const FAILURE_TEST_FILES: usize = 128;
    const FAILURE_TEST_FILE_BYTES: usize = 16 * 1024;
    const FAILURE_TEST_PACK_BYTES: usize = 64 * 1024;
    const FILES_PER_PACK: usize =
        FAILURE_TEST_PACK_BYTES.div_ceil(FAILURE_TEST_FILE_BYTES + OVERHEAD as usize);

    /// Exercise each failure at the widths of a 1-, 2- and 4-core host.
    fn assert_backup_stops(distinct: usize, completed_packs: usize) -> anyhow::Result<()> {
        for cores in [1, 2, 4] {
            assert_backup_stops_at(distinct, Parallelism::for_cores(cores), completed_packs)
                .map_err(|e| e.context(format!("at {cores} cores")))?;
        }
        Ok(())
    }

    fn assert_backup_stops_at(
        distinct: usize,
        widths: Parallelism,
        completed_packs: usize,
    ) -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(FailingPacks {
            inner: LocalBackend::new(dir.path().to_str().unwrap()),
            packs_before_failure: AtomicUsize::new(usize::MAX),
            cancel_after_write: None,
            fail_index: false,
        });
        let config = ConfigOptions {
            set_chunker: Some(Chunker::FixedSize),
            set_chunk_size: Some(ByteSize::kib(16)),
            set_compression: Some(0),
            set_datapack_size: Some(ByteSize::kib(64)),
            set_datapack_growfactor: Some(0),
            set_datapack_size_limit: Some(ByteSize::kib(64)),
            ..ConfigOptions::default()
        };
        let repo = Repository::new(&RepositoryOptions::default(), backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &config)
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        backend
            .packs_before_failure
            .store(completed_packs, Ordering::SeqCst);

        let pulled = Arc::new(AtomicUsize::new(0));
        let (signal, wait) = mpsc::channel();
        let at_failure = Arc::new(AtomicUsize::new(0));
        let src = CountingSource {
            files: FAILURE_TEST_FILES,
            distinct,
            len: FAILURE_TEST_FILE_BYTES,
            pulled: pulled.clone(),
            wait_for_cancel: (distinct < FAILURE_TEST_FILES).then(|| Arc::new(Mutex::new(wait))),
        };
        let snap = SnapshotOptions::default().to_snapshot().unwrap();
        let opts = BackupOptions::default();
        let diagnostics = crate::diagnostics::Recorded::default();
        let err = crate::commands::backup::prepare_archive(
            &repo,
            &opts,
            None,
            Some(Arc::new(SignalCancellation {
                signal,
                pulled: pulled.clone(),
                at_failure: at_failure.clone(),
            })),
            widths,
        )?
        .run(&src, snap, &diagnostics)
        .0
        .unwrap_err();

        assert!(err.to_string().contains("pack write failed"), "{err}");
        let pulled = pulled.load(Ordering::SeqCst);
        assert!(
            diagnostics.source_errors().is_empty(),
            "source gate timed out"
        );
        // Count completed packs, the failed write, the writer queue and the pack
        // being assembled. Each input is one blob. Beyond the pack assembly there
        // are the readers and compressors with one blob each, three handoffs in the
        // data packer, and the two walk stages with their queues. Files waiting for
        // their ordered yield have handed on their blobs and are counted with those.
        assert!(pulled >= (completed_packs + 1) * FILES_PER_PACK);
        if distinct < FAILURE_TEST_FILES {
            // The callback runs before the stop flag is set. Snapshot the
            // pull count before the gate lets any duplicate proceed.
            let at_failure = at_failure.load(Ordering::SeqCst);
            assert!((distinct..=distinct + 1).contains(&at_failure));
        } else {
            let max_pulled = (completed_packs + 1 + PACK_WRITER_QUEUE + 1) * FILES_PER_PACK
                + widths.file_readers.get()
                + widths.data_compressors.get()
                + 3
                + 2 * (WALK_QUEUE + 1);
            assert!(max_pulled < FAILURE_TEST_FILES);
            assert!(
                pulled <= max_pulled,
                "{pulled} entries pulled, limit {max_pulled}"
            );
        }
        let snapshots = backend.inner.list_with_size(FileType::Snapshot).unwrap();
        assert_eq!(snapshots.len(), 0, "a snapshot was saved");

        let written: Vec<_> = backend
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(written.len(), completed_packs);

        assert_written_packs_indexed(&repo, written)
    }

    fn assert_written_packs_indexed(
        repo: &Repository<crate::IndexedIdsStatus>,
        mut written: Vec<Id>,
    ) -> anyhow::Result<()> {
        let mut indexed = Vec::new();
        for index in repo.dbe().stream_all::<IndexFile>()? {
            match index? {
                ListedFile::Read(_, index) => {
                    indexed.extend(index.packs.into_iter().map(|pack| *pack.id));
                }
                ListedFile::Unreadable(_, err) => return Err(err.into()),
            }
        }
        written.sort_unstable();
        indexed.sort_unstable();
        assert_eq!(indexed, written);
        Ok(())
    }

    /// A failed pack write stops the backup: the first full pack fails.
    #[test]
    fn a_failed_pack_write_stops_the_backup() -> anyhow::Result<()> {
        assert_backup_stops(FAILURE_TEST_FILES, 0)
    }

    /// The writer's failure stops the backup by itself: after the first full pack, the
    /// source only repeats data, so no later pack is submitted that could notice it.
    #[test]
    fn a_failed_last_pack_write_stops_the_backup() -> anyhow::Result<()> {
        assert_backup_stops(FILES_PER_PACK, 0)
    }

    #[test]
    fn a_failed_backup_indexes_its_completed_packs() -> anyhow::Result<()> {
        assert_backup_stops(FAILURE_TEST_FILES, 1)
    }

    fn assert_cancelled_after_write(kind: FileType) -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let cancellation = ArchiveCancellation::default();
        let backend = Arc::new(FailingPacks {
            inner: LocalBackend::new(dir.path().to_str().unwrap()),
            packs_before_failure: AtomicUsize::new(usize::MAX),
            cancel_after_write: Some((kind, cancellation.clone())),
            fail_index: false,
        });
        let repo = Repository::new(&RepositoryOptions::default(), backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let src = MisstatedSource(vec![(40, 40)]);
        let diagnostics = crate::diagnostics::Recorded::default();
        let err = repo
            .archive(
                &BackupOptions::default().cancellation(cancellation.clone()),
                None,
                &src,
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Stopped);
        assert!(cancellation.is_cancelled());
        assert_eq!(backend.list_with_size(FileType::Snapshot)?.len(), 0);

        let written: Vec<_> = backend
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_ne!(written.len(), 0);
        assert_written_packs_indexed(&repo, written)
    }

    #[test]
    fn cancelling_a_pack_write_preserves_its_index_entry() -> anyhow::Result<()> {
        assert_cancelled_after_write(FileType::Pack)
    }

    #[test]
    fn cancellation_during_index_save_prevents_snapshot_publication() -> anyhow::Result<()> {
        assert_cancelled_after_write(FileType::Index)
    }

    /// Stopped by its second pack write or from outside after the first one.
    #[test]
    fn a_stopped_backup_reports_that_its_index_was_not_saved() -> anyhow::Result<()> {
        for cancelled in [false, true] {
            let dir = hodd_test_fixture::TestDir::new()?;
            let cancellation = ArchiveCancellation::default();
            let backend = Arc::new(FailingPacks {
                inner: LocalBackend::new(dir.path()),
                packs_before_failure: AtomicUsize::new(1),
                cancel_after_write: cancelled.then(|| (FileType::Pack, cancellation.clone())),
                fail_index: true,
            });
            let err = Repository::new(&RepositoryOptions::default(), backend.clone())
                .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
                .to_indexed_ids()?
                .archive(
                    &BackupOptions::default().cancellation(cancellation),
                    None,
                    &MisstatedSource(vec![(40, 40)]),
                    SnapshotOptions::default().to_snapshot()?,
                    &crate::diagnostics::Recorded::default(),
                )
                .unwrap_err();
            let (kind, first) = if cancelled {
                (ErrorKind::Stopped, "The backup was cancelled.")
            } else {
                (ErrorKind::Backend, "pack write failed")
            };
            assert_eq!(err.kind(), kind);
            let report = err.display_log();
            assert!(report.contains(first), "{report}");
            assert!(report.contains("could not be saved either"), "{report}");
            assert!(report.contains("index write failed"), "{report}");
            assert_eq!(backend.list_with_size(FileType::Pack)?.len(), 1);
        }
        Ok(())
    }

    /// Files whose stat size is not the length their reader returns: each pair is
    /// (stat size, bytes).
    struct MisstatedSource(Vec<(u64, usize)>);

    impl ReadSource for MisstatedSource {
        type Open = Cursor<Vec<u8>>;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let files = self.0.clone();
            below_src(files.into_iter().enumerate().map(|(i, (stat, len))| {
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

    /// A backup saves its index once 50,000 blobs are pending and goes on with a new one. Stock
    /// restic reads both, and the one large directory that needs them.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn stock_restic_reads_a_large_tree_and_an_index_that_rolled_over() -> anyhow::Result<()> {
        use anyhow::Context;
        use serde_json::Value;

        const INDEX_BLOBS: usize = 50_000;
        // A pack holds at most 10,000 blobs, so the pack that fills the first index leaves
        // some to the next.
        const FILES: usize = INDEX_BLOBS + 10_500;

        let dir = hodd_test_fixture::TestDir::new()?;
        let path = dir.path().join("repo");
        let backend = Arc::new(LocalBackend::new(path.to_str().unwrap()));
        let source = CountingSource {
            files: FILES,
            distinct: FILES,
            len: size_of::<usize>(),
            pulled: Arc::default(),
            wait_for_cancel: None,
        };
        let diagnostics = crate::diagnostics::Recorded::default();
        let snapshot = Repository::new(&RepositoryOptions::default(), backend)
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?
            .archive(
                &BackupOptions::default(),
                None,
                &source,
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )?;
        assert_eq!(diagnostics.source_errors(), []);

        let password = dir.path().join("pw");
        std::fs::write(&password, "test")?;
        std::fs::create_dir(path.join("locks"))?;
        let restic = hodd_test_fixture::interop::Restic::new(path, password)?;
        let json = |args: &[&str]| -> anyhow::Result<Value> {
            Ok(serde_json::from_slice(&restic.run(args)?.stdout)?)
        };
        // Restic names the types in its commands as it does their directories.
        let (index_type, snapshot_type) = (FileType::Index.dirname(), FileType::Snapshot.dirname());
        let mut counts = Vec::new();
        let mut data = std::collections::HashSet::new();
        for id in String::from_utf8(restic.run(&["list", index_type])?.stdout)?.lines() {
            let index = json(&["cat", index_type, id])?;
            let mut count = 0;
            for pack in index["packs"].as_array().context("packs")? {
                for blob in pack["blobs"].as_array().context("blobs")? {
                    count += 1;
                    if blob["type"] == serde_json::json!(BlobType::Data) {
                        let id = blob["id"].as_str().context("blob id")?.to_owned();
                        assert!(data.insert(id), "listed twice: {blob}");
                    }
                }
            }
            counts.push(count);
        }
        counts.sort_unstable();
        assert_eq!(counts.len(), 2, "{counts:?}");
        assert!(counts[0] > 0 && counts[1] >= INDEX_BLOBS, "{counts:?}");
        assert_eq!(data.len(), FILES);

        let id = snapshot.id.to_hex();
        let tree = json(&["cat", "tree", &format!("{}:/src", id.as_str())])?;
        let nodes = tree["nodes"].as_array().context("nodes")?;
        assert_eq!(nodes.len(), FILES);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(node["name"], format!("f{i:05}"));
            // The blob of eight bytes that holds the file's number.
            let expected = crate::crypto::hasher::hash(&i.to_le_bytes());
            assert_eq!(node["content"], serde_json::json!([expected]), "{node}");
            assert!(data.remove(expected.to_hex().as_str()), "{node}");
        }
        _ = restic.run(&["check", "--read-data"])?;
        let repair = restic.run(&["repair", snapshot_type, "--dry-run", id.as_str()])?;
        let report = String::from_utf8(repair.stdout)?;
        assert!(
            report.contains("no snapshots would be modified"),
            "{report}"
        );
        Ok(())
    }

    /// A file node's size is the bytes read, not the stat size, whether the file shrank
    /// or grew after its stat, and each differing file is reported by its own path.
    #[test]
    fn a_file_node_records_the_bytes_read_as_its_size() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let repo = Repository::new(&RepositoryOptions::default(), backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let src = MisstatedSource(vec![(100, 40), (10, 70), (0, 5), (3, 3)]);
        let diagnostics = crate::diagnostics::Recorded::default();
        let snap = repo
            .archive(
                &BackupOptions::default(),
                None,
                &src,
                SnapshotOptions::default().to_snapshot().unwrap(),
                &diagnostics,
            )
            .unwrap();
        let mut changes = diagnostics.size_changes();
        changes.sort();
        assert_eq!(
            changes,
            [
                (PathBuf::from("/src/f0"), 100, 40),
                (PathBuf::from("/src/f1"), 10, 70),
                (PathBuf::from("/src/f2"), 0, 5),
            ]
        );
        assert_eq!(diagnostics.source_errors(), []);
        let repo = Repository::new(&RepositoryOptions::default(), backend)
            .open(&crate::Credentials::password("test"))
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        for (i, len) in [40, 70, 5, 3].into_iter().enumerate() {
            let node = repo
                .node_from_snapshot_and_path(&snap, &format!("src/f{i}"))
                .unwrap()?;
            assert_eq!(node.meta.size, len, "f{i}");
        }
        assert_eq!(snap.summary.unwrap().total_bytes_processed, 118);
        Ok(())
    }

    /// Chunks the index lists with a wrong length, or with two lengths, are not stored
    /// again, and each file that uses them is reported once.
    #[test]
    fn deduplicating_against_a_wrong_index_length_is_reported() -> anyhow::Result<()> {
        const CHUNK: usize = 16 * 1024;
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let config = ConfigOptions {
            set_chunker: Some(Chunker::FixedSize),
            set_chunk_size: Some(ByteSize::kib(16)),
            ..ConfigOptions::default()
        };
        let options = RepositoryOptions::default();
        let repo = Repository::new(&options, backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &config)?
            .to_indexed_ids()?;
        // Every byte is `x`: `f0` repeats one chunk, `f1` and `f2` are one chunk each.
        let src = MisstatedSource(vec![(2 * CHUNK as u64, 2 * CHUNK), (5, 5), (6, 6)]);
        let archive = |repo: &Repository<crate::IndexedIdsStatus>| {
            let diagnostics = crate::diagnostics::Recorded::default();
            let snap = repo.archive(
                &BackupOptions::default(),
                None,
                &src,
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )?;
            let mut found = std::mem::take(&mut *diagnostics.length_mismatches.lock().unwrap());
            found.sort_by(|a, b| a.0.cmp(&b.0));
            anyhow::Ok((snap, found))
        };
        let (first, found) = archive(&repo)?;
        assert_eq!(found, []);

        for listed in repo.dbe().stream_all::<IndexFile>()? {
            let ListedFile::Read(index_id, mut index) = listed? else {
                anyhow::bail!("expected a readable index");
            };
            for pack in &mut index.packs {
                let mut conflicting = Vec::new();
                for blob in pack.blobs.iter_mut().filter(|b| b.tpe == BlobType::Data) {
                    match blob.location.plaintext_length().unwrap().get() {
                        5 => {
                            let mut other = *blob;
                            other.location.uncompressed_length = std::num::NonZeroU32::new(9);
                            conflicting.push(other);
                        }
                        6 => {}
                        _ => blob.location.uncompressed_length = std::num::NonZeroU32::new(7),
                    }
                }
                pack.blobs.extend(conflicting);
            }
            _ = repo.dbe().save_file(&index)?;
            repo.dbe().remove(FileType::Index, &index_id)?;
        }

        let repo = Repository::new(&options, backend)
            .open(&crate::Credentials::password("test"))?
            .to_indexed_ids()?;
        let (second, found) = archive(&repo)?;
        let found: Vec<_> = found
            .iter()
            .map(|(path, m)| {
                let indexed = m.indexed.map(std::num::NonZeroU32::get);
                (path.as_path(), m.chunks, m.offset, m.length, indexed)
            })
            .collect();
        assert_eq!(
            found,
            [
                (Path::new("/src/f0"), 2, 0, CHUNK as u64, Some(7)),
                (Path::new("/src/f1"), 1, 0, 5, None),
            ]
        );
        assert_eq!(second.tree, first.tree);
        assert_eq!(second.summary.unwrap().data_blobs, 0);
        Ok(())
    }

    /// How a scripted file opens: with its bytes, failing to open, or failing its read.
    #[derive(Clone)]
    enum Opener {
        Bytes(Vec<u8>),
        FailOpen,
        FailRead,
    }

    struct FailingRead;

    impl std::io::Read for FailingRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("scripted read failure"))
        }
    }

    impl crate::ReadSourceOpen for Opener {
        type Reader = Box<dyn std::io::Read + Send>;

        fn open(self) -> RusticResult<Self::Reader> {
            match self {
                Self::Bytes(bytes) => Ok(Box::new(Cursor::new(bytes))),
                Self::FailOpen => Err(RusticError::new(
                    ErrorKind::InputOutput,
                    "scripted open failure",
                )),
                Self::FailRead => Ok(Box::new(FailingRead)),
            }
        }
    }

    /// Files under `/src`, `f0`, `f1` and so on, each opening as scripted (`None` for no
    /// reader at all); the stat size is 3.
    struct ScriptedSource(Vec<Option<Opener>>);

    impl ReadSource for ScriptedSource {
        type Open = Opener;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let files = self.0.clone();
            below_src(files.into_iter().enumerate().map(|(i, open)| {
                let meta = Metadata {
                    size: 3,
                    ..Metadata::default()
                };
                let name = OsString::from(format!("f{i}"));
                Ok(ReadSourceEntry {
                    path: PathBuf::from("/src").join(&name),
                    node: Node::new_node(&name, NodeType::File, meta),
                    open,
                })
            }))
        }
    }

    fn new_repo(
        dir: &hodd_test_fixture::TestDir,
    ) -> Repository<crate::repository::IndexedIdsStatus> {
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        Repository::new(&RepositoryOptions::default(), backend)
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap()
    }

    /// A file that cannot be opened or read is skipped, counted, and reported under its
    /// own path, not its directory's.
    #[test]
    fn a_skipped_file_is_reported_by_its_own_path() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let repo = new_repo(&dir);
        let src = ScriptedSource(vec![
            Some(Opener::Bytes(b"abc".to_vec())),
            Some(Opener::FailOpen),
            Some(Opener::FailRead),
        ]);
        let diagnostics = crate::diagnostics::Recorded::default();
        let snap = repo.archive(
            &BackupOptions::default(),
            None,
            &src,
            SnapshotOptions::default().to_snapshot()?,
            &diagnostics,
        )?;
        assert_eq!(snap.summary.as_ref().map(|s| s.error_count), Some(2));
        let mut errors = diagnostics.source_errors();
        errors.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(errors.len(), 2, "{errors:?}");
        for ((path, stage, message), name) in errors.iter().zip(["f1", "f2"]) {
            let file = PathBuf::from("/src").join(name);
            assert_eq!(*path, file);
            assert_eq!(*stage, SourceStage::Archival);
            assert!(message.contains(&file.display().to_string()), "{message}");
        }
        assert_eq!(diagnostics.size_changes(), []);
        Ok(())
    }

    /// A file entry without a reader breaks the walk contract and stops the backup, also
    /// when its parent node matches and nothing would be read.
    #[test]
    fn a_file_without_a_reader_stops_the_backup() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let repo = new_repo(&dir);
        let opts = BackupOptions::default();
        let diagnostics = crate::diagnostics::Recorded::default();
        let bytes = || Some(Opener::Bytes(b"abc".to_vec()));
        let err = repo
            .archive(
                &opts,
                None,
                &ScriptedSource(vec![bytes(), None]),
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Internal, "{err}");

        let parent = repo.archive(
            &opts,
            None,
            &ScriptedSource(vec![bytes(), bytes()]),
            SnapshotOptions::default().to_snapshot()?,
            &diagnostics,
        )?;
        let repo = Repository::new(
            &RepositoryOptions::default(),
            Arc::new(LocalBackend::new(dir.path().to_str().unwrap())),
        )
        .open(&crate::Credentials::password("test"))?
        .to_indexed_ids()?;
        let err = repo
            .archive(
                &opts,
                Some(&parent),
                &ScriptedSource(vec![bytes(), None]),
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Internal, "{err}");
        assert_eq!(diagnostics.source_errors(), []);
        Ok(())
    }

    /// A source that leaves out a directory stops the backup, before anything is stored in
    /// the wrong place.
    #[test]
    fn an_entry_without_its_directory_stops_the_backup() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let repo = new_repo(&dir);
        let source = GatedSource {
            paths: vec!["a.f", "missing/x.f"],
            gate: None,
            opened: Arc::default(),
        };
        let diagnostics = crate::diagnostics::Recorded::default();
        let err = repo
            .archive(
                &BackupOptions::default(),
                None,
                &source,
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Internal, "{err}");
        assert!(err.to_string().contains("without its directory"), "{err}");
        assert_eq!(repo.get_all_snapshots()?.snapshots.len(), 0);
        Ok(())
    }

    #[derive(Default)]
    struct Openers {
        live: usize,
        most: usize,
        panicked: bool,
    }

    type SharedOpeners = Arc<(Mutex<Openers>, std::sync::Condvar)>;

    /// The opener of an empty file, counted from when the walk gives it out until it is used or
    /// dropped.
    struct CountedOpener(SharedOpeners);

    impl CountedOpener {
        fn new(openers: &SharedOpeners) -> Self {
            let mut state = openers.0.lock().unwrap();
            state.live += 1;
            state.most = state.most.max(state.live);
            drop(state);
            openers.1.notify_all();
            Self(openers.clone())
        }
    }

    impl Drop for CountedOpener {
        fn drop(&mut self) {
            // Also while a failed assertion unwinds.
            let mut state = self
                .0
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.live -= 1;
        }
    }

    impl crate::ReadSourceOpen for CountedOpener {
        type Reader = std::io::Empty;

        /// Waits until the stages before the file readers are full or the walk has panicked, and
        /// then a moment for an entry too many.
        fn open(self) -> RusticResult<Self::Reader> {
            let (state, changed) = &*self.0;
            let full = |s: &mut Openers| s.most < crate::MAX_UNOPENED_ENTRIES && !s.panicked;
            let (state, timeout) = changed
                .wait_timeout_while(state.lock().unwrap(), Duration::from_secs(60), full)
                .unwrap();
            assert!(!timeout.timed_out(), "only {} entries waited", state.most);
            let more = |s: &mut Openers| s.most <= crate::MAX_UNOPENED_ENTRIES && !s.panicked;
            drop(changed.wait_timeout_while(state, Duration::from_millis(50), more));
            Ok(std::io::empty())
        }
    }

    /// Empty files in one directory. The walk panics instead of giving out the file `panic_at`.
    struct CountedSource {
        panic_at: Option<usize>,
        openers: SharedOpeners,
    }

    impl ReadSource for CountedSource {
        type Open = CountedOpener;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let (panic_at, openers) = (self.panic_at, self.openers.clone());
            let files = 2 * crate::MAX_UNOPENED_ENTRIES;
            below_src((0..files).map(move |i| {
                if Some(i) == panic_at {
                    openers.0.lock().unwrap().panicked = true;
                    openers.1.notify_all();
                    std::panic::panic_any(WALK_PANIC);
                }
                let name = OsString::from(format!("f{i:03}"));
                Ok(ReadSourceEntry {
                    path: SRC[0].join(&name),
                    node: Node::new_node(&name, NodeType::File, Metadata::default()),
                    open: Some(CountedOpener::new(&openers)),
                })
            }))
        }
    }

    const WALK_PANIC: &str = "scripted walk panic";

    fn archive_counted(source: &CountedSource) -> anyhow::Result<SnapshotFile> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let repo = new_repo(&dir);
        let diagnostics = crate::diagnostics::Recorded::default();
        let snap = crate::commands::backup::prepare_archive(
            &repo,
            &BackupOptions::default(),
            None,
            None,
            Parallelism::for_cores(4),
        )?
        .run(
            source,
            SnapshotOptions::default().to_snapshot()?,
            &diagnostics,
        )
        .0?;
        assert_eq!(diagnostics.source_errors(), []);
        Ok(snap)
    }

    /// The walk runs ahead of files that do not open up to the bound sources are told, and no
    /// further.
    #[test]
    fn the_walk_runs_ahead_of_the_readers_up_to_its_bound() -> anyhow::Result<()> {
        let source = CountedSource {
            panic_at: None,
            openers: Arc::default(),
        };
        let snap = archive_counted(&source)?;
        let files = 2 * crate::MAX_UNOPENED_ENTRIES as u64;
        assert_eq!(snap.summary.unwrap().total_files_processed, files);
        let state = source.openers.0.lock().unwrap();
        assert_eq!((state.most, state.live), (crate::MAX_UNOPENED_ENTRIES, 0));
        drop(state);
        Ok(())
    }

    /// A walk that panics with every later stage full of entries: the caller gets its panic, and
    /// no entry is left behind. No file opens before the panic, so the entries given out until
    /// then, one less than the bound, fill every place but the one in the walk's hand.
    #[test]
    fn a_walk_panic_reaches_the_caller_through_full_stages() {
        let source = CountedSource {
            panic_at: Some(crate::MAX_UNOPENED_ENTRIES - 1),
            openers: Arc::default(),
        };
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            archive_counted(&source).map(|_| ())
        }));
        let payload = caught.expect_err("the walk panic was lost");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&WALK_PANIC));
        assert_eq!(source.openers.0.lock().unwrap().live, 0);
    }

    /// Opens once as many long files are open as there are readers.
    struct LongOpener(Option<Arc<(Mutex<usize>, std::sync::Condvar)>>);

    impl crate::ReadSourceOpen for LongOpener {
        type Reader = std::io::Empty;

        fn open(self) -> RusticResult<Self::Reader> {
            if let Some(shared) = self.0 {
                let (open, changed) = &*shared;
                *open.lock().unwrap() += 1;
                changed.notify_all();
                let alone = changed
                    .wait_timeout_while(open.lock().unwrap(), Duration::from_secs(5), |n| *n < 3)
                    .unwrap()
                    .1
                    .timed_out();
                if alone {
                    return Err(RusticError::new(ErrorKind::Internal, "read alone"));
                }
            }
            Ok(std::io::empty())
        }
    }

    /// Three directories, each with a long file and short ones after it.
    struct LongFiles;

    impl ReadSource for LongFiles {
        type Open = LongOpener;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let shared = Arc::default();
            below_src((0..3).flat_map(move |dir| {
                let directory = SRC[0].join(format!("d{dir}"));
                let mut entries: Vec<_> = ReadSourceEntry::synthesised_directory(&directory)
                    .into_iter()
                    .map(Ok)
                    .collect();
                entries.extend((0..10).map(|i| {
                    let name = OsString::from(format!("f{i}"));
                    Ok(ReadSourceEntry {
                        path: directory.join(&name),
                        node: Node::new_node(&name, NodeType::File, Metadata::default()),
                        open: Some(LongOpener((i == 0).then(|| Arc::clone(&shared)))),
                    })
                }));
                entries
            }))
        }
    }

    /// The readers go past the directory markers and the short files behind a long file to the
    /// next long ones.
    #[test]
    fn long_files_in_their_own_directories_are_read_at_once() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let repo = new_repo(&dir);
        let diagnostics = crate::diagnostics::Recorded::default();
        let snap = crate::commands::backup::prepare_archive(
            &repo,
            &BackupOptions::default(),
            None,
            None,
            Parallelism::for_cores(4),
        )?
        .run(
            &LongFiles,
            SnapshotOptions::default().to_snapshot()?,
            &diagnostics,
        )
        .0?;
        assert_eq!(diagnostics.source_errors(), []);
        assert_eq!(snap.summary.unwrap().total_files_processed, 30);
        Ok(())
    }

    /// The files at these paths, each with the bytes `x`, under a listed directory where
    /// the path has one. Before the entry at `gate.0` the walk waits for `gate.1`.
    struct GatedSource {
        paths: Vec<&'static str>,
        gate: Option<(usize, Arc<Mutex<Receiver<()>>>)>,
        opened: Arc<AtomicUsize>,
    }

    impl ReadSource for GatedSource {
        type Open = Cursor<Vec<u8>>;
        type Iter =
            Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

        fn roots(&self) -> &[PathBuf] {
            &SRC[..]
        }

        fn entries(&self) -> Self::Iter {
            let gate = self.gate.clone();
            let opened = self.opened.clone();
            let paths = self.paths.clone();
            below_src(paths.into_iter().enumerate().map(move |(i, path)| {
                if let Some((at, gate)) = &gate
                    && *at == i
                    && gate
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .is_ok()
                {
                    _ = opened.fetch_add(1, Ordering::SeqCst);
                }
                let path = PathBuf::from("/src").join(path);
                let name = path.file_name().unwrap().to_owned();
                let file = path.extension().is_some();
                let (node_type, size) = if file {
                    (NodeType::File, 1)
                } else {
                    (NodeType::Dir, 0)
                };
                let meta = Metadata {
                    size,
                    ..Metadata::default()
                };
                Ok(ReadSourceEntry {
                    node: Node::new_node(&name, node_type, meta),
                    open: file.then(|| Cursor::new(b"x".to_vec())),
                    path,
                })
            }))
        }
    }

    /// Reports when the tree archiver gets the file `next.f`, with every earlier item applied.
    struct SignalNext(Mutex<Sender<()>>);

    impl Observer for SignalNext {
        fn tree_item(&self, item: &tree_archiver::TreeItem) {
            if let TreeType::Other((_, node, _)) = item
                && node.name == "next.f"
            {
                _ = self.0.lock().unwrap().send(());
            }
        }
    }

    /// The tag and the count say whether the snapshot references a tree nothing could
    /// repair, whatever tags the caller passed. The tree here is skipped at `a` because the
    /// index lists it, without room to keep its bytes, and only then found unreadable at
    /// the parent's `b`.
    #[test]
    fn the_unrepaired_tag_and_count_follow_the_archive() -> anyhow::Result<()> {
        use std::io::{Seek as _, Write as _};

        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let options = RepositoryOptions::default();
        let open = || {
            Repository::new(&options, backend.clone())
                .open(&crate::Credentials::password("test"))?
                .to_indexed_ids()
        };
        let opened = Arc::new(AtomicUsize::new(0));
        let source = |paths, gate| GatedSource {
            paths,
            gate,
            opened: opened.clone(),
        };
        let diagnostics = crate::diagnostics::Recorded::default();
        let mut tagged = SnapshotOptions::default().to_snapshot()?;
        _ = tagged.tags.0.insert(UNREPAIRED_TREES_TAG.to_owned());
        let parent = new_repo(&dir).archive(
            &BackupOptions::default(),
            None,
            &source(vec!["b", "b/x.f"], None),
            tagged,
            &diagnostics,
        )?;
        let repo = open()?;
        let saved = repo.get_snapshot(&parent.id)?;
        assert!(!saved.tags.contains(UNREPAIRED_TREES_TAG));
        assert_eq!(saved.summary.unwrap().unrepaired_trees, 0);

        let damaged = repo
            .node_from_snapshot_and_path(&parent, "src/b")??
            .subtree
            .unwrap();
        let copies = crate::index::ReadIndex::get_ids(
            repo.index(),
            BlobType::Tree,
            &crate::blob::BlobId::from(*damaged),
        );
        assert_eq!(copies.len(), 1);
        let pack = crate::backend::layout::RepoLayout::Local.file_path(
            dir.path(),
            FileType::Pack,
            &copies[0].pack,
        );
        let mut permissions = std::fs::metadata(&pack)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&pack, permissions)?;
        let mut pack = std::fs::OpenOptions::new().write(true).open(&pack)?;
        _ = pack.seek(std::io::SeekFrom::Start(copies[0].location.offset.into()))?;
        pack.write_all(&vec![0; copies[0].location.length as usize])?;
        drop(pack);

        // The repaired case comes last, since it leaves a readable copy behind.
        for (cores, last, unrepaired) in [(1, "b/y.f", 1), (4, "b/y.f", 1), (4, "b/x.f", 0)] {
            opened.store(0, Ordering::SeqCst);
            let repo = open()?;
            let (signal, wait) = mpsc::channel();
            let mut comparison = Parent::new(repo.dbe(), repo.index(), Some(parent.tree));
            assert_eq!(comparison.loaded_root(), Some(parent.tree));
            let mut archiver = Archiver::with_cancel(
                repo.dbe().clone(),
                repo.index(),
                repo.config(),
                &mut comparison,
                SnapshotOptions::default().to_snapshot()?,
                Instant::now(),
                Cancel::observed(Some(Arc::new(SignalNext(Mutex::new(signal))))),
                Parallelism::for_cores(cores),
            )?;
            archiver.tree_archiver.listed.limit = 0;
            // An unchanged `b` writes the tree again, which repairs `a` too.
            let paths = vec!["a", "a/x.f", "next.f", "b", last];
            let snap = archiver.archive(
                &source(paths, Some((3, Arc::new(Mutex::new(wait))))),
                &diagnostics,
            )?;
            assert_eq!(opened.load(Ordering::SeqCst), 1, "the gate timed out");
            assert_eq!(diagnostics.source_errors(), []);

            let repo = open()?;
            let saved = repo.get_snapshot(&snap.id)?;
            assert_eq!(saved.tags.contains(UNREPAIRED_TREES_TAG), unrepaired > 0);
            let summary = saved.summary.as_ref().unwrap();
            assert_eq!(summary.unrepaired_trees, unrepaired);
            assert_eq!(summary.parent_tree_read_failures, 1);
            assert_eq!(summary.error_count, 0);
            let node = repo.node_from_snapshot_and_path(&saved, "src/a")??;
            assert_eq!(node.subtree, Some(damaged));
            assert_eq!(repo.get_tree(&damaged).is_err(), unrepaired > 0);
        }
        Ok(())
    }

    /// A parent whose root tree cannot be read is not recorded as the parent, and the
    /// backup publishes a new snapshot and rewrites the root.
    #[test]
    fn a_parent_whose_root_cannot_be_read_is_not_the_parent() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let options = RepositoryOptions::default();
        let open = || {
            Repository::new(&options, backend.clone())
                .open(&crate::Credentials::password("test"))
                .unwrap()
                .to_indexed_ids()
                .unwrap()
        };
        let repo = Repository::new(&options, backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let source = || CountingSource {
            files: 2,
            distinct: 2,
            len: 1024,
            pulled: Arc::new(AtomicUsize::new(0)),
            wait_for_cancel: None,
        };
        let opts = BackupOptions::default();
        let first = repo
            .archive(
                &opts,
                None,
                &source(),
                SnapshotOptions::default().to_snapshot().unwrap(),
                &crate::diagnostics::Recorded::default(),
            )
            .unwrap();

        let repo = open();
        let root_blob = crate::blob::BlobId::from(*first.tree);
        let packs: Vec<_> =
            crate::index::ReadIndex::get_ids(repo.index(), BlobType::Tree, &root_blob)
                .into_iter()
                .map(|e| e.pack)
                .collect();
        assert_eq!(packs.len(), 1);
        std::fs::remove_file(crate::backend::layout::RepoLayout::Local.file_path(
            dir.path(),
            FileType::Pack,
            &packs[0],
        ))
        .unwrap();

        // A backup that fails says so too, and saves nothing that would repair the root.
        let (failed, outcome) = repo.prepare_archive(&opts, Some(&first))?.run(
            &ScriptedSource(vec![None]),
            SnapshotOptions::default().to_snapshot()?,
            &crate::diagnostics::Recorded::default(),
        );
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::Internal);
        assert_eq!(outcome.unreadable_root.unwrap().0, first.id);
        assert_eq!(outcome.tree_read_failures, 1);

        let prepared = repo.prepare_archive(&opts, Some(&first))?;
        let early = prepared.parent_outcome();
        assert_eq!(early.unreadable_root.unwrap().0, first.id);
        let (second, outcome) = prepared.run(
            &source(),
            SnapshotOptions::default().to_snapshot()?,
            &crate::diagnostics::Recorded::default(),
        );
        let second = second?;
        assert_eq!(outcome.unreadable_root.unwrap().0, first.id);
        assert_eq!(
            second.summary.as_ref().unwrap().parent_tree_read_failures,
            1
        );
        assert_eq!(second.tree, first.tree);
        assert_eq!(second.parent, None);
        assert_eq!(second.parents, []);
        assert_ne!(
            second.id,
            crate::repofile::snapshotfile::SnapshotId::default()
        );

        let repo = open();
        let saved = repo.get_snapshot(&second.id).unwrap();
        assert_eq!(saved.parent, None);
        // the root (holding `src`) was written again and reads
        assert_eq!(repo.get_tree(&first.tree).unwrap().nodes().len(), 1);
        Ok(())
    }
}
