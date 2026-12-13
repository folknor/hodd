use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use bytes::Bytes;

use log::debug;

use crate::{
    archiver::{TreeStackEmptyError, tree::TreeType},
    backend::{decrypt::DecryptReadBackend, node::Node},
    blob::tree::{LiveRead, Tree, TreeId},
    error::RusticResult,
    index::ReadGlobalIndex,
};

/// The `ItemWithParent` is a `TreeType` wrapping the result of a parent search and a type `O`.
///
/// # Type Parameters
///
/// * `O` - The type of the `TreeType`.
pub(crate) type ItemWithParent<O> = TreeType<(O, ParentResult<()>), ParentResult<TreeId>>;

/// The `Parent` follows the walk through the parent snapshot's trees and matches each
/// entry against the parent's node of the same name.
#[derive(Debug)]
pub struct Parent {
    /// The id of the parent's root tree, if it was read.
    root: Option<TreeId>,
    /// The current parent directory, sorted by native name for lookup.
    current: Option<Tree>,
    /// The frames of the enclosing directories, one per directory entered.
    stack: Vec<Option<Tree>>,
    /// Ignore ctime when comparing nodes.
    ignore_ctime: bool,
    /// Ignore inode number when comparing nodes.
    ignore_inode: bool,
    /// Parent trees no live copy of which could be read.
    failures: LiveReadFailures,
    /// Why the requested snapshot's root could not supply a baseline.
    pub(crate) root_error: Option<String>,
    /// Lookups that could not use a readable, decoded live tree.
    pub(crate) tree_read_failures: u64,
    /// Matched entries whose parent node could not supply reusable data.
    pub(crate) nodes_rejected: u64,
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
) -> (RusticResult<Tree>, bool) {
    let (tree, live) = Tree::parent_from_backend(be, index, tree_id);
    let degraded = tree.is_err() || !matches!(&live, LiveRead::Ok);
    if let LiveRead::Failed { marked } = live {
        failures.record(tree_id, marked);
    }
    // Search by native name so matching is independent of the source walk order.
    // Loaded trees can arrive in restic decoded-name-byte order or another order.
    let tree = tree.map(|mut tree| {
        if !tree.nodes.is_sorted_by(|a, b| a.name() <= b.name()) {
            tree.nodes.sort_unstable_by(|a, b| a.name().cmp(&b.name()));
        }
        tree
    });
    (tree, degraded)
}

