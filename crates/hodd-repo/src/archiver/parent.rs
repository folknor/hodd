use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;

use log::debug;

use crate::{
    archiver::tree::{TreeType, Unbalanced},
    backend::{decrypt::DecryptReadBackend, node::Node},
    blob::{
        DataId,
        tree::{LiveRead, StoredTree, TreeId},
    },
    diagnostics::BackupDiagnostics,
    error::{RusticError, RusticResult},
    index::ReadGlobalIndex,
};

/// An entry that is not a directory, with the result of its parent search: the directory it is
/// in, its node, and what opens it if its content is to be read.
pub(crate) type EntryWithParent<O> = (PathBuf, Node, (Option<O>, ParentResult<()>));

/// A walk item with the result of its parent search.
pub(crate) type ItemWithParent<O> = TreeType<EntryWithParent<O>, ParentResult<TreeId>>;

/// What a backup could not use of its parent, counted as it happens. A clone reads the same
/// counts, so a caller can report them while the archive runs.
#[derive(Clone, Debug, Default)]
pub struct ParentCounts(Arc<(AtomicU64, AtomicU64)>);

impl ParentCounts {
    /// As in [`SnapshotSummary::parent_tree_read_failures`], an unreadable root included.
    ///
    /// [`SnapshotSummary::parent_tree_read_failures`]: crate::repofile::SnapshotSummary::parent_tree_read_failures
    #[must_use]
    pub fn tree_read_failures(&self) -> u64 {
        self.0.0.load(Ordering::Relaxed)
    }

    /// As in [`SnapshotSummary::parent_nodes_rejected`].
    ///
    /// [`SnapshotSummary::parent_nodes_rejected`]: crate::repofile::SnapshotSummary::parent_nodes_rejected
    #[must_use]
    pub fn nodes_rejected(&self) -> u64 {
        self.0.1.load(Ordering::Relaxed)
    }

    fn tree_loaded(&self, degraded: bool) {
        _ = self.0.0.fetch_add(degraded.into(), Ordering::Relaxed);
    }

    fn reject_nodes(&self, nodes: usize) {
        let nodes = u64::try_from(nodes).unwrap_or(u64::MAX);
        _ = self.0.1.fetch_add(nodes, Ordering::Relaxed);
    }
}

/// The `Parent` follows the walk through the parent snapshot's trees and matches each
/// entry against the parent's node of the same name.
#[derive(Debug)]
pub struct Parent {
    /// The id of the parent's root tree, if it was read.
    root: Option<TreeId>,
    /// The current parent directory.
    current: Option<StoredTree>,
    /// The frames of the enclosing directories, one per directory entered.
    stack: Vec<Option<StoredTree>>,
    /// Parent trees no live copy of which could be read.
    failures: LiveReadFailures,
    /// Why the requested snapshot's root could not supply a baseline.
    pub(crate) root_error: Option<String>,
    /// Lookups that could not use a readable, decoded live tree, and entries that could not
    /// be used: those rejected in each loaded tree, and matched ones that could not supply
    /// reusable data.
    pub(crate) counts: ParentCounts,
}

/// Tree ids the live index lists but whose every listed copy failed to read
/// during this backup, with the exact bytes of a marked-pack copy if one read.
///
/// `has_tree` cannot be trusted for these ids: skipping the write would make
/// the new snapshot reference an unreadable blob again. The tree archiver
/// writes every such id it emits, and at the end writes the marked bytes of
/// any it did not.
///
/// The marked bytes are kept whole and uncapped: they exist only for trees
/// whose every live copy failed (a damaged repository or a failing store),
/// bounded by the parent's tree count, and dropping them would turn a
/// possible repair into an unrepaired tree.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveReadFailures(Arc<Mutex<HashMap<TreeId, Option<Bytes>>>>);

