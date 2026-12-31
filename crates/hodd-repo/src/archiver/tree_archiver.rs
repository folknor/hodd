use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use crate::ByteSize;
use bytes::Bytes;
use log::{debug, trace};

use crate::{
    archiver::{
        expected::ExpectedFiles,
        parent::{LiveReadFailures, ParentResult},
        tree::{TreeType, Unbalanced},
    },
    backend::{decrypt::DecryptWriteBackend, node::Node},
    blob::{
        BlobType,
        packer::{Cancel, PackSizer, Packer},
        tree::{Tree, TreeId},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{ReadGlobalIndex, indexer::SharedIndexer},
    repofile::{RepoConfig, snapshotfile::SnapshotSummary},
};

use crate::parallelism::budget::MAX_SKIPPED_TREE_BYTES;

/// A finished entry that is not a directory: the directory it is in, its node, the result of its
/// parent search, and the bytes of content it stands for.
pub(crate) type FinishedEntry = (PathBuf, Node, (ParentResult<()>, u64));

pub(crate) type TreeItem = TreeType<FinishedEntry, ParentResult<TreeId>>;

/// Assembles the snapshot's trees from the walk's tree markers and finished nodes, and
/// packs each tree the index does not already hold (or that this backup could not read
/// from any listed copy).
///
/// # Type Parameters
///
/// * `I` - The index to read from.
pub(crate) struct TreeArchiver<'a, I: ReadGlobalIndex> {
    /// The current tree.
    tree: Tree,
    /// The stack of trees.
    stack: Vec<(PathBuf, Node, ParentResult<TreeId>, Tree)>,
    /// The index to read from.
    index: &'a I,
    /// The packer to write to.
    tree_packer: Packer,
    /// The summary of the snapshot.
    summary: SnapshotSummary,
    /// Trees the parent could not read from any live copy.
    failures: LiveReadFailures,
    /// Ids written because they were in `failures`.
    rewritten: HashSet<TreeId>,
    /// Trees skipped because the index lists them, with rebuilt bytes where
    /// the retention budget allowed.
    ///
    /// Backup-sized state on purpose: one entry per distinct skipped tree, the
    /// same order as the tree entries the index already holds. No subset can be
    /// dropped early, since a tree can enter `failures` after its skip (another
    /// directory with the same content is archived first). Bounding it would
    /// mean spilling membership and repair bytes to disk, not forgetting them.
    skipped: HashMap<TreeId, Option<Bytes>>,
    skipped_bytes: usize,
    #[cfg(test)]
    pub(super) skipped_tree_budget: usize,
    /// Files the caller wants to know to be in the tree; none unless set after `new`.
    pub(super) expected: ExpectedFiles,
    /// The backup's stop signal, for its observer.
    cancel: Cancel,
}

