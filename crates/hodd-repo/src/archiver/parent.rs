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

/// The `Parent` is responsible for finding the parent tree of a given tree.
#[derive(Debug)]
pub struct Parent {
    /// The tree id of the parent tree.
    tree_ids: Vec<TreeId>,
    /// The parent tree.
    trees: Vec<(Tree, usize)>,
    /// The stack of parent trees.
    stack: Vec<Vec<(Tree, usize)>>,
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
    /// Creates a new `Parent`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `tree_id` - The tree id of the parent tree.
    /// * `ignore_ctime` - Ignore ctime when comparing nodes.
    /// * `ignore_inode` - Ignore inode number when comparing nodes.
    pub(crate) fn new(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        tree_id: impl IntoIterator<Item = TreeId>,
        ignore_ctime: bool,
        ignore_inode: bool,
    ) -> Self {
        let failures = LiveReadFailures::default();
        // if tree_id is given, try to load tree from backend.
        let (trees, tree_ids) = tree_id
            .into_iter()
            .filter_map(|tree_id| {
                load_parent_tree(be, index, &failures, tree_id).map(|tree| ((tree, 0), tree_id))
            })
            .unzip();

        Self {
            tree_ids,
            trees,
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

    /// Returns the parent node with the given name.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the parent node.
    ///
    /// # Returns
    ///
    /// The parent node with the given name, or `None` if the parent node is not found.
    fn p_node(&mut self, name: &OsStr) -> impl Iterator<Item = &Node> {
        self.trees.iter_mut().filter_map(|(tree, idx)| {
            let p_nodes = &tree.nodes;
            loop {
                match p_nodes.get(*idx) {
                    None => break None,
                    Some(p_node) => match (*p_node.name()).cmp(name) {
                        Ordering::Less => *idx += 1,
                        Ordering::Equal => {
                            break Some(p_node);
                        }
                        Ordering::Greater => {
                            break None;
                        }
                    },
                }
            }
        })
    }

    /// Returns whether the given node is the parent of the given tree.
    ///
    /// # Arguments
    ///
    /// * `node` - The node to check.
    /// * `name` - The name of the tree.
    ///
    /// # Returns
    ///
    /// Whether the given node is the parent of the given tree.
    ///
    /// # Note
    ///
    /// TODO: This function does not check whether the given node is a directory.
    fn is_parent(&mut self, node: &Node, name: &OsStr) -> ParentResult<&Node> {
        // use new variables as the mutable borrow is used later
        let ignore_ctime = self.ignore_ctime;
        let ignore_inode = self.ignore_inode;

        let mut p_node = self.p_node(name).peekable();
        if p_node.peek().is_none() {
            return ParentResult::NotFound;
        }

        p_node
            .find(|p_node| {
                let p_meta = &p_node.meta;
                let meta = &node.meta;

                let match_ctime =
                    ignore_ctime || p_meta.ctime.zip(meta.ctime).is_none_or(|(x, y)| x == y);
                let match_inode = ignore_inode
                    || p_meta.inode == 0
                    || meta.inode == 0
                    || p_meta.inode == meta.inode;

                p_node.node_type == node.node_type
                    && p_meta.size == meta.size
                    && p_meta.mtime == meta.mtime
                    && match_ctime
                    && match_inode
            })
            .map_or(ParentResult::NotMatched, ParentResult::Matched)
    }

    // TODO: add documentation!
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `name` - The name of the parent node.
    fn set_dir(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        name: &OsStr,
    ) {
        let mut new_ids: Vec<_> = self
            .p_node(name)
            .filter_map(|p_node| {
                p_node.subtree.or_else(|| {
                    warn!("ignoring parent node {}: is no tree!", p_node.name);
                    None
                })
            })
            .collect();

        // remove potentially identical trees
        new_ids.sort();
        new_ids.dedup();

        let failures = &self.failures;
        let new_tree = new_ids
            .into_iter()
            .filter_map(|tree_id| load_parent_tree(be, index, failures, tree_id).map(|t| (t, 0)))
            .collect();
        let old_tree = std::mem::replace(&mut self.trees, new_tree);
        self.stack.push(old_tree);
    }

    // TODO: add documentation!
    ///
    /// # Errors
    ///
    /// * If the tree stack is empty.
    fn finish_dir(&mut self) -> Result<(), TreeStackEmptyError> {
        let tree = self.stack.pop().ok_or(TreeStackEmptyError)?;
        self.trees = tree;

        Ok(())
    }

    // TODO: add documentation!
    pub(crate) fn tree_id(&self) -> Option<TreeId> {
        self.tree_ids.first().copied()
    }

    // TODO: add documentation!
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
        let mut parent = Parent {
            tree_ids: Vec::new(),
            trees: vec![(parent_tree, 0)],
            stack: Vec::new(),
            ignore_ctime: false,
            ignore_inode,
            failures: LiveReadFailures::default(),
        };

        let result = parent.is_parent(&file_with_inode(2), OsStr::new("file"));

        assert_eq!(matches!(result, ParentResult::Matched(_)), expected_match);
    }
}