impl LiveReadFailures {
    /// Each critical section is a single map operation, so a guard poisoned by a
    /// panicking holder still holds a consistent map: recover it.
    fn map(&self) -> MutexGuard<'_, HashMap<TreeId, Option<Bytes>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn record(&self, id: TreeId, marked: Option<Bytes>) {
        // Marked bytes once read stay for the run: a later lookup that reads
        // nothing must not discard what an earlier skip needs for repair.
        let mut map = self.map();
        let slot = map.entry(id).or_default();
        if slot.is_none() {
            *slot = marked;
        }
        drop(map);
    }

    /// Whether every live copy of `id` failed to read.
    pub(crate) fn contains(&self, id: &TreeId) -> bool {
        self.map().contains_key(id)
    }

    /// Take every recorded failure.
    pub(crate) fn take(&self) -> HashMap<TreeId, Option<Bytes>> {
        std::mem::take(&mut *self.map())
    }
}

/// Load a parent tree, keeping live-copy failures available for pack repair.
/// A readable marked copy can supply a baseline even when the live read fails.
fn load_parent_tree(
    be: &impl DecryptReadBackend,
    index: &impl ReadGlobalIndex,
    failures: &LiveReadFailures,
    tree_id: TreeId,
) -> (RusticResult<StoredTree>, bool) {
    let (tree, live) = StoredTree::parent_from_backend(be, index, tree_id);
    let degraded = tree.is_err() || !matches!(&live, LiveRead::Ok);
    if let LiveRead::Failed { marked } = live {
        failures.record(tree_id, marked);
    }
    if let Ok(tree) = &tree
        && let Some(first) = tree.rejected().first()
    {
        debug!(
            "parent tree {} has {} unusable entries, one of them: {}",
            tree_id.to_hex().as_str(),
            tree.rejected().len(),
            first.reason()
        );
    }
    (tree, degraded)
}

/// Whether loading a tree failed on its content, after a copy was read and passed its id
/// check. Reading a blob parses no JSON, so only the decoding fails with a JSON error.
fn is_undecodable(err: &RusticError) -> bool {
    std::error::Error::source(err).is_some_and(<dyn std::error::Error>::is::<serde_json::Error>)
}

/// The content of a parent's file node, if a new snapshot can take it over: the
/// index holds every blob and their lengths add up to the node's size. Anything
/// else would be copied from snapshot to snapshot for as long as the source file
/// does not change. That includes an absent list, which stock restic's check reports;
/// hodd writes an empty one for an empty file.
///
/// The index is taken at its word. Reading every reused blob would turn an
/// incremental backup into a repository data check. Where the index itself is wrong
/// about a length, the sum is off, so the file is read again and the refusal counted by
/// every backup until the index is repaired. Wrong lengths that cancel out are not seen.
fn reusable_content<'n>(node: &'n Node, index: &impl ReadGlobalIndex) -> Option<&'n [DataId]> {
    let ids = node.content.as_deref()?;
    let total = ids.iter().try_fold(0u64, |sum, id| {
        sum.checked_add(index.data_len(id)?.get().into())
    })?;
    (total == node.meta.size).then_some(ids)
}

/// The result of a parent search.
///
/// # Type Parameters
///
/// * `T` - The type of the matched parent.
#[derive(Clone, Debug)]
pub(crate) enum ParentResult<T> {
    /// The parent was found and matches.
    Matched(T),
    /// The parent was not found.
    NotFound,
    /// The parent was found but doesn't match.
    NotMatched,
}

impl<T> ParentResult<T> {
    /// Maps a `ParentResult<T>` to a `ParentResult<R>` by applying a function to a contained value.
    ///
    /// # Type Parameters
    ///
    /// * `R` - The type of the returned `ParentResult`.
    ///
    /// # Arguments
    ///
    /// * `f` - The function to apply.
    ///
    /// # Returns
    ///
    /// A `ParentResult<R>` with the result of the function for each `ParentResult<T>`.
    fn map<R>(self, f: impl FnOnce(T) -> R) -> ParentResult<R> {
        match self {
            Self::Matched(t) => ParentResult::Matched(f(t)),
            Self::NotFound => ParentResult::NotFound,
            Self::NotMatched => ParentResult::NotMatched,
        }
    }
}