impl<'a, I: ReadGlobalIndex> TreeArchiver<'a, I> {
    /// Creates a new `TreeArchiver`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    /// * `I` - The index to read from.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `index` - The index to read from.
    /// * `indexer` - The indexer to write to.
    /// * `config` - The config file.
    /// * `summary` - The summary of the snapshot.
    /// * `failures` - Trees the parent could not read from any live copy.
    /// * `cancel` - The backup's stop signal.
    /// * `compressors` - The tree packer's compression workers.
    ///
    /// # Errors
    ///
    /// * If a tree packer thread could not start.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new<BE: DecryptWriteBackend>(
        be: BE,
        index: &'a I,
        indexer: SharedIndexer<BE>,
        config: &RepoConfig,
        summary: SnapshotSummary,
        failures: LiveReadFailures,
        cancel: Cancel,
        compressors: NonZeroUsize,
    ) -> RusticResult<Self> {
        let pack_sizer = PackSizer::new(
            config.packs(BlobType::Tree),
            index.total_size(BlobType::Tree),
        );
        let tree_packer = Packer::try_new(
            be,
            BlobType::Tree,
            indexer,
            pack_sizer,
            cancel.clone(),
            compressors,
        )?;

        Ok(Self {
            tree: Tree::new(),
            stack: Vec::new(),
            index,
            tree_packer,
            summary,
            failures,
            rewritten: HashSet::new(),
            skipped: HashMap::new(),
            skipped_bytes: 0,
            #[cfg(test)]
            skipped_tree_budget: MAX_SKIPPED_TREE_BYTES,
            expected: ExpectedFiles::default(),
            cancel,
        })
    }

    /// Adds the given item to the tree.
    ///
    /// # Arguments
    ///
    /// * `item` - The item to add.
    ///
    /// # Errors
    ///
    /// * If the item closes a directory that is not open (an internal error).
    /// * Any error of finishing a tree; see `backup_tree`.
    pub(crate) fn add(&mut self, item: TreeItem) -> RusticResult<()> {
        if let Some(observer) = self.cancel.observer() {
            observer.tree_item(&item);
        }
        match item {
            TreeType::NewTree((path, node, parent)) => {
                trace!("entering {}", path.display());
                // save current tree to the stack and start with an empty tree
                let tree = std::mem::replace(&mut self.tree, Tree::new());
                self.stack.push((path, node, parent, tree));
            }
            TreeType::EndTree => {
                let (path, mut node, parent, tree) =
                    self.stack.pop().ok_or(Unbalanced::NotOpened)?;

                // save tree
                trace!("finishing {}", path.display());
                let id = self.backup_tree(&path, &parent)?;
                node.subtree = Some(id);

                // go back to parent dir
                self.tree = tree;
                self.tree.add(node);
            }
            TreeType::Other((path, node, (parent, size))) => {
                self.add_file(&path, node, &parent, size);
            }
        }
        Ok(())
    }

    /// Adds the given file to the tree.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the file.
    /// * `node` - The node of the file.
    /// * `parent` - The parent result of the file.
    fn add_file(&mut self, path: &Path, node: Node, parent: &ParentResult<()>, size: u64) {
        let filename = path.join(node.name());
        match parent {
            ParentResult::Matched(()) => {
                debug!("unchanged file: {}", filename.display());
                self.summary.files_unmodified += 1;
            }
            ParentResult::NotMatched => {
                debug!("changed   file: {}", filename.display());
                self.summary.files_changed += 1;
            }
            ParentResult::NotFound => {
                debug!("new       file: {}", filename.display());
                self.summary.files_new += 1;
            }
        }
        self.summary.total_files_processed += 1;
        self.summary.total_bytes_processed += size;
        self.expected.saw(path, &node);
        self.tree.add(node);
    }

    /// Sorts and serializes the current tree, counts it in the summary, and packs it
    /// unless the index already holds it (a listed tree is remembered for repair instead).
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the tree.
    /// * `parent` - The parent result of the tree.
    ///
    /// # Errors
    ///
    /// * If the tree holds two nodes with the same name (invalid input).
    /// * If the tree cannot be serialized (an internal error).
    /// * [`Cancel::stopped`] if the tree packer has stopped; the cause is in the [`Cancel`].
    ///
    /// # Returns
    ///
    /// The id of the tree.
    fn backup_tree(&mut self, path: &Path, parent: &ParentResult<TreeId>) -> RusticResult<TreeId> {
        sort_tree_nodes(&mut self.tree, path)?;
        let (chunk, id) = self.tree.serialize().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to serialize tree at `{path}`",
                err,
            )
            .attach_context("path", path.to_string_lossy())
            .ask_report()
        })?;
        let dirsize = chunk.len() as u64;
        let dirsize_bytes = ByteSize(dirsize).to_string();

        self.summary.total_dirs_processed += 1;
        self.summary.total_dirsize_processed += dirsize;
        match parent {
            // A matched directory node can reference a subtree the index does not hold
            // (the parent snapshot predates a lost index entry). Fall through to the
            // index check so the reconstructed tree is written if needed; returning
            // here would leave the new snapshot pointing at a missing blob.
            ParentResult::Matched(p_id) if id == *p_id => {
                debug!("unchanged tree: {}", path.display());
                self.summary.dirs_unmodified += 1;
            }
            ParentResult::NotFound => {
                debug!("new       tree: {} {dirsize_bytes}", path.display());
                self.summary.dirs_new += 1;
            }
            _ => {
                // "Matched" trees where the subtree id does not match or unmatched trees
                debug!("changed   tree: {} {dirsize_bytes}", path.display());
                self.summary.dirs_changed += 1;
            }
        }

        // The index listing a tree is not enough when this backup already
        // failed to read every listed copy of it: write it again, or the new
        // snapshot would reference the unreadable blob.
        if self.failures.contains(&id) {
            if self.rewritten.insert(id) {
                if let Some(Some(retained)) = self.skipped.remove(&id) {
                    self.skipped_bytes -= retained.len();
                }
                self.tree_packer
                    .add(chunk.into(), id.into())
                    .map_err(|_| Cancel::stopped())?;
            }
        } else if self.index.has_tree(&id) {
            let retained = self.skipped.entry(id).or_insert(None);
            #[cfg(test)]
            let budget = self.skipped_tree_budget;
            #[cfg(not(test))]
            let budget = MAX_SKIPPED_TREE_BYTES;
            if retained.is_none() && chunk.len() <= budget - self.skipped_bytes {
                self.skipped_bytes += chunk.len();
                *retained = Some(chunk.into_boxed_slice().into());
            }
        } else {
            self.tree_packer
                .add(chunk.into(), id.into())
                .map_err(|_| Cancel::stopped())?;
        }
        Ok(id)
    }

    /// Handle trees skipped because the index listed them, whose every live
    /// copy the parent failed to read only afterwards (another directory with
    /// the same content was archived first). Use the retained rebuilt bytes,
    /// or the exact bytes of a readable marked-pack copy.
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    ///
    /// # Returns
    ///
    /// The skipped ids left unrepaired: the tree still references them.
    fn repair_skipped_failures(&mut self) -> RusticResult<Vec<TreeId>> {
        let mut skipped = std::mem::take(&mut self.skipped);
        let mut unrepaired = Vec::new();
        for (id, marked) in self.failures.take() {
            let Some(rebuilt) = skipped.remove(&id) else {
                continue;
            };
            match rebuilt.or(marked) {
                Some(data) => {
                    self.tree_packer
                        .add(data, id.into())
                        .map_err(|_| Cancel::stopped())?;
                }
                None => unrepaired.push(id),
            }
        }
        Ok(unrepaired)
    }

    /// Finishes the root tree, writes repairs for skipped trees that later failed to
    /// read, and waits for the tree packer.
    ///
    /// # Arguments
    ///
    /// * `parent_tree` - The parent snapshot's root tree, if any.
    ///
    /// # Errors
    ///
    /// * If a directory is still open (an internal error).
    /// * Any error of finishing the root tree; see `backup_tree`.
    /// * [`Cancel::stopped`] if the tree packer has stopped; the cause is in the [`Cancel`].
    ///
    /// # Returns
    ///
    /// The id of the tree, the summary of the snapshot, and the tree ids the
    /// tree references although every live read of them failed during this
    /// backup and no replacement could be written.
    ///
    /// # Panics
    ///
    /// * If the tree packer's thread panicked (the panic is resumed).
    pub(crate) fn finalize(
        mut self,
        parent_tree: Option<TreeId>,
    ) -> RusticResult<(TreeId, SnapshotSummary, Vec<TreeId>)> {
        // The root tree would lack every directory still on the stack.
        if !self.stack.is_empty() {
            return Err(Unbalanced::LeftOpen.into());
        }
        let parent = parent_tree.map_or(ParentResult::NotFound, ParentResult::Matched);
        let id = self.backup_tree(&PathBuf::new(), &parent)?;
        let unrepaired = self.repair_skipped_failures()?;
        let stats = self.tree_packer.finalize()?;
        stats.apply(&mut self.summary, BlobType::Tree);
        self.summary.expected_files = self.expected.count();
        self.summary.expected_files_missing = self.expected.missing();

        Ok((id, self.summary, unrepaired))
    }
}

