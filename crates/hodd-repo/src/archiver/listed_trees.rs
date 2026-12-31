use std::collections::BTreeMap;

use bytes::Bytes;

use crate::{
    blob::tree::TreeId, index::ReadGlobalIndex, parallelism::budget::MAX_SKIPPED_TREE_BYTES,
};

/// What a retained tree is charged beyond its bytes: its map entry and allocation.
const RETAINED_ENTRY: usize = 96;

/// A parent tree the live index lists, but no listed copy of which could be read.
#[derive(Debug)]
pub(crate) struct LiveReadFailure {
    pub(crate) id: TreeId,
    /// The exact bytes of a copy in a pack marked for deletion, if one could be read.
    pub(crate) marked: Option<Bytes>,
}

/// The trees the snapshot takes from the repository as the index lists them, and the repair of
/// those that turn out to be unreadable.
///
/// The index listing a tree is not enough once this backup has failed to read every listed copy
/// of it: the new snapshot would reference the unreadable blob. The failure can come after the
/// tree was skipped, when another directory with the same content was archived first. The skipped
/// tree is then written from its rebuilt bytes if they were retained, or else from the marked
/// copy.
///
/// Failures arrive with the directory whose parent lookup met them, so the outcome follows from
/// the order of the walk alone. The bytes of a marked copy are only needed for a tree skipped
/// before: any later emission of a failed tree is written from its rebuilt bytes. So they are
/// used or dropped on arrival, and never pile up here.
///
/// A tree is known by its position among the tree entries of the loaded index, which does not
/// change during a backup. Membership then costs a bit for each listed tree, whatever the size of
/// the backup.
#[derive(Debug)]
pub(crate) struct ListedTrees {
    /// One bit per index entry: the snapshot relies on a copy the index lists.
    relied_on: Vec<u64>,
    /// Rebuilt bytes of trees relied on, as far as `limit` allows.
    retained: BTreeMap<usize, Bytes>,
    /// What `retained` is charged against `limit`.
    charged: usize,
    pub(super) limit: usize,
    /// Trees no listed copy of which could be read.
    failed: BTreeMap<usize, TreeId>,
}

impl ListedTrees {
    pub(crate) fn new(index: &impl ReadGlobalIndex) -> Self {
        Self {
            relied_on: vec![0; index.tree_slots().div_ceil(64)],
            retained: BTreeMap::new(),
            charged: 0,
            limit: MAX_SKIPPED_TREE_BYTES,
            failed: BTreeMap::new(),
        }
    }

    /// Decides about a tree the backup has built. Returns the bytes if it must be written: the
    /// index does not list it, or no listed copy could be read. The packer drops repeats.
    pub(crate) fn emit(
        &mut self,
        index: &impl ReadGlobalIndex,
        id: &TreeId,
        tree: Vec<u8>,
    ) -> Option<Bytes> {
        let Some(slot) = index.tree_slot(id) else {
            return Some(tree.into());
        };
        if self.failed.contains_key(&slot) {
            self.release(slot);
            return Some(tree.into());
        }
        self.relied_on[slot / 64] |= 1 << (slot % 64);
        let charge = tree.len().saturating_add(RETAINED_ENTRY);
        if !self.retained.contains_key(&slot) && charge <= self.limit - self.charged {
            self.charged += charge;
            _ = self.retained.insert(slot, tree.into_boxed_slice().into());
        }
        None
    }

    /// Takes note of a failed lookup. Returns the bytes to write if the snapshot relies on the
    /// tree and they are known. Without them a later lookup or emission may still bring them.
    pub(crate) fn fail(
        &mut self,
        index: &impl ReadGlobalIndex,
        failure: LiveReadFailure,
    ) -> Option<Bytes> {
        let LiveReadFailure { id, marked } = failure;
        // An unlisted tree is written whenever the backup builds it.
        let slot = index.tree_slot(&id)?;
        _ = self.failed.insert(slot, id);
        if !self.relies_on(slot) {
            return None;
        }
        let bytes = self.retained.get(&slot).cloned().or(marked)?;
        self.release(slot);
        Some(bytes)
    }

    /// The bytes retained, with what their entries are charged.
    pub(crate) const fn retained_bytes(&self) -> usize {
        self.charged
    }