impl Parent {
    /// Creates the parent of a backup from the root tree of its parent snapshot, if any.
    ///
    /// A root that cannot be read leaves the backup without a parent
    /// ([`Parent::loaded_root`] is `None`); a failed live read of it is still recorded
    /// in the [`LiveReadFailures`], so the tree archiver rewrites that tree if the
    /// backup produces it again.
    pub(crate) fn new(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        root: Option<TreeId>,
    ) -> Self {
        let failures = LiveReadFailures::default();
        let mut root_error = None;
        let counts = ParentCounts::default();
        let loaded = root.and_then(|id| {
            let (tree, degraded) = load_parent_tree(be, index, &failures, id);
            counts.tree_loaded(degraded);
            match tree {
                Ok(tree) => {
                    counts.reject_nodes(tree.rejected().len());
                    Some((id, tree))
                }
                Err(err) => {
                    root_error = Some(err.display_log());
                    None
                }
            }
        });
        let (root, current) = loaded.unzip();
        Self {
            root,
            current,
            stack: Vec::new(),
            failures,
            root_error,
            counts,
        }
    }

    /// The trees this parent could not read from any live copy, shared with
    /// the tree archiver so it writes them again.
    pub(crate) fn live_read_failures(&self) -> LiveReadFailures {
        self.failures.clone()
    }

    /// The id of the parent's root tree, if it was read: the baseline this backup
    /// compares against. `None` without a parent or when its root could not be read.
    pub(crate) const fn loaded_root(&self) -> Option<TreeId> {
        self.root
    }

    /// The node named `name` in the current parent directory, if any.
    fn p_node(&self, name: &OsStr) -> Option<&Node> {
        self.current.as_ref()?.get(name)
    }

    /// Whether the parent node named `name` matches `node` (type, size, mtime,
    /// device id, ctime, and inode unless either side records inode 0).
    /// Both timestamp comparisons require equal values or absence on both sides.
    /// A one-sided gap forces a reread. Matching two missing timestamps allows
    /// incremental backups when the source consistently cannot supply one.
    ///
    /// The device id (volume serial on Windows, `st_dev` on Unix) is compared by
    /// plain equality, zero included: the same path can resolve to another volume
    /// whose file ids, sizes and timestamps coincide, and a differing id forces a
    /// read. A filesystem that reports a new id for the same volume (Linux `st_dev`
    /// after a reboot) only costs a reread. Unlike inode, zero is no wildcard:
    /// hodd always records the id, so a zero on one side is a gap, not a match.
    fn is_parent(&self, node: &Node, name: &OsStr) -> ParentResult<&Node> {
        let Some(p_node) = self.p_node(name) else {
            return ParentResult::NotFound;
        };
        let p_meta = &p_node.meta;
        let meta = &node.meta;
        let match_ctime = p_meta.ctime == meta.ctime;
        let match_inode = p_meta.inode == 0 || meta.inode == 0 || p_meta.inode == meta.inode;
        if p_node.node_type == node.node_type
            && p_meta.size == meta.size
            && p_meta.mtime == meta.mtime
            && p_meta.device_id == meta.device_id
            && match_ctime
            && match_inode
        {
            ParentResult::Matched(p_node)
        } else {
            ParentResult::NotMatched
        }
    }