/// Restic requires strictly increasing decoded names in each tree.
fn sort_tree_nodes(tree: &mut Tree, path: &Path) -> RusticResult<()> {
    if tree
        .nodes
        .is_sorted_by(|a, b| a.name_bytes() < b.name_bytes())
    {
        return Ok(());
    }

    tree.nodes
        .sort_by_cached_key(|node| node.name_bytes().into_owned());
    if let Some(pair) = tree
        .nodes
        .windows(2)
        .find(|pair| pair[0].name_bytes() == pair[1].name_bytes())
    {
        return Err(RusticError::new(
            ErrorKind::InvalidInput,
            "Source directory `{path}` contains duplicate tree node name `{name}`.",
        )
        .attach_context("path", path.display().to_string())
        .attach_context("name", pair[0].name.as_str()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        ConfigOptions, Credentials, KeyOptions, Repository, RepositoryOptions,
        archiver::parent::Parent,
        backend::node::{Metadata, NodeType},
        backends::LocalBackend,
        index::ReadIndex,
        index::indexer::Indexer,
    };

    #[test]
    fn tree_order_uses_decoded_name_bytes() -> RusticResult<()> {
        let mut tree = Tree::new();
        for name in ["\u{1F600}", r"\xed\xa0\x80", "a", "A", r"\x20"] {
            tree.add(Node {
                name: name.into(),
                ..Node::default()
            });
        }
        sort_tree_nodes(&mut tree, Path::new("root"))?;
        let names: Vec<_> = tree.nodes.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, [r"\x20", "A", "a", r"\xed\xa0\x80", "\u{1F600}"]);

        tree.add(Node {
            name: " ".into(),
            ..Node::default()
        });
        assert!(sort_tree_nodes(&mut tree, Path::new("root")).is_err());
        Ok(())
    }

    /// A walk whose markers do not pair up never becomes a snapshot tree.
    #[test]
    fn an_unbalanced_walk_is_refused() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (_, repo) = test_repo(dir.path())?;
        for (markers, expected) in [
            (vec![false], Unbalanced::NotOpened),
            (vec![true, false, false], Unbalanced::NotOpened),
            (vec![true], Unbalanced::LeftOpen),
        ] {
            let be = repo.dbe().clone();
            let mut archiver = TreeArchiver::new(
                be.clone(),
                repo.index(),
                Indexer::new(be).into_shared(),
                repo.config(),
                SnapshotSummary::default(),
                LiveReadFailures::default(),
                Cancel::default(),
                NonZeroUsize::MIN,
            )?;
            let added = markers.iter().try_for_each(|open| {
                archiver.add(if *open {
                    let node = Node::new_node("a".as_ref(), NodeType::Dir, Metadata::default());
                    TreeType::NewTree((PathBuf::from("a"), node, ParentResult::NotFound))
                } else {
                    TreeType::EndTree
                })
            });
            let Err(err) = added.and_then(|()| archiver.finalize(None)) else {
                anyhow::bail!("accepted {markers:?}");
            };
            assert_eq!(err.kind(), ErrorKind::Internal);
            assert_eq!(
                err.to_string(),
                Box::<RusticError>::from(expected).to_string()
            );
        }
        Ok(())
    }

    /// A parent-matched tree whose blob the index lacks is written, not assumed present.
    #[test]
    fn unchanged_tree_missing_from_index_is_saved() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(dir.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let opts = RepositoryOptions::default();
        let creds = Credentials::password("test");
        let repo = Repository::new(&opts, backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;

        // Supply a matching parent id directly to drive the matched branch while the
        // (empty) index lacks that tree.
        let (_, root) = Tree::new().serialize().unwrap();
        assert!(!repo.index().has_tree(&root));

        let be = repo.dbe().clone();
        let indexer = Indexer::new(be.clone()).into_shared();
        let archiver = TreeArchiver::new(
            be,
            repo.index(),
            indexer.clone(),
            repo.config(),
            SnapshotSummary::default(),
            LiveReadFailures::default(),
            Cancel::default(),
            NonZeroUsize::MIN,
        )?;
        let (id, summary, _) = archiver.finalize(Some(root))?;
        indexer.finalize()?;
        assert_eq!(id, root);
        assert_eq!(summary.dirs_unmodified, 1);

        let repo = Repository::new(&opts, backend)
            .open(&creds)?
            .to_indexed_ids()?;
        assert!(repo.index().has_tree(&root));
        assert_eq!(repo.get_tree(&root)?.nodes().len(), 0);
        Ok(())
    }

    type TestRepo = Repository<crate::repository::status::IndexedIdsStatus>;

    fn test_repo(dir: &Path) -> RusticResult<(Arc<dyn crate::WriteBackend>, TestRepo)> {
        let backend = LocalBackend::new(dir.to_str().unwrap());
        let backend: Arc<dyn crate::WriteBackend> = Arc::new(backend);
        let repo = Repository::new(&RepositoryOptions::default(), backend.clone())
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        Ok((backend, repo))
    }

    fn reopen(backend: &Arc<dyn crate::WriteBackend>) -> RusticResult<TestRepo> {
        Repository::new(&RepositoryOptions::default(), backend.clone())
            .open(&Credentials::password("test"))?
            .to_indexed_ids()
    }

    /// Archive an empty root with the given parent and failures; returns its id.
    fn archive_root(
        repo: &TestRepo,
        parent: Option<TreeId>,
        failures: &LiveReadFailures,
    ) -> RusticResult<TreeId> {
        let be = repo.dbe().clone();
        let indexer = Indexer::new(be.clone()).into_shared();
        let archiver = TreeArchiver::new(
            be,
            repo.index(),
            indexer.clone(),
            repo.config(),
            SnapshotSummary::default(),
            failures.clone(),
            Cancel::default(),
            NonZeroUsize::MIN,
        )?;
        let (id, _, unrepaired) = archiver.finalize(parent)?;
        assert_eq!(unrepaired, []);
        indexer.finalize()?;
        Ok(id)
    }

    fn tree_ids_packs(repo: &TestRepo, id: &TreeId) -> Vec<crate::repofile::packfile::PackId> {
        repo.index()
            .get_ids(BlobType::Tree, &crate::blob::BlobId::from(**id))
            .into_iter()
            .map(|e| e.pack)
            .collect()
    }

    /// A parent tree the index lists but whose pack is gone is written again,
    /// and later reads fall back to the fresh copy.
    #[test]
    fn listed_but_unreadable_parent_tree_is_written_again() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (backend, repo) = test_repo(dir.path())?;
        let root = archive_root(&repo, None, &LiveReadFailures::default())?;

        let repo = reopen(&backend)?;
        let packs = tree_ids_packs(&repo, &root);
        assert_eq!(packs.len(), 1);
        std::fs::remove_file(crate::backend::layout::RepoLayout::Local.file_path(
            dir.path(),
            crate::FileType::Pack,
            &packs[0],
        ))?;

        // The parent cannot read the root, so the archiver gets no parent,
        // rebuilds the same id, and must not trust `has_tree`.
        let parent = Parent::new(repo.dbe(), repo.index(), Some(root));
        assert_eq!(parent.loaded_root(), None);
        assert!(parent.live_read_failures().contains(&root));
        let id = archive_root(&repo, parent.loaded_root(), &parent.live_read_failures())?;
        assert_eq!(id, root);

        let repo = reopen(&backend)?;
        assert_eq!(tree_ids_packs(&repo, &root).len(), 2);
        // Whichever copy the index tries first, the read succeeds.
        assert_eq!(repo.get_tree(&root)?.nodes().len(), 0);
        let parent = Parent::new(repo.dbe(), repo.index(), Some(root));
        assert_eq!(parent.loaded_root(), Some(root));
        assert!(!parent.live_read_failures().contains(&root));
        Ok(())
    }

    #[test]
    fn skipped_tree_failing_later_is_written_from_rebuilt_bytes() -> anyhow::Result<()> {
        assert_late_tree_repair(false)
    }

    #[test]
    fn skipped_tree_without_retained_bytes_is_written_from_marked_bytes() -> anyhow::Result<()> {
        assert_late_tree_repair(true)
    }

    fn write_single_node_tree(repo: &TestRepo, node: &Node) -> anyhow::Result<TreeId> {
        let be = repo.dbe().clone();
        let indexer = Indexer::new(be.clone()).into_shared();
        let mut original = TreeArchiver::new(
            be,
            repo.index(),
            indexer.clone(),
            repo.config(),
            SnapshotSummary::default(),
            LiveReadFailures::default(),
            Cancel::default(),
            NonZeroUsize::MIN,
        )?;
        original.add(TreeType::Other((
            PathBuf::new(),
            node.clone(),
            (ParentResult::NotFound, 0),
        )))?;
        let (id, _, unrepaired) = original.finalize(None)?;
        assert_eq!(unrepaired, []);
        indexer.finalize()?;
        Ok(id)
    }

    fn mark_tree_pack(repo: &TestRepo, blob_id: crate::blob::BlobId) -> anyhow::Result<()> {
        use crate::{
            FileType, WriteBackend,
            backend::decrypt::{DecryptReadBackend, ListedFile},
            repofile::indexfile::IndexFile,
        };

        for listed in repo.dbe().stream_all::<IndexFile>()? {
            let ListedFile::Read(index_id, mut index) = listed? else {
                anyhow::bail!("expected a readable fixture index");
            };
            if let Some(position) = index.packs.iter().position(|pack| {
                pack.blobs
                    .iter()
                    .any(|blob| blob.tpe == BlobType::Tree && blob.id == blob_id)
            }) {
                index.packs_to_delete.push(index.packs.remove(position));
                let _saved = repo.dbe().save_file(&index)?;
                repo.dbe().remove(FileType::Index, &index_id)?;
                return Ok(());
            }
        }
        anyhow::bail!("fixture tree has no pack to mark")
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one linear scenario shared by both repair sources"
    )]
    fn assert_late_tree_repair(use_marked: bool) -> anyhow::Result<()> {
        use std::ffi::OsStr;

        use crate::{
            BackendFile, FileType, WriteBackend, backend::decrypt::DecryptReadBackend, blob::BlobId,
        };

        let dir = hodd_test_fixture::TestDir::new()?;
        let (backend, repo) = test_repo(dir.path())?;
        let empty = archive_root(&repo, None, &LiveReadFailures::default())?;
        let file = Node::new_node(OsStr::new("child"), NodeType::File, Metadata::default());
        let mut tree = Tree::new();
        tree.add(file.clone());
        let (expected, tree_id) = tree.serialize()?;
        let blob_id = BlobId::from(*tree_id);
        assert_eq!(write_single_node_tree(&repo, &file)?, tree_id);
        if use_marked {
            mark_tree_pack(&repo, blob_id)?;
            // The fixture's original index view is empty. Write a second,
            // independently encrypted copy, which will be the sole live entry.
            assert_eq!(write_single_node_tree(&repo, &file)?, tree_id);
        }

        let baseline_name = OsStr::new("baseline");
        let mut baseline = Node::new_node(baseline_name, NodeType::Dir, Metadata::default());
        baseline.subtree = Some(tree_id);
        let parent_root = write_single_node_tree(&repo, &baseline)?;
        let repo = reopen(&backend)?;
        let copies = repo.index().get_ids(BlobType::Tree, &blob_id);
        assert_eq!(copies.len(), 1);
        let old = &copies[0];
        let mut parent = Parent::new(repo.dbe(), repo.index(), Some(parent_root));
        assert_eq!(parent.loaded_root(), Some(parent_root));
        let failures = parent.live_read_failures();
        let indexer = Indexer::new(repo.dbe().clone()).into_shared();
        let mut archiver = TreeArchiver::new(
            repo.dbe().clone(),
            repo.index(),
            indexer.clone(),
            repo.config(),
            SnapshotSummary::default(),
            failures.clone(),
            Cancel::default(),
            NonZeroUsize::MIN,
        )?;
        if use_marked {
            archiver.skipped_tree_budget = expected.len();
            archiver.add(TreeType::NewTree((
                PathBuf::from("budget"),
                Node::new_node(OsStr::new("budget"), NodeType::Dir, Metadata::default()),
                ParentResult::NotFound,
            )))?;
            archiver.add(TreeType::EndTree)?;
            assert!(archiver.skipped.get(&empty).unwrap().is_some());
        }
        let sub = PathBuf::from("sub");
        archiver.add(TreeType::NewTree((
            sub.clone(),
            Node::new_node(OsStr::new("sub"), NodeType::Dir, Metadata::default()),
            ParentResult::NotFound,
        )))?;
        archiver.add(TreeType::Other((sub, file, (ParentResult::NotFound, 0))))?;
        archiver.add(TreeType::EndTree)?;

        // Each case leaves exactly one repair source available. Both sources
        // must contain the same bytes because the tree id hashes its content.
        let retained = archiver.skipped.get(&tree_id).unwrap();
        assert_eq!(
            retained.as_deref(),
            (!use_marked).then_some(expected.as_slice())
        );
        repo.dbe().remove(FileType::Pack, &old.pack)?;
        // The parent only looks up this subtree after the archiver has skipped it.
        let found = parent.process::<()>(
            repo.dbe(),
            repo.index(),
            TreeType::NewTree((
                PathBuf::from(baseline_name),
                baseline,
                baseline_name.to_owned(),
            )),
            &crate::diagnostics::Recorded::default(),
        )?;
        assert!(match found {
            TreeType::NewTree((_, _, ParentResult::Matched(id))) => use_marked && id == tree_id,
            TreeType::NewTree((_, _, ParentResult::NotFound)) => !use_marked,
            _ => false,
        });
        assert!(failures.contains(&tree_id));
        // Another unsuccessful lookup must preserve any repair bytes already found.
        failures.record(tree_id, None);
        let (new_root, _, unrepaired) = archiver.finalize(None)?;
        assert_eq!(unrepaired, []);
        indexer.finalize()?;

        let repo = reopen(&backend)?;
        let copies = repo.index().get_ids(BlobType::Tree, &blob_id);
        assert_eq!(copies.len(), 2);
        let fresh = copies.iter().find(|entry| entry.pack != old.pack).unwrap();
        let repaired = repo.dbe().read_encrypted_partial(
            BackendFile::Pack(BlobType::Tree),
            &fresh.pack,
            fresh.location,
            &blob_id,
        )?;
        assert_eq!(repaired.as_ref(), expected.as_slice());
        let root = repo.get_tree(&new_root)?;
        let sub = root
            .nodes()
            .iter()
            .find(|node| &*node.name() == OsStr::new("sub"))
            .unwrap();
        assert_eq!(sub.subtree, Some(tree_id));
        Ok(())
    }
}