    /// The trees the snapshot references although no copy could be read and none was written.
    pub(crate) fn unrepaired(&self) -> Vec<TreeId> {
        self.failed
            .iter()
            .filter(|(slot, _)| self.relies_on(**slot))
            .map(|(_, id)| *id)
            .collect()
    }

    fn relies_on(&self, slot: usize) -> bool {
        self.relied_on[slot / 64] & (1 << (slot % 64)) != 0
    }

    /// A new copy is written, so the snapshot no longer relies on a listed one.
    fn release(&mut self, slot: usize) {
        self.relied_on[slot / 64] &= !(1 << (slot % 64));
        if let Some(bytes) = self.retained.remove(&slot) {
            self.charged -= bytes.len() + RETAINED_ENTRY;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blob::{BlobId, BlobType},
        crypto::hasher::hash,
        index::{GlobalIndex, binarysorted::IndexCollector},
        repofile::indexfile::IndexPack,
    };

    /// Lists the trees 0 to 129, so that they span several words, each of them twice.
    fn index() -> GlobalIndex {
        let mut pack = IndexPack::default();
        for i in 0..130 {
            pack.add(BlobId::from(*id(i)), BlobType::Tree, 0, 100, None);
        }
        let mut collector = IndexCollector::new();
        collector.extend([pack.clone(), pack]);
        GlobalIndex::new_from_index(collector.into_index())
    }

    fn tree(i: u8) -> Vec<u8> {
        vec![i; 10]
    }

    fn id(i: u8) -> TreeId {
        TreeId::from(hash(&tree(i)))
    }

    fn failure(i: u8, marked: bool) -> LiveReadFailure {
        LiveReadFailure {
            id: id(i),
            marked: marked.then(|| tree(i).into()),
        }
    }

    #[test]
    fn only_trees_without_a_readable_listed_copy_are_written() {
        let index = index();
        let mut trees = ListedTrees::new(&index);
        for i in 0..130 {
            assert_eq!(trees.emit(&index, &id(i), tree(i)), None);
        }
        assert_eq!(trees.retained.len(), 130);
        assert_eq!(
            trees.emit(&index, &id(200), tree(200)),
            Some(tree(200).into())
        );

        // Retained bytes win, are released, and are not written for a second failure.
        assert_eq!(
            trees.fail(&index, failure(65, false)),
            Some(tree(65).into())
        );
        assert_eq!(trees.retained_bytes(), 129 * (10 + RETAINED_ENTRY));
        assert_eq!(trees.fail(&index, failure(65, true)), None);
        assert_eq!(trees.unrepaired(), []);
        assert_eq!(trees.emit(&index, &id(65), tree(65)), Some(tree(65).into()));
        assert_eq!(trees.unrepaired(), []);
    }

    #[test]
    fn a_tree_that_failed_before_it_was_built_is_written() {
        let index = index();
        let mut trees = ListedTrees::new(&index);
        // Nothing relies on the tree yet, so the marked bytes are dropped.
        assert_eq!(trees.fail(&index, failure(3, true)), None);
        assert_eq!(trees.retained_bytes(), 0);
        assert_eq!(trees.unrepaired(), []);
        assert_eq!(trees.emit(&index, &id(3), tree(3)), Some(tree(3).into()));
        assert_eq!(trees.unrepaired(), []);
    }

    /// A tree skipped without room for its bytes stays unrepaired until something brings them.
    #[test]
    fn a_skipped_tree_without_bytes_waits_for_them() {
        let index = index();
        for repair in ["none", "marked", "built"] {
            let mut trees = ListedTrees::new(&index);
            trees.limit = 10 + RETAINED_ENTRY;
            assert_eq!(trees.emit(&index, &id(1), tree(1)), None);
            assert_eq!(trees.emit(&index, &id(2), tree(2)), None);
            assert_eq!(trees.retained.len(), 1);
            assert_eq!(trees.fail(&index, failure(2, false)), None);
            assert_eq!(trees.unrepaired(), [id(2)]);
            let written = match repair {
                "marked" => trees.fail(&index, failure(2, true)),
                "built" => trees.emit(&index, &id(2), tree(2)),
                _ => None,
            };
            assert_eq!(written.is_some(), repair != "none", "{repair}");
            assert_eq!(trees.unrepaired().is_empty(), repair != "none", "{repair}");
        }
    }
}
