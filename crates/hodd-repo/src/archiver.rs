pub(crate) mod file_archiver;
pub(crate) mod parent;
pub(crate) mod tree;
pub(crate) mod tree_archiver;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::scope;

use jiff::ZonedDateTime;
use log::warn;
use pariter::IteratorExt;

use crate::{
    Progress,
    archiver::{
        file_archiver::{FileArchiver, FileError},
        parent::Parent,
        tree::TreeIterator,
        tree_archiver::TreeArchiver,
    },
    backend::{ReadSource, ReadSourceEntry, decrypt::DecryptFullBackend},
    blob::{
        BlobType,
        packer::{Cancel, Cancelled},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{
        ReadGlobalIndex,
        indexer::{Indexer, SharedIndexer},
    },
    repofile::{configfile::ConfigFile, snapshotfile::SnapshotFile},
};

/// Report a source-file error, count it, and continue the backup.
fn report_source_error(p: &Progress, errors: &AtomicU64, during: &'static str, err: &RusticError) {
    _ = errors.fetch_add(1, Ordering::Relaxed);
    p.error(err.context_value("path"), during, &err.display_log());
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
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    /// * If converting the data length to u64 fails
    pub fn new(
        be: BE,
        index: &'a I,
        config: &ConfigFile,
        parent: Parent,
        mut snap: SnapshotFile,
    ) -> RusticResult<Self> {
        let indexer = Indexer::new(be.clone()).into_shared();
        let mut summary = snap.summary.take().unwrap_or_default();
        summary.backup_start = ZonedDateTime::now();

        let cancel = Cancel::default();
        let file_archiver =
            FileArchiver::new(be.clone(), index, indexer.clone(), config, cancel.clone())?;
        let tree_archiver = TreeArchiver::new(
            be.clone(),
            index,
            indexer.clone(),
            config,
            summary,
            parent.live_read_failures(),
            cancel.clone(),
        )?;

        Ok(Self {
            file_archiver,
            tree_archiver,
            parent,
            indexer,
            be,
            index,
            snap,
            cancel,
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
    /// * `index` - The index to read from.
    /// * `src` - The source to archive.
    /// * `backup_path` - The path to the backup.
    /// * `as_path` - The path to archive the backup as.
    /// * `skip_identical_parent` - skip saving of snapshot if tree is identical to parent tree.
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
    /// [`Cancel`]). Reads already under way finish, and a size scan (`no_scan = false`)
    /// runs to its end before the error is returned.
    pub fn archive<R>(
        self,
        src: &R,
        backup_path: &Path,
        as_path: Option<&PathBuf>,
        skip_identical_parent: bool,
        no_scan: bool,
        p: &Progress,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        let result = self.run(src, backup_path, as_path, skip_identical_parent, no_scan, p);
        // `self` is gone with every packer joined, so nothing records a cause any more.
        result.map_err(|err| cancel.take_cause().unwrap_or(err))
    }

    /// Reads the source and builds its trees; stops early once `self.cancel` is set.
    fn walk<R>(
        &mut self,
        src: &R,
        backup_path: &Path,
        as_path: Option<&PathBuf>,
        no_scan: bool,
        p: &Progress,
        error_count: &AtomicU64,
    ) -> Result<(), Cancelled>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let cancel = self.cancel.clone();
        scope(|s| -> Result<(), Cancelled> {
            // determine backup size in parallel to running backup
            let src_size_handle = s.spawn(|| {
                if !no_scan && !p.is_hidden() {
                    match src.size() {
                        Ok(Some(size)) => p.set_length(size),
                        Ok(None) => {}
                        Err(err) => warn!("error determining backup size: {}", err.display_log()),
                    }
                }
            });

            // no entry is read once the backup is stopped
            let mut entries = src.entries();
            let source_cancel = cancel.clone();
            let entries = std::iter::from_fn(move || {
                if source_cancel.is_set() {
                    None
                } else {
                    entries.next()
                }
            });
            // filter out errors and handle as_path
            let iter = entries.filter_map(|item| match item {
                Err(err) => {
                    report_source_error(p, error_count, "scan", &err);
                    None
                }
                Ok(ReadSourceEntry { path, node, open }) => {
                    let snapshot_path = if let Some(as_path) = as_path {
                        as_path
                            .clone()
                            .join(path.strip_prefix(backup_path).unwrap())
                    } else {
                        path
                    };
                    Some(if node.is_dir() {
                        (snapshot_path, node, open)
                    } else {
                        (
                            snapshot_path
                                .parent()
                                .expect("file path should have a parent!")
                                .to_path_buf(),
                            node,
                            open,
                        )
                    })
                }
            });
            // handle beginning and ending of trees
            let iter = TreeIterator::new(iter);

            // use parent snapshot; a directory closed that was never opened breaks the
            // walk's contract, so the backup stops rather than drop the entry
            let parent_cancel = cancel.clone();
            let (parent, be, index) = (&mut self.parent, &self.be, self.index);
            let walk = iter
                .map_while(move |item| {
                    parent.process(be, index, item).ok().or_else(|| {
                        parent_cancel.fail(RusticError::new(
                            ErrorKind::Internal,
                            "The backup walk closed a directory it had not opened.",
                        ));
                        None
                    })
                })
                // archive files in parallel
                .parallel_map_scoped(s, |item| self.file_archiver.process(item, p))
                .readahead_scoped(s)
                .filter_map(|item| match item {
                    Ok(item) => Some(item),
                    // not a property of the file: the cause is recorded in `cancel`
                    Err(FileError::Cancelled) => None,
                    Err(FileError::Source(err)) => {
                        report_source_error(p, error_count, "archival", &err);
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
                });

            src_size_handle
                .join()
                .expect("Scoped Size Handler thread should not panic!");

            walk
        })
    }

    /// [`Archiver::archive`], with every fatal error recorded in `self.cancel`.
    fn run<R>(
        mut self,
        src: &R,
        backup_path: &Path,
        as_path: Option<&PathBuf>,
        skip_identical_parent: bool,
        no_scan: bool,
        p: &Progress,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let error_count = AtomicU64::new(0);
        let cancel = self.cancel.clone();

        let walked = self.walk(src, backup_path, as_path, no_scan, p, &error_count);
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
        self.snap.tree = id;
        stopped()?;

        self.indexer
            .write()
            .unwrap()
            .finalize()
            .map_err(|err| cancel.record(err))?;
        // both packers are joined: a failure of either is recorded by now
        stopped()?;

        summary.finalize(&self.snap.time);
        self.snap.summary = Some(summary);

        // Only against a root that was read: a parent whose root failed compared
        // nothing, so an identical rebuilt root is still published.
        if !skip_identical_parent || Some(self.snap.tree) != self.parent.loaded_root() {
            let id = self
                .be
                .save_file(&self.snap)
                .map_err(|err| cancel.record(err))?;
            self.snap.id = id.into();
        }

        if !unrepaired.is_empty() {
            let sample: Vec<_> = unrepaired.iter().take(5).map(ToString::to_string).collect();
            warn!(
                "the backup's tree references {} tree(s) for which every live read failed \
                 during this backup and no replacement was written (e.g. {}); run a \
                 repository check",
                unrepaired.len(),
                sample.join(", ")
            );
        }

        p.finish();
        Ok(self.snap)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        io::Cursor,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize},
        },
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use bytesize::ByteSize;

    use super::*;
    use crate::{
        BackupOptions, BytesList, ConfigOptions, FileType, Id, KeyOptions, ReadBackend, Repository,
        RepositoryBackends, RepositoryOptions, SnapshotOptions, WriteBackend,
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

        fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
            self.inner.read_full(tpe, id)
        }

        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            cacheable: bool,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            self.inner.read_partial(tpe, id, cacheable, offset, length)
        }
    }

    impl WriteBackend for FailingPacks {
        fn create(&self) -> RusticResult<()> {
            self.inner.create()
        }

        fn write_bytes(
            &self,
            tpe: FileType,
            id: &Id,
            cacheable: bool,
            content: BytesList,
        ) -> RusticResult<()> {
            if tpe == FileType::Pack && self.fail.load(Ordering::SeqCst) {
                _ = self.failed.fetch_add(1, Ordering::SeqCst);
                return Err(RusticError::new(ErrorKind::Backend, "pack write failed"));
            }
            self.inner.write_bytes(tpe, id, cacheable, content)
        }

        fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
            self.inner.write_new(tpe, id, content)
        }

        fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
            self.inner.remove(tpe, id, cacheable)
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
        type Iter = Box<dyn Iterator<Item = RusticResult<ReadSourceEntry<Self::Open>>> + Send>;

        fn size(&self) -> RusticResult<Option<u64>> {
            Ok(None)
        }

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

    /// Runs a backup of `files` 16 KiB files, `distinct` of them distinct, into a
    /// repository with 1 MiB data packs whose pack writes all fail. Asserts it fails with
    /// the write error, read less than half the source and saved no snapshot.
    fn assert_backup_stops(files: usize, distinct: usize) {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(FailingPacks {
            inner: LocalBackend::new(dir.path().to_str().unwrap(), []).unwrap(),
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
        let repo = Repository::new(&RepositoryOptions::default().no_cache(true), &backends)
            .unwrap()
            .init("test", &KeyOptions::default(), &config)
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
        let opts = BackupOptions::default().no_scan(true);
        let err = repo
            .archive(&opts, None, &src, snap, &[PathBuf::from("/src")])
            .unwrap_err();

        assert!(err.to_string().contains("pack write failed"), "{err}");
        let pulled = pulled.load(Ordering::SeqCst);
        assert!(pulled < files / 2, "{pulled} of {files} entries were read");
        let snapshots = backend.inner.list_with_size(FileType::Snapshot).unwrap();
        assert_eq!(snapshots.len(), 0, "a snapshot was saved");
    }

    /// A failed pack write stops the backup: 64 MiB of distinct data, the first pack fails.
    #[test]
    fn a_failed_pack_write_stops_the_backup() {
        assert_backup_stops(4096, 4096);
    }

    /// The writer's failure stops the backup by itself: after the first full pack, the
    /// source only repeats data, so no later pack is submitted that could notice it.
    #[test]
    fn a_failed_last_pack_write_stops_the_backup() {
        // 400 distinct files fill a 1 MiB pack even though the generated data compresses
        assert_backup_stops(4096, 400);
    }

    /// A parent whose root tree cannot be read is not recorded as the parent, and an
    /// unchanged source that rebuilds the same root is still published (with the root
    /// written again) under `skip_if_unchanged`: nothing was compared against it.
    #[test]
    fn a_parent_whose_root_cannot_be_read_is_not_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let backends = RepositoryBackends::new(Arc::new(
            LocalBackend::new(dir.path().to_str().unwrap(), []).unwrap(),
        ));
        let options = RepositoryOptions::default().no_cache(true);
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
            .init("test", &KeyOptions::default(), &ConfigOptions::default())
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
        let opts = BackupOptions::default().no_scan(true);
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
        let second = repo
            .archive(
                &opts,
                Some(&first),
                &source(),
                SnapshotOptions::default().to_snapshot().unwrap(),
                &paths,
            )
            .unwrap();
        assert_eq!(second.tree, first.tree);
        assert_eq!(second.parent, None);
        assert_eq!(second.parents, []);
        // saved, not skipped (a skipped snapshot keeps the null id)
        assert_ne!(
            second.id,
            crate::repofile::snapshotfile::SnapshotId::default()
        );

        let repo = open();
        let saved = repo.get_snapshot(&second.id).unwrap();
        assert_eq!(saved.parent, None);
        // the root (holding `src`) was written again and reads
        assert_eq!(repo.get_tree(&first.tree).unwrap().nodes.len(), 1);
    }
}
