use std::{
    cmp::Ordering,
    collections::HashMap,
    ffi::{OsStr, OsString},
    sync::{Arc, Mutex},
};

use bytes::Bytes;

use log::warn;

use crate::{
    archiver::{TreeStackEmptyError, tree::TreeType},
    backend::{decrypt::DecryptReadBackend, node::Node},
    blob::tree::{LiveRead, Tree, TreeId},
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
    /// The parent tree of the current directory with the cursor into its nodes, if
    /// the directory has one.
    current: Option<(Tree, usize)>,
    /// The frames of the enclosing directories, one per directory entered.
    stack: Vec<Option<(Tree, usize)>>,
    /// Ignore ctime when comparing nodes.
    ignore_ctime: bool,
    /// Ignore inode number when comparing nodes.
    ignore_inode: bool,
    /// Parent trees no live copy of which could be read.
    failures: LiveReadFailures,
}

/// Tree ids the live index lists but whose every listed copy failed to read
/// during this backup, with the exact bytes of a marked-pack copy if one read.
///
/// `has_tree` cannot be trusted for these ids: skipping the write would make
/// the new snapshot reference an unreadable blob again. The tree archiver
/// writes every such id it emits, and at the end writes the marked bytes of
/// any it did not.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveReadFailures(Arc<Mutex<HashMap<TreeId, Option<Bytes>>>>);

impl LiveReadFailures {
    pub(crate) fn record(&self, id: TreeId, marked: Option<Bytes>) {
        // Marked bytes once read stay for the run: a later lookup that reads
        // nothing must not discard what an earlier skip needs for repair.
        let mut map = self.0.lock().unwrap();
        let slot = map.entry(id).or_default();
        if slot.is_none() {
            *slot = marked;
        }
        drop(map);
    }

    /// Whether every live copy of `id` failed to read.
    pub(crate) fn contains(&self, id: &TreeId) -> bool {
        self.0.lock().unwrap().contains_key(id)
    }

