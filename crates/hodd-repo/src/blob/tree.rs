use std::{
    borrow::Cow,
    ffi::OsStr,
    path::{Component, Path, Prefix},
    str::{self, Utf8Error},
};

use bytes::Bytes;
use serde::{Deserialize, Deserializer};
use serde_derive::Serialize;

use crate::{
    backend::{
        decrypt::DecryptReadBackend,
        node::{Metadata, Node, NodeType},
    },
    blob::{BlobId, BlobType},
    crypto::hasher::hash,
    error::{ErrorKind, RusticError, RusticResult},
    impl_blobid,
    index::{ReadGlobalIndex, read_first},
};

/// [`TreeErrorKind`] describes the errors that can come up dealing with Trees
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum TreeErrorKind {
    /// path should not contain current or parent dir
    ContainsCurrentOrParentDirectory,
    /// `serde_json` couldn't serialize the tree: `{0:?}`
    SerializingTreeFailed(serde_json::Error),
    /// slice is not UTF-8: `{0:?}`
    PathIsNotUtf8Conform(Utf8Error),
}

pub(crate) type TreeResult<T> = Result<T, TreeErrorKind>;

impl_blobid!(TreeId, BlobType::Tree);

#[derive(Default, Serialize, Deserialize, Clone, Debug)]
/// A [`Tree`] is a list of [`Node`]s
pub struct Tree {
    #[serde(deserialize_with = "deserialize_null_default")]
    /// The nodes contained in the tree.
    ///
    /// This is usually sorted by `Node.name()`, i.e. by the node name as `OsString`
    pub nodes: Vec<Node>,
}

/// Whether the live index could serve a tree read by
/// [`Tree::parent_from_backend`].
#[derive(Debug)]
pub(crate) enum LiveRead {
    /// A live copy passed its id check.
    Ok,
    /// The live index lists no copy, so `has_tree` is false and a backup
    /// writes the tree anyway.
    NotListed,
    /// The live index lists the tree, but no listed copy could be read. A
    /// backup must not skip writing this id because `has_tree` says so.
    /// `marked` holds the exact bytes if a marked-pack copy passed its id
    /// check, so the tree can be written again even if the backup does not
    /// rebuild it.
    Failed { marked: Option<Bytes> },
}

#[allow(clippy::unnecessary_box_returns, reason = "RusticResult boxes its error")]
fn not_in_index(id: TreeId) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Internal,
        "Tree ID `{tree_id}` not found in index",
    )
    .attach_context("tree_id", id.to_string())
}

/// Deserializes `Option<T>` as `T::default()` if the value is `null`
// Repository trees may encode an empty node list as JSON null.
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

impl Tree {
    /// Creates a new `Tree` with no nodes.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    /// Adds a node to the tree.
    ///
    /// # Arguments
    ///
    /// * `node` - The node to add.
    pub(crate) fn add(&mut self, node: Node) {
        self.nodes.push(node);
    }

    /// Serializes the tree in JSON format like restic does.
    ///
    /// # Returns
    ///
    /// A tuple of the serialized tree as `Vec<u8>` and the tree's ID, i.e. the hash of the serialized tree.
    ///
    /// # Errors
    ///
    /// * If the tree could not be serialized. This should never happen.
    pub fn serialize(&self) -> TreeResult<(Vec<u8>, TreeId)> {
        let mut chunk = serde_json::to_vec(&self).map_err(TreeErrorKind::SerializingTreeFailed)?;
        // # COMPATIBILITY
        //
        // We add a newline to be compatible with `restic` here
        chunk.push(b'\n');

        let id = hash(&chunk).into();

        Ok((chunk, id))
    }

    /// Deserializes a tree from the backend.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `id` - The ID of the tree to deserialize.
    ///
    /// # Errors
    ///
    /// * If the tree ID is not found in the backend.
    /// * If deserialization fails.
    ///
    /// # Returns
    ///
    /// The deserialized tree.
    pub(crate) fn from_backend(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        id: TreeId,
    ) -> RusticResult<Self> {
        let blob_id = BlobId::from(*id);
        let data = read_first(be, &index.get_ids(BlobType::Tree, &blob_id), &blob_id)
            .unwrap_or_else(|| Err(not_in_index(id)))?;
        Self::from_json(&data)
    }