    /// Enter the parent directory even when its metadata changed, so its
    /// unchanged files can still match. A type change has no subtree to follow.
    /// Push one frame per directory, including when no usable tree was found.
    fn set_dir(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        name: &OsStr,
        path: &Path,
        diagnostics: &dyn BackupDiagnostics,
    ) -> Option<TreeId> {
        let mut loaded = None;
        if let Some(node) = self.p_node(name).filter(|node| node.is_dir()) {
            if let Some(id) = node.subtree {
                let (tree, degraded) = load_parent_tree(be, index, &self.failures, id);
                self.counts.tree_loaded(degraded);
                match tree {
                    Ok(tree) => {
                        if degraded {
                            debug!(
                                "using a marked copy of parent tree {} at {}",
                                id.to_hex().as_str(),
                                path.display()
                            );
                        }
                        self.counts.reject_nodes(tree.rejected().len());
                        loaded = Some((id, tree));
                    }
                    Err(err) if is_undecodable(&err) => {
                        diagnostics.parent_tree_undecodable(path, id, &err.display_log());
                    }
                    Err(err) => debug!(
                        "could not load parent tree {} at {}: {:?}",
                        id.to_hex().as_str(),
                        path.display(),
                        err.kind()
                    ),
                }
            } else {
                self.counts.reject_nodes(1);
                debug!("parent directory {} has no subtree", path.display());
            }
        }
        let (id, current) = loaded.unzip();
        let old = std::mem::replace(&mut self.current, current);
        self.stack.push(old);
        id
    }

    /// Leaves the current directory, back to the frame `set_dir` saved.
    ///
    /// # Errors
    ///
    /// * If no directory was entered (the stack is empty).
    fn finish_dir(&mut self) -> RusticResult<()> {
        self.current = self.stack.pop().ok_or(Unbalanced::NotOpened)?;
        Ok(())
    }