    /// Take every recorded failure.
    pub(crate) fn take(&self) -> HashMap<TreeId, Option<Bytes>> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// Load a parent tree, recording in `failures` if no live copy could be read.
/// A tree that cannot be read at all is skipped with a warning: the backup
/// carries on without that parent and re-reads the files beneath it.
fn load_parent_tree(
    be: &impl DecryptReadBackend,
    index: &impl ReadGlobalIndex,
    failures: &LiveReadFailures,
    tree_id: TreeId,
) -> Option<Tree> {
    let (tree, live) = Tree::parent_from_backend(be, index, tree_id);
    if let LiveRead::Failed { marked } = live {
        warn!("no live copy of parent tree {tree_id} could be read; this backup will not reuse it");
        failures.record(tree_id, marked);
    }
    match tree {
        Ok(tree) => Some(tree),
        Err(err) => {
            warn!(
                "ignoring error when loading parent tree {tree_id}: {}",
                err.display_log()
            );
            None
        }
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
        let loaded = root
            .and_then(|id| load_parent_tree(be, index, &failures, id).map(|tree| (id, (tree, 0))));
        let (root, current) = loaded.unzip();
        Self {
            root,
            current,
            stack: Vec::new(),
            ignore_ctime,
            ignore_inode,
            failures,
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

    /// The node named `name` in the current parent directory, if any. Names in a
    /// tree are sorted and entries arrive in order, so the cursor only moves forward.
    fn p_node(&mut self, name: &OsStr) -> Option<&Node> {
        let (tree, idx) = self.current.as_mut()?;
        loop {
            let p_node = tree.nodes.get(*idx)?;
            match (*p_node.name()).cmp(name) {
                Ordering::Less => *idx += 1,
                Ordering::Equal => break Some(p_node),
                Ordering::Greater => break None,
            }
        }
    }

    /// Whether the parent node named `name` matches `node` (type, size, mtime, and
    /// ctime and inode unless ignored).
    fn is_parent(&mut self, node: &Node, name: &OsStr) -> ParentResult<&Node> {
        let ignore_ctime = self.ignore_ctime;
        let ignore_inode = self.ignore_inode;
        let Some(p_node) = self.p_node(name) else {
            return ParentResult::NotFound;
        };
        let p_meta = &p_node.meta;
        let meta = &node.meta;
        let match_ctime = ignore_ctime || p_meta.ctime.zip(meta.ctime).is_none_or(|(x, y)| x == y);
        let match_inode =
            ignore_inode || p_meta.inode == 0 || meta.inode == 0 || p_meta.inode == meta.inode;
        if p_node.node_type == node.node_type
            && p_meta.size == meta.size
            && p_meta.mtime == meta.mtime
            && match_ctime
            && match_inode
        {
            ParentResult::Matched(p_node)
        } else {
            ParentResult::NotMatched
        }
    }

    /// Enters the directory `name`: its parent tree is the subtree of the same-named
    /// parent node, whether or not the directory's own metadata matched, so a changed
    /// directory mtime does not make its unchanged files be read again. One frame is
    /// pushed per directory entered, with or without a parent tree.
    fn set_dir(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        name: &OsStr,
    ) {
        let subtree = self.p_node(name).and_then(|p_node| {
            p_node.subtree.or_else(|| {
                warn!("ignoring parent node {}: is no tree!", p_node.name);
                None
            })
        });
        let failures = &self.failures;
        let new = subtree.and_then(|id| load_parent_tree(be, index, failures, id).map(|t| (t, 0)));
        let old = std::mem::replace(&mut self.current, new);
        self.stack.push(old);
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
                // A matched directory node without a subtree is a damaged
                // parent; treat the directory as new rather than panic.
                let parent_result = match self.is_parent(&node, &tree) {
                    ParentResult::Matched(p_node) => p_node
                        .subtree
                        .map_or(ParentResult::NotFound, ParentResult::Matched),
                    ParentResult::NotFound => ParentResult::NotFound,
                    ParentResult::NotMatched => ParentResult::NotMatched,
                };
                self.set_dir(be, index, &tree);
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
                        if p_node.content.iter().flatten().all(|id| index.has_data(id)) {
                            node.content.clone_from(&p_node.content);
                            ParentResult::Matched(())
                        } else {
                            warn!(
                                "missing blobs in index for unchanged file {}; re-reading file",
                                path.display()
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
    use rstest::rstest;

    use super::*;
    use crate::backend::node::{Metadata, NodeType};

    fn file_with_inode(inode: u64) -> Node {
        let meta = Metadata {
            inode,
            ..Metadata::default()
        };
        Node::new_node(OsStr::new("file"), NodeType::File, meta)
    }

    #[rstest]
    #[case::compared(false, false)]
    #[case::ignored(true, true)]
    fn is_parent_compares_inodes_unless_ignored(
        #[case] ignore_inode: bool,
        #[case] expected_match: bool,
    ) {
        let parent_tree = Tree {
            nodes: vec![file_with_inode(1)],
        };
        let mut parent = parent_over(parent_tree, false, ignore_inode);

        let result = parent.is_parent(&file_with_inode(2), OsStr::new("file"));

        assert_eq!(matches!(result, ParentResult::Matched(_)), expected_match);
    }

    fn parent_over(tree: Tree, ignore_ctime: bool, ignore_inode: bool) -> Parent {
        Parent {
            root: None,
            current: Some((tree, 0)),
            stack: Vec::new(),
            ignore_ctime,
            ignore_inode,
            failures: LiveReadFailures::default(),
        }
    }

    /// A directory without a parent tree, and one nested in it, each get a frame:
    /// leaving them restores the enclosing tree and its cursor, so a later sibling
    /// still matches; one more exit than entries is an error.
    #[test]
    fn directories_without_parent_trees_keep_the_frames() {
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
        let tmp = tempfile::tempdir().unwrap();
        let backend = crate::backends::LocalBackend::new(
            tmp.path().to_str().unwrap(),
            crate::backends::LocalHooks::default(),
        )
        .unwrap();
        let backends = crate::RepositoryBackends::new(Arc::new(backend));
        let repo = crate::Repository::new(
            &crate::RepositoryOptions::default().no_cache(true),
            &backends,
        )
        .unwrap()
        .init(
            "test",
            &crate::KeyOptions::default(),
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
        for _ in 0..2 {
            let _ = parent.process::<()>(be, index, TreeType::EndTree).unwrap();
        }
        assert!(matches!(
            parent.is_parent(&file, OsStr::new("b")),
            ParentResult::Matched(_)
        ));
        assert!(parent.process::<()>(be, index, TreeType::EndTree).is_err());
    }
}