    /// Read a tree to use as a backup's parent.
    ///
    /// Tries every live copy, then copies in packs a pruner marked
    /// ([`ReadIndex::get_marked_trees`](crate::index::ReadIndex::get_marked_trees)).
    /// The returned [`LiveRead`] says whether the live index could serve the
    /// tree, which a backup must know before it skips writing that id again.
    pub(crate) fn parent_from_backend(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        id: TreeId,
    ) -> (RusticResult<Self>, LiveRead) {
        let blob_id = BlobId::from(*id);
        let (data, live) = match read_first(be, &index.get_ids(BlobType::Tree, &blob_id), &blob_id)
        {
            Some(Ok(data)) => (Ok(data), LiveRead::Ok),
            live_err => {
                let marked = read_first(be, &index.get_marked_trees(&id), &blob_id);
                let live = if live_err.is_some() {
                    LiveRead::Failed {
                        marked: marked.as_ref().and_then(|m| m.as_ref().ok()).cloned(),
                    }
                } else {
                    LiveRead::NotListed
                };
                let data = marked.or(live_err).unwrap_or_else(|| Err(not_in_index(id)));
                (data, live)
            }
        };
        (data.and_then(|data| Self::from_json(&data)), live)
    }

    fn from_json(data: &[u8]) -> RusticResult<Self> {
        let tree = serde_json::from_slice(data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to deserialize tree from JSON.",
                err,
            )
            .ask_report()
        })?;

        Ok(tree)
    }

    /// Creates a new node from a path.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `id` - The ID of the tree to deserialize.
    /// * `path` - The path to create the node from.
    ///
    /// # Errors
    ///
    /// * If the path is not a directory.
    /// * If the path is not found.
    /// * If the path is not UTF-8 conform.
    pub(crate) fn node_from_path(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        id: TreeId,
        path: &Path,
    ) -> RusticResult<Node> {
        let mut node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
        node.subtree = Some(id);

        for p in path.components() {
            if let Some(p) = comp_to_osstr(p).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Failed to convert Path component `{path}` to OsString.",
                    err,
                )
                .attach_context("path", path.display().to_string())
                .ask_report()
            })? {
                let id = node.subtree.ok_or_else(|| {
                    RusticError::new(ErrorKind::Internal, "Node `{node}` is not a directory.")
                        .attach_context("node", p.to_string_lossy())
                        .ask_report()
                })?;
                let tree = Self::from_backend(be, index, id)?;
                node = tree
                    .nodes
                    .into_iter()
                    .find(|node| node.name() == p)
                    .ok_or_else(|| {
                        RusticError::new(ErrorKind::Internal, "Node `{node}` not found in tree.")
                            .attach_context("node", p.to_string_lossy())
                            .ask_report()
                    })?;
            }
        }

        Ok(node)
    }
}

/// Converts a [`Component`] to an [`OsString`].
///
/// # Arguments
///
/// * `p` - The component to convert.
///
/// # Errors
///
/// * If the component is a current or parent directory.
/// * If the component is not UTF-8 conform.
pub(crate) fn comp_to_osstr(p: Component<'_>) -> TreeResult<Option<Cow<'_, OsStr>>> {
    let s = match p {
        Component::RootDir => None,
        Component::Prefix(p) => match p.kind() {
            Prefix::Verbatim(p) | Prefix::DeviceNS(p) => Some(Cow::Borrowed(p)),
            Prefix::VerbatimUNC(_, q) | Prefix::UNC(_, q) => Some(Cow::Borrowed(q)),
            Prefix::VerbatimDisk(p) | Prefix::Disk(p) => Some(Cow::Owned(
                OsStr::new(str::from_utf8(&[p]).map_err(TreeErrorKind::PathIsNotUtf8Conform)?)
                    .to_os_string(),
            )),
        },
        Component::Normal(p) => Some(Cow::Borrowed(p)),
        _ => return Err(TreeErrorKind::ContainsCurrentOrParentDirectory),
    };
    Ok(s)
}

impl IntoIterator for Tree {
    type Item = Node;
    type IntoIter = std::vec::IntoIter<Node>;

    fn into_iter(self) -> Self::IntoIter {
        self.nodes.into_iter()
    }
}