    /// Pairs a walk item with its parent: the matched parent subtree for a directory,
    /// whether a file matched (taking the parent's content if [`reusable_content`] allows it).
    /// A file with reused content loses its opener here: on Windows that holds a handle of
    /// the file's directory, which should not wait for a file reader.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    /// * `O` - The type that opens a file.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `item` - The item to process.
    /// * `diagnostics` - Receives a parent tree that was read but does not decode.
    ///
    /// # Errors
    ///
    /// * If the item closes a directory that is not open.
    pub(crate) fn process<O>(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        item: TreeType<(PathBuf, Node, Option<O>), OsString>,
        diagnostics: &dyn BackupDiagnostics,
    ) -> RusticResult<ItemWithParent<O>> {
        let result = match item {
            TreeType::NewTree((path, node, tree)) => {
                let matched = self.is_parent(&node, &tree).map(|_| ());
                let subtree = self.set_dir(be, index, &tree, &path, diagnostics);
                let parent_result = match matched {
                    ParentResult::Matched(()) => {
                        subtree.map_or(ParentResult::NotFound, ParentResult::Matched)
                    }
                    ParentResult::NotFound => ParentResult::NotFound,
                    ParentResult::NotMatched => ParentResult::NotMatched,
                };
                TreeType::NewTree((path, node, parent_result))
            }
            TreeType::EndTree => {
                self.finish_dir()?;
                TreeType::EndTree
            }
            TreeType::Other((path, mut node, mut open)) => {
                let parent = self.is_parent(&node, &node.name());
                let parent = match parent {
                    // Only a file has anything to take over.
                    ParentResult::Matched(p_node) if p_node.is_file() => {
                        if let Some(content) = reusable_content(p_node, index) {
                            node.content = Some(content.to_vec());
                            open = None;
                            ParentResult::Matched(())
                        } else {
                            self.counts.reject_nodes(1);
                            debug!(
                                "parent file {} has unusable content references; re-reading file",
                                // `path` is the file's directory: the walk carries files
                                // under the directory they belong to.
                                path.join(node.name()).display()
                            );
                            ParentResult::NotFound
                        }
                    }
                    parent_result => parent_result.map(|_| ()),
                };
                TreeType::Other((path, node, (open, parent)))
            }
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{
        backend::node::{Metadata, NodeType},
        blob::{BlobId, BlobType, tree::Tree},
        index::{GlobalIndex, ReadIndex, binarysorted::IndexCollector},
        repofile::indexfile::IndexPack,
    };

    /// The content list must be there and add up to the size, occurrence by occurrence.
    #[test]
    fn content_is_reused_only_if_it_adds_up_to_the_size() -> anyhow::Result<()> {
        let hex = |c: char| c.to_string().repeat(64);
        // Stored lengths carry 32 bytes of encryption overhead: `a` holds 10, `b` 5.
        let pack: IndexPack = serde_json::from_value(serde_json::json!({
            "id": hex('1'),
            "blobs": [
                { "id": hex('a'), "type": BlobType::Data, "offset": 0, "length": 42 },
                { "id": hex('b'), "type": BlobType::Data, "offset": 42, "length": 37 },
            ],
        }))?;
        let mut collector = IndexCollector::new();
        collector.extend([pack]);
        let index = GlobalIndex::new_from_index(collector.into_index());
        let blob: BlobId = hex('a').parse()?;
        assert!(index.has(BlobType::Data, &blob));

        for (size, content, reusable) in [
            (0, None, false),
            (0, Some(""), true),
            (0, Some("a"), false),
            (15, Some("ab"), true),
            (25, Some("aba"), true),
            (15, Some("a"), false),
            (14, Some("ab"), false),
            (10, Some(""), false),
            (10, None, false),
            (10, Some("ac"), false),
        ] {
            let mut node = file_with_inode(1);
            node.meta.size = size;
            node.content = content
                .map(|ids| ids.chars().map(|c| hex(c).parse()).collect())
                .transpose()?;
            assert_eq!(
                reusable_content(&node, &index).is_some(),
                reusable,
                "{size} {content:?}"
            );
        }
        Ok(())
    }

    fn file_with_inode(inode: u64) -> Node {
        let meta = Metadata {
            inode,
            ..Metadata::default()
        };
        Node::new_node(OsStr::new("file"), NodeType::File, meta)
    }

    #[test]
    fn is_parent_compares_inodes() {
        let parent = parent_over(Tree {
            nodes: vec![file_with_inode(1)],
        });
        for (inode, expected_match) in [(0, true), (1, true), (2, false)] {
            let result = parent.is_parent(&file_with_inode(inode), OsStr::new("file"));
            assert_eq!(
                matches!(result, ParentResult::Matched(_)),
                expected_match,
                "{inode}"
            );
        }
    }

    #[test]
    fn is_parent_compares_ctime() -> anyhow::Result<()> {
        let mut previous = file_with_inode(1);
        previous.meta.ctime = Some(jiff::Timestamp::UNIX_EPOCH);
        let mut current = previous.clone();
        current.meta.ctime = Some(jiff::Timestamp::from_second(1)?);
        let parent = parent_over(Tree {
            nodes: vec![previous],
        });

        assert!(matches!(
            parent.is_parent(&current, OsStr::new("file")),
            ParentResult::NotMatched
        ));
        Ok(())
    }

    #[test]
    fn is_parent_checks_timestamp_presence() {
        let epoch = Some(jiff::Timestamp::UNIX_EPOCH);
        let cases = [
            (None, None, true),
            (None, epoch, false),
            (epoch, None, false),
        ];
        for (previous_time, current_time, expected_match) in cases {
            for is_ctime in [false, true] {
                let mut previous = file_with_inode(1);
                let mut current = previous.clone();
                if is_ctime {
                    previous.meta.ctime = previous_time;
                    current.meta.ctime = current_time;
                } else {
                    previous.meta.mtime = previous_time;
                    current.meta.mtime = current_time;
                }
                let parent = parent_over(Tree {
                    nodes: vec![previous],
                });

                let result = parent.is_parent(&current, OsStr::new("file"));

                assert_eq!(
                    matches!(result, ParentResult::Matched(_)),
                    expected_match,
                    "{previous_time:?}, {current_time:?}, {is_ctime}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::unnecessary_wraps)]
    fn is_parent_compares_device_ids() -> anyhow::Result<()> {
        let cases = [(7, true), (8, false)];
        for (device_id, expected_match) in cases {
            let mut previous = file_with_inode(1);
            previous.meta.device_id = 7;
            let mut current = previous.clone();
            current.meta.device_id = device_id;
            let parent = parent_over(Tree {
                nodes: vec![previous],
            });

            let result = parent.is_parent(&current, OsStr::new("file"));
            assert_eq!(
                matches!(result, ParentResult::Matched(_)),
                expected_match,
                "{device_id:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn is_parent_compares_sizes() {
        let parent_node = file_with_inode(1);
        let mut current = parent_node.clone();
        current.meta.size = 1;
        let parent = parent_over(Tree {
            nodes: vec![parent_node.clone()],
        });

        assert!(matches!(
            parent.is_parent(&parent_node, OsStr::new("file")),
            ParentResult::Matched(_)
        ));
        assert!(matches!(
            parent.is_parent(&current, OsStr::new("file")),
            ParentResult::NotMatched
        ));
    }

    fn parent_over(tree: Tree) -> Parent {
        let tree = StoredTree::new(tree.nodes, Vec::new());
        Parent {
            root: None,
            current: Some(tree),
            stack: Vec::new(),
            failures: LiveReadFailures::default(),
            root_error: None,
            counts: ParentCounts::default(),
        }
    }

    #[test]
    fn parent_matches_siblings_in_reverse_order() {
        let mut a = file_with_inode(1);
        a.name = "a".into();
        let mut b = file_with_inode(2);
        b.name = "b".into();
        let parent = parent_over(Tree {
            nodes: vec![a.clone(), b.clone()],
        });

        for file in [&b, &a] {
            assert!(matches!(
                parent.is_parent(file, &file.name()),
                ParentResult::Matched(_)
            ));
        }
    }

    /// Only a file whose content is still to be read keeps its opener.
    #[test]
    fn a_file_with_reused_content_loses_its_opener() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let backend = crate::backends::LocalBackend::new(tmp.path().to_str().unwrap());
        let repo = crate::Repository::new(&crate::RepositoryOptions::default(), Arc::new(backend))
            .init(
                "test",
                &crate::KeyOptions::cheap_kdf(),
                &crate::ConfigOptions::default(),
            )?
            .to_indexed_ids()?;
        let mut previous = file_with_inode(1);
        previous.content = Some(Vec::new());
        let mut parent = parent_over(Tree {
            nodes: vec![previous],
        });
        for (inode, opens) in [(1, false), (2, true)] {
            let item = TreeType::Other((PathBuf::from("/"), file_with_inode(inode), Some(())));
            let diagnostics = crate::diagnostics::Recorded::default();
            let found = parent.process(repo.dbe(), repo.index(), item, &diagnostics)?;
            let TreeType::Other((_, _, (open, _))) = found else {
                anyhow::bail!("expected the file");
            };
            assert_eq!(open.is_some(), opens, "inode {inode}");
        }
        Ok(())
    }

    /// A directory without a parent tree, and one nested in it, each get a frame:
    /// leaving them restores the enclosing tree, so a later sibling still
    /// matches. One extra exit is an error.
    #[test]
    fn directories_without_parent_trees_keep_the_frames() -> anyhow::Result<()> {
        let dir = Node::new_node(OsStr::new("a"), NodeType::Dir, Metadata::default());
        let mut file = file_with_inode(1);
        file.name = "b".into();
        let mut parent = parent_over(Tree {
            nodes: vec![dir, file.clone()],
        });
        let tmp = hodd_test_fixture::TestDir::new()?;
        let backend = crate::backends::LocalBackend::new(tmp.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let repo = crate::Repository::new(&crate::RepositoryOptions::default(), backend)
            .init(
                "test",
                &crate::KeyOptions::cheap_kdf(),
                &crate::ConfigOptions::default(),
            )
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let (be, index) = (repo.dbe(), repo.index());
        let item = |name: &str| {
            TreeType::NewTree((
                PathBuf::from(name),
                Node::new_node(OsStr::new(name), NodeType::Dir, Metadata::default()),
                OsString::from(name),
            ))
        };

        let diagnostics = crate::diagnostics::Recorded::default();
        // `a` matches but has no subtree; `nested` has no parent node at all
        for name in ["a", "nested"] {
            let _ = parent
                .process::<()>(be, index, item(name), &diagnostics)
                .unwrap();
        }
        assert!(parent.current.is_none());
        assert_eq!(parent.counts.nodes_rejected(), 1);
        assert_eq!(parent.counts.tree_read_failures(), 0);
        for _ in 0..2 {
            let _ = parent
                .process::<()>(be, index, TreeType::EndTree, &diagnostics)
                .unwrap();
        }
        assert!(matches!(
            parent.is_parent(&file, OsStr::new("b")),
            ParentResult::Matched(_)
        ));
        assert!(
            parent
                .process::<()>(be, index, TreeType::EndTree, &diagnostics)
                .is_err()
        );
        Ok(())
    }

    /// A parent subtree with verified bytes that are not a tree is reported by directory,
    /// whether they came from a live copy or from a pack marked for deletion. A tree no
    /// copy of which exists is only counted.
    #[test]
    fn a_parent_tree_that_does_not_decode_is_reported() -> anyhow::Result<()> {
        use crate::{
            backend::decrypt::ListedFile,
            blob::packer::{Cancel, PackSizer, Packer},
            crypto::hasher::hash,
            index::indexer::Indexer,
            repofile::indexfile::IndexFile,
        };

        let tmp = hodd_test_fixture::TestDir::new()?;
        let backend = crate::backends::LocalBackend::new(tmp.path().to_str().unwrap());
        let repo = crate::Repository::new(&crate::RepositoryOptions::default(), Arc::new(backend))
            .init(
                "test",
                &crate::KeyOptions::cheap_kdf(),
                &crate::ConfigOptions::default(),
            )?;
        let data = br#"{"nodes":7}"#;
        let id = TreeId::from(hash(data));
        let indexer = Indexer::new(repo.dbe().clone()).into_shared();
        let packer = Packer::try_new(
            repo.dbe().clone(),
            BlobType::Tree,
            indexer.clone(),
            PackSizer::new(repo.config().packs(BlobType::Tree), 0),
            Cancel::default(),
            std::num::NonZeroUsize::MIN,
        )?;
        assert!(packer.add(data.to_vec().into(), id.into()).is_ok());
        _ = packer.finalize()?;
        indexer.finalize()?;
        let mut packs = Vec::new();
        for file in repo.dbe().stream_all::<IndexFile>()? {
            let ListedFile::Read(_, file) = file? else {
                anyhow::bail!("expected a readable index");
            };
            packs.extend(file.packs);
        }

        let mut live = IndexCollector::new();
        live.extend(packs.clone());
        let mut marked = IndexCollector::new();
        marked.extend_marked(packs);
        for (collector, reported) in [(live, true), (marked, true), (IndexCollector::new(), false)]
        {
            let index = GlobalIndex::new_from_index(collector.into_index());
            let mut dir = Node::new_node(OsStr::new("a"), NodeType::Dir, Metadata::default());
            dir.subtree = Some(id);
            let mut parent = parent_over(Tree {
                nodes: vec![dir.clone()],
            });
            let diagnostics = crate::diagnostics::Recorded::default();
            let path = PathBuf::from("/src/a");
            let item = TreeType::NewTree((path.clone(), dir, OsString::from("a")));
            let found = parent.process::<()>(repo.dbe(), &index, item, &diagnostics)?;
            assert!(matches!(
                found,
                TreeType::NewTree((_, _, ParentResult::NotFound))
            ));
            assert_eq!(parent.counts.tree_read_failures(), 1);
            let trees = diagnostics.undecodable_trees.lock().unwrap();
            assert_eq!(trees.len(), usize::from(reported));
            for (at, tree, message) in &*trees {
                assert_eq!((at, tree), (&path, &id));
                assert!(message.contains("deserialize tree"), "{message}");
            }
        }
        Ok(())
    }
}