/// Check the references needed to reuse a parent node. Metadata matching and
/// live-copy repair are separate: a type change is ordinary, and tree repair
/// must also cover copies the writer skipped before the failed read was known.
/// File references are checked against the index. Reading every reused blob
/// would turn incremental backup into a repository data check.
fn reusable_node(node: &Node, index: &impl ReadGlobalIndex) -> bool {
    if node.is_dir() {
        node.subtree.is_some()
    } else if node.is_file() {
        node.content.as_ref().map_or(node.meta.size == 0, |ids| {
            (node.meta.size == 0 || !ids.is_empty()) && ids.iter().all(|id| index.has_data(id))
        })
    } else {
        true
    }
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
        ignore_ctime: bool,
        ignore_inode: bool,
    ) -> Self {
        let failures = LiveReadFailures::default();
        let mut root_error = None;
        let mut parent_tree_read_failures = 0;
        let loaded = root.and_then(|id| {
            let (tree, degraded) = load_parent_tree(be, index, &failures, id);
            parent_tree_read_failures += u64::from(degraded);
            match tree {
                Ok(tree) => Some((id, tree)),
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
            ignore_ctime,
            ignore_inode,
            failures,
            root_error,
            tree_read_failures: parent_tree_read_failures,
            nodes_rejected: 0,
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
        let nodes = &self.current.as_ref()?.nodes;
        let idx = nodes
            .binary_search_by(|node| (*node.name()).cmp(name))
            .ok()?;
        nodes.get(idx)
    }

    /// Whether the parent node named `name` matches `node` (type, size, mtime,
    /// device id, and ctime and inode unless ignored).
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
        let match_ctime = self.ignore_ctime || p_meta.ctime == meta.ctime;
        let match_inode =
            self.ignore_inode || p_meta.inode == 0 || meta.inode == 0 || p_meta.inode == meta.inode;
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
    ) -> Option<TreeId> {
        let mut loaded = None;
        if let Some(node) = self.p_node(name).filter(|node| node.is_dir()) {
            if reusable_node(node, index) {
                let id = node.subtree.expect("reusable directory has a subtree");
                let (tree, degraded) = load_parent_tree(be, index, &self.failures, id);
                self.tree_read_failures += u64::from(degraded);
                match tree {
                    Ok(tree) => {
                        if degraded {
                            debug!(
                                "using a marked copy of parent tree {} at {}",
                                id.to_hex().as_str(),
                                path.display()
                            );
                        }
                        loaded = Some((id, tree));
                    }
                    Err(err) => debug!(
                        "could not load parent tree {} at {}: {}",
                        id.to_hex().as_str(),
                        path.display(),
                        err.display_log()
                    ),
                }
            } else {
                self.nodes_rejected += 1;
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
    fn finish_dir(&mut self) -> Result<(), TreeStackEmptyError> {
        self.current = self.stack.pop().ok_or(TreeStackEmptyError)?;
        Ok(())
    }

    /// Pairs a walk item with its parent: the matched parent subtree for a directory,
    /// whether a file matched (taking the parent's content if its blobs are indexed).
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    /// * `O` - The type of the tree item.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `item` - The item to process.
    ///
    /// # Errors
    ///
    /// * If the tree stack is empty.
    pub(crate) fn process<O>(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        item: TreeType<O, OsString>,
    ) -> Result<ItemWithParent<O>, TreeStackEmptyError> {
        let result = match item {
            TreeType::NewTree((path, node, tree)) => {
                let matched = self.is_parent(&node, &tree).map(|_| ());
                let subtree = self.set_dir(be, index, &tree, &path);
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
            TreeType::Other((path, mut node, open)) => {
                let parent = self.is_parent(&node, &node.name());
                let parent = match parent {
                    ParentResult::Matched(p_node) => {
                        if reusable_node(p_node, index) {
                            node.content.clone_from(&p_node.content);
                            ParentResult::Matched(())
                        } else {
                            self.nodes_rejected += 1;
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
    use crate::backend::node::{Metadata, NodeType};

    fn file_with_inode(inode: u64) -> Node {
        let meta = Metadata {
            inode,
            ..Metadata::default()
        };
        Node::new_node(OsStr::new("file"), NodeType::File, meta)
    }

    #[test]
    #[allow(clippy::unnecessary_wraps)]
    fn is_parent_compares_inodes_unless_ignored() -> anyhow::Result<()> {
        let cases = [(false, false), (true, true)];
        for (ignore_inode, expected_match) in cases {
            let parent_tree = Tree {
                nodes: vec![file_with_inode(1)],
            };
            let parent = parent_over(parent_tree, false, ignore_inode);

            let result = parent.is_parent(&file_with_inode(2), OsStr::new("file"));

            assert_eq!(
                matches!(result, ParentResult::Matched(_)),
                expected_match,
                "{ignore_inode:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn is_parent_compares_ctime_unless_ignored() -> anyhow::Result<()> {
        let cases = [(false, false), (true, true)];
        for (ignore_ctime, expected_match) in cases {
            let mut previous = file_with_inode(1);
            previous.meta.ctime = Some(jiff::Timestamp::UNIX_EPOCH);
            let mut current = previous.clone();
            current.meta.ctime = Some(jiff::Timestamp::from_second(1)?);
            let parent = parent_over(
                Tree {
                    nodes: vec![previous],
                },
                ignore_ctime,
                false,
            );

            let result = parent.is_parent(&current, OsStr::new("file"));
            assert_eq!(
                matches!(result, ParentResult::Matched(_)),
                expected_match,
                "{ignore_ctime:?}"
            );
        }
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
        let modes = [(false, false), (false, true), (true, false), (true, true)];
        for (previous_time, current_time, expected_match) in cases {
            for (is_ctime, ignore_ctime) in modes {
                let mut previous = file_with_inode(1);
                let mut current = previous.clone();
                if is_ctime {
                    previous.meta.ctime = previous_time;
                    current.meta.ctime = current_time;
                } else {
                    previous.meta.mtime = previous_time;
                    current.meta.mtime = current_time;
                }
                let parent = parent_over(
                    Tree {
                        nodes: vec![previous],
                    },
                    ignore_ctime,
                    false,
                );

                let result = parent.is_parent(&current, OsStr::new("file"));

                assert_eq!(
                    matches!(result, ParentResult::Matched(_)),
                    expected_match || (is_ctime && ignore_ctime),
                    "{previous_time:?}, {current_time:?}, {is_ctime}, {ignore_ctime}"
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
            let parent = parent_over(
                Tree {
                    nodes: vec![previous],
                },
                false,
                false,
            );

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
        let parent = parent_over(
            Tree {
                nodes: vec![parent_node.clone()],
            },
            false,
            false,
        );

        assert!(matches!(
            parent.is_parent(&parent_node, OsStr::new("file")),
            ParentResult::Matched(_)
        ));
        assert!(matches!(
            parent.is_parent(&current, OsStr::new("file")),
            ParentResult::NotMatched
        ));
    }

    fn parent_over(tree: Tree, ignore_ctime: bool, ignore_inode: bool) -> Parent {
        Parent {
            root: None,
            current: Some(tree),
            stack: Vec::new(),
            ignore_ctime,
            ignore_inode,
            failures: LiveReadFailures::default(),
            root_error: None,
            tree_read_failures: 0,
            nodes_rejected: 0,
        }
    }

    #[test]
    fn parent_matches_siblings_in_reverse_order() {
        let mut a = file_with_inode(1);
        a.name = "a".into();
        let mut b = file_with_inode(2);
        b.name = "b".into();
        let parent = parent_over(
            Tree {
                nodes: vec![a.clone(), b.clone()],
            },
            false,
            false,
        );

        for file in [&b, &a] {
            assert!(matches!(
                parent.is_parent(file, &file.name()),
                ParentResult::Matched(_)
            ));
        }
    }

    /// A directory without a parent tree, and one nested in it, each get a frame:
    /// leaving them restores the enclosing tree, so a later sibling still
    /// matches. One extra exit is an error.
    #[test]
    fn directories_without_parent_trees_keep_the_frames() -> anyhow::Result<()> {
        let dir = Node::new_node(OsStr::new("a"), NodeType::Dir, Metadata::default());
        let mut file = file_with_inode(1);
        file.name = "b".into();
        let mut parent = parent_over(
            Tree {
                nodes: vec![dir, file.clone()],
            },
            false,
            false,
        );
        let tmp = hodd_test_fixture::TestDir::new()?;
        let backend = crate::backends::LocalBackend::new(tmp.path().to_str().unwrap());
        let backends = crate::RepositoryBackends::new(Arc::new(backend));
        let repo = crate::Repository::new(&crate::RepositoryOptions::default(), &backends)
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
                std::path::PathBuf::from(name),
                Node::new_node(OsStr::new(name), NodeType::Dir, Metadata::default()),
                OsString::from(name),
            ))
        };

        // `a` matches but has no subtree; `nested` has no parent node at all
        for name in ["a", "nested"] {
            let _ = parent.process::<()>(be, index, item(name)).unwrap();
        }
        assert!(parent.current.is_none());
        assert_eq!(parent.nodes_rejected, 1);
        assert_eq!(parent.tree_read_failures, 0);
        for _ in 0..2 {
            let _ = parent.process::<()>(be, index, TreeType::EndTree).unwrap();
        }
        assert!(matches!(
            parent.is_parent(&file, OsStr::new("b")),
            ParentResult::Matched(_)
        ));
        assert!(parent.process::<()>(be, index, TreeType::EndTree).is_err());
        Ok(())
    }
}
