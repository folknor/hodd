use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::{OsStr, OsString},
    path::{Component, Path, Prefix},
};

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::{
    backend::{
        decrypt::DecryptReadBackend,
        node::{GoFormatter, Metadata, Node, NodeType, stored_name},
    },
    blob::{BlobId, BlobType},
    crypto::hasher::hash,
    error::{ErrorKind, RusticError, RusticResult},
    index::{ReadGlobalIndex, read_first},
};

/// [`TreeErrorKind`] describes the errors that can come up dealing with Trees
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub(crate) enum TreeErrorKind {
    /// path should not contain current or parent dir
    ContainsCurrentOrParentDirectory,
    /// `serde_json` couldn't serialize the tree: `{0:?}`
    SerializingTreeFailed(serde_json::Error),
}

pub(crate) type TreeResult<T> = Result<T, TreeErrorKind>;

impl_blobid!(TreeId, BlobType::Tree);

#[derive(Default, Serialize, Clone, Debug)]
/// A [`Tree`] is a list of [`Node`]s to write.
///
/// Trees read from a repository are [`StoredTree`]s. The two are separate types
/// because reading leaves out entries and fields hodd does not understand, so
/// writing back what was read would discard them.
pub struct Tree {
    /// The nodes contained in the tree.
    ///
    /// New backups write these in restic order, by decoded name bytes.
    pub nodes: Vec<Node>,
}

/// A tree read from a repository.
///
/// Each entry is decoded on its own, so one that cannot be used (a type hodd does
/// not know, such as the `irregular` restic 0.17.1 wrote, a name this host cannot
/// represent, a missing field) does not lose the rest of the directory.
///
/// Names are unique: no entry is picked over another of the same name, all of them
/// are rejected. Stored order is not kept or judged. Every reader looks entries up
/// by name, where the order says nothing, and trees by other writers may use another.
/// A reader that restores in stored order must check it, as stock restic does.
#[derive(Default, Clone, Debug)]
pub struct StoredTree {
    /// The usable nodes, strictly increasing by native name.
    nodes: Vec<Node>,
    rejected: Vec<RejectedNode>,
}

/// An entry of a [`StoredTree`] that cannot be used.
#[derive(Clone, Debug)]
pub struct RejectedNode {
    /// The entry's native name, if it could be read.
    name: Option<OsString>,
    reason: String,
}

impl RejectedNode {
    /// Why the entry cannot be used.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// The result of [`StoredTree::lookup`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum Lookup<'a> {
    Found(&'a Node),
    /// The tree has an entry of this name, but it cannot be used.
    Rejected(&'a RejectedNode),
    Absent,
}

/// Every tree a path leads through was read, and nothing is stored at the path. Says which
/// name is not there, or which one is not a directory.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct AbsentPath(String);

impl StoredTree {
    /// Sorts `nodes` for lookup and rejects every one that shares its name with
    /// another entry. Names are compared as native names: on Windows a character
    /// spelled as two encoded surrogates and in plain UTF-8 is one name.
    pub(crate) fn new(mut nodes: Vec<Node>, mut rejected: Vec<RejectedNode>) -> Self {
        if !nodes.is_sorted_by(|a, b| a.name() <= b.name()) {
            nodes.sort_unstable_by(|a, b| a.name().cmp(&b.name()));
        }
        let mut taken: HashSet<OsString> = rejected.iter().filter_map(|r| r.name.clone()).collect();
        taken.extend(
            nodes
                .windows(2)
                .filter(|pair| pair[0].name() == pair[1].name())
                .map(|pair| pair[0].name().into_owned()),
        );
        if !taken.is_empty() {
            nodes.retain(|node| {
                let name = node.name();
                let unique = !taken.contains(&*name);
                if !unique {
                    rejected.push(RejectedNode {
                        reason: format!("several entries are named {}", name.display()),
                        name: Some(name.into_owned()),
                    });
                }
                unique
            });
        }
        Self { nodes, rejected }
    }

    fn from_json(data: &[u8]) -> RusticResult<Self> {
        #[derive(Deserialize)]
        struct RawTree<'a> {
            #[serde(borrow, deserialize_with = "deserialize_null_default")]
            nodes: Vec<&'a RawValue>,
        }

        let raw: RawTree<'_> = serde_json::from_slice(data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::RepositoryDamage,
                "Failed to deserialize tree from JSON.",
                err,
            )
        })?;
        let mut nodes = Vec::with_capacity(raw.nodes.len());
        let mut rejected = Vec::new();
        for entry in raw.nodes {
            match serde_json::from_str(entry.get()) {
                Ok(node) => nodes.push(node),
                Err(err) => rejected.push(RejectedNode {
                    name: stored_name(entry),
                    reason: err.to_string(),
                }),
            }
        }
        Ok(Self::new(nodes, rejected))
    }

    /// The usable nodes, sorted by native name.
    #[must_use]
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// The entries that cannot be used, in no particular order.
    #[must_use]
    pub fn rejected(&self) -> &[RejectedNode] {
        &self.rejected
    }

    /// The usable node named `name`, if any.
    pub(crate) fn get(&self, name: &OsStr) -> Option<&Node> {
        let idx = self
            .nodes
            .binary_search_by(|node| (*node.name()).cmp(name))
            .ok()?;
        self.nodes.get(idx)
    }

    /// Like [`get`](Self::get), but tells an unusable entry from a missing one.
    pub(crate) fn lookup(&self, name: &OsStr) -> Lookup<'_> {
        if let Some(node) = self.get(name) {
            return Lookup::Found(node);
        }
        self.rejected
            .iter()
            .find(|entry| entry.name.as_deref() == Some(name))
            .map_or(Lookup::Absent, Lookup::Rejected)
    }
}

/// Whether the live index could serve a tree read by
/// [`StoredTree::parent_from_backend`].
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

#[allow(
    clippy::unnecessary_box_returns,
    reason = "RusticResult boxes its error"
)]
fn not_in_index(id: TreeId) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::RepositoryDamage,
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

    /// Serializes the tree to the bytes restic would write for these nodes, which must be in
    /// restic's order.
    ///
    /// # Returns
    ///
    /// A tuple of the serialized tree as `Vec<u8>` and the tree's ID, i.e. the hash of the serialized tree.
    ///
    /// # Errors
    ///
    /// * If the tree could not be serialized. This should never happen.
    pub(crate) fn serialize(&self) -> TreeResult<(Vec<u8>, TreeId)> {
        let mut chunk = Vec::new();
        let mut serializer = serde_json::Serializer::with_formatter(&mut chunk, GoFormatter);
        Serialize::serialize(self, &mut serializer)
            .map_err(TreeErrorKind::SerializingTreeFailed)?;
        // # COMPATIBILITY
        //
        // We add a newline to be compatible with `restic` here
        chunk.push(b'\n');

        let id = hash(&chunk).into();

        Ok((chunk, id))
    }
}

impl StoredTree {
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

    /// Finds the node at a path. The inner error is proof that there is none.
    ///
    /// Live, not leftover restore code: `Repository::node_from_snapshot_and_path`
    /// calls it, and hodd's artifact check reaches it through that.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `id` - The ID of the tree to deserialize.
    /// * `path` - The path of the node.
    ///
    /// # Errors
    ///
    /// * If a tree on the path cannot be read or decoded.
    /// * If the path leads through or to an entry that cannot be used.
    /// * If the path has a `.` or `..` component.
    pub(crate) fn node_from_path(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        id: TreeId,
        path: &Path,
    ) -> RusticResult<Result<Node, AbsentPath>> {
        let mut node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
        node.subtree = Some(id);

        for p in path.components() {
            if let Some(p) = comp_to_osstr(p).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InvalidInput,
                    "Failed to convert Path component `{path}` to OsString.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })? {
                let parent = || node.name().to_string_lossy().into_owned();
                if !node.is_dir() {
                    return Ok(Err(AbsentPath(format!(
                        "`{}` is not a directory",
                        parent()
                    ))));
                }
                let id = node.subtree.ok_or_else(|| {
                    RusticError::new(
                        ErrorKind::RepositoryDamage,
                        "Directory node `{node}` has no subtree.",
                    )
                    .attach_context("node", parent())
                })?;
                let tree = Self::from_backend(be, index, id)?;
                node = match tree.lookup(&p) {
                    Lookup::Found(node) => node.clone(),
                    Lookup::Rejected(entry) => {
                        return Err(RusticError::new(
                            ErrorKind::RepositoryDamage,
                            "Tree entry `{node}` cannot be used: {reason}",
                        )
                        .attach_context("node", p.to_string_lossy())
                        .attach_context("reason", entry.reason()));
                    }
                    Lookup::Absent => {
                        return Ok(Err(AbsentPath(format!(
                            "`{}` not found",
                            p.to_string_lossy()
                        ))));
                    }
                };
            }
        }

        Ok(Ok(node))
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
pub(crate) fn comp_to_osstr(p: Component<'_>) -> TreeResult<Option<Cow<'_, OsStr>>> {
    let s = match p {
        Component::RootDir => None,
        Component::Prefix(p) => match p.kind() {
            Prefix::Verbatim(p) | Prefix::DeviceNS(p) => Some(Cow::Borrowed(p)),
            Prefix::VerbatimUNC(_, q) | Prefix::UNC(_, q) => Some(Cow::Borrowed(q)),
            Prefix::VerbatimDisk(p) | Prefix::Disk(p) => {
                Some(Cow::Owned(char::from(p).to_string().into()))
            }
        },
        Component::Normal(p) => Some(Cow::Borrowed(p)),
        _ => return Err(TreeErrorKind::ContainsCurrentOrParentDirectory),
    };
    Ok(s)
}

/// The node names under which a path is stored, outermost first. A Windows drive is stored
/// under its letter. The root directory, `.` and `..` have no name.
pub(crate) fn stored_names(path: &Path) -> impl Iterator<Item = Cow<'_, OsStr>> {
    path.components()
        .filter_map(|component| comp_to_osstr(component).ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_BLOB: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn tree(nodes: &str) -> StoredTree {
        StoredTree::from_json(format!(r#"{{"nodes":[{nodes}]}}"#).as_bytes()).unwrap()
    }

    fn names(tree: &StoredTree) -> Vec<&str> {
        tree.nodes().iter().map(|node| node.name.as_str()).collect()
    }

    #[test]
    fn an_unusable_entry_keeps_its_siblings() {
        for (bad, name) in [
            (r#"{"name":"m","type":"irregular"}"#, Some("m")),
            (r#"{"name":"m","type":""}"#, Some("m")),
            (r#"{"name":"m"}"#, Some("m")),
            (r#"{"name":"m","type":"file","mtime":"never"}"#, Some("m")),
            (r#"{"type":"file"}"#, None),
            (r#"{"name":"bad\\q","type":"file"}"#, None),
            (r#"{"name":"","type":"file"}"#, None),
            (r#"{"name":"..","type":"dir"}"#, None),
            (r#"{"name":"a/b","type":"file"}"#, None),
            (r#"{"name":"a\\x00b","type":"file"}"#, None),
            ("7", None),
        ] {
            let tree = tree(&format!(
                r#"{{"name":"a","type":"file"}},{bad},{{"name":"z","type":"dir"}}"#
            ));
            assert_eq!(names(&tree), ["a", "z"], "{bad}");
            assert_eq!(tree.rejected().len(), 1, "{bad}");
            assert_eq!(
                tree.rejected()[0].name.as_deref(),
                name.map(OsStr::new),
                "{bad}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_name_windows_cannot_represent_keeps_its_siblings() {
        let tree = tree(r#"{"name":"a","type":"file"},{"name":"b\\xff","type":"file"}"#);
        assert_eq!(names(&tree), ["a"]);
        assert_eq!(tree.rejected().len(), 1);
    }

    /// An encoded surrogate pair and the character in UTF-8 differ in bytes only.
    #[cfg(windows)]
    #[test]
    fn two_spellings_of_one_windows_name_are_duplicates() {
        let tree = tree(
            r#"{"name":"\\xed\\xa0\\xbd\\xed\\xb8\\x80","type":"file"},{"name":"\\U0001f600","type":"file"}"#,
        );
        assert_eq!(names(&tree), [""; 0]);
        assert_eq!(tree.rejected().len(), 2);
    }

    #[test]
    fn no_entry_is_picked_among_duplicates() {
        // The two spellings of `b` decode to the same name.
        let tree = tree(
            r#"{"name":"b","type":"file"},{"name":"c","type":"irregular"},{"name":"a","type":"file"},
               {"name":"\\x62","type":"dir"},{"name":"c","type":"file"}"#,
        );
        assert_eq!(names(&tree), ["a"]);
        assert_eq!(tree.rejected().len(), 4);
        for name in ["b", "c"] {
            assert!(tree.get(OsStr::new(name)).is_none());
            assert!(matches!(tree.lookup(OsStr::new(name)), Lookup::Rejected(_)));
        }
        assert!(matches!(tree.lookup(OsStr::new("d")), Lookup::Absent));
    }

    #[test]
    fn unique_names_in_any_order_are_found() {
        let tree = tree(
            r#"{"name":"c","type":"file"},{"name":"a","type":"file"},{"name":"b","type":"file"}"#,
        );
        assert!(tree.rejected().is_empty());
        for name in ["a", "b", "c"] {
            assert_eq!(tree.get(OsStr::new(name)).unwrap().name, name);
        }
    }

    #[test]
    fn a_whole_windows_tree_is_read() {
        let data = include_bytes!("../../tests/fixtures/restic_windows_tree.json");
        let tree = StoredTree::from_json(data).unwrap();
        assert!(tree.rejected().is_empty());
        for (name, mode, size) in [
            ("Shares", 0x8000_01ff, 0),
            ("plain.txt", 0o444, 0),
            ("report.docx", 0o666, 11),
        ] {
            let meta = &tree.get(OsStr::new(name)).unwrap().meta;
            assert_eq!((meta.mode, meta.size), (Some(mode), size), "{name}");
        }
    }

    #[test]
    fn a_tree_that_is_not_json_or_has_no_node_list_is_damaged() {
        for data in ["", "{}", r#"{"nodes":[{]}"#, r#"{"nodes":7}"#] {
            let err = StoredTree::from_json(data.as_bytes()).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::RepositoryDamage, "{data}");
        }
        let empty = StoredTree::from_json(br#"{"nodes":null}"#).unwrap();
        assert!(empty.nodes().is_empty() && empty.rejected().is_empty());
    }

    #[test]
    fn a_stored_tree_with_an_unusable_entry_serves_lookups_and_parents() -> anyhow::Result<()> {
        use std::sync::Arc;

        use crate::{
            blob::packer::{Cancel, PackSizer, Packer},
            index::indexer::Indexer,
        };

        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(crate::backends::LocalBackend::new(
            dir.path().to_str().unwrap(),
        ));
        let options = crate::RepositoryOptions::default();
        let repo = crate::Repository::new(&options, backend).init(
            "test",
            &crate::KeyOptions::cheap_kdf(),
            &crate::ConfigOptions::default(),
        )?;
        let data = format!(
            r#"{{"nodes":[{{"name":"bare","type":"dir"}},{{"name":"file","type":"file","subtree":"{EMPTY_BLOB}"}},{{"name":"odd","type":"irregular"}}]}}"#
        );
        let id = TreeId::from(hash(data.as_bytes()));
        let indexer = Indexer::new(repo.dbe().clone()).into_shared();
        let packer = Packer::try_new(
            repo.dbe().clone(),
            BlobType::Tree,
            indexer.clone(),
            PackSizer::new(repo.config().packs(BlobType::Tree), 0),
            Cancel::default(),
            std::num::NonZeroUsize::MIN,
        )?;
        assert!(packer.add(data.into_bytes().into(), id.into()).is_ok());
        _ = packer.finalize()?;
        indexer.finalize()?;

        let repo = repo.to_indexed_ids()?;
        let find =
            |path: &str| StoredTree::node_from_path(repo.dbe(), repo.index(), id, Path::new(path));
        assert!(find("file")??.is_file());
        for (path, kind) in [
            ("odd", ErrorKind::RepositoryDamage),
            ("bare/x", ErrorKind::RepositoryDamage),
            ("../file", ErrorKind::InvalidInput),
        ] {
            assert_eq!(find(path).unwrap_err().kind(), kind, "{path}");
        }
        for (path, absent) in [
            ("file/x", "`file` is not a directory"),
            ("none", "`none` not found"),
            ("none/x", "`none` not found"),
        ] {
            assert_eq!(find(path)?.unwrap_err().to_string(), absent, "{path}");
        }

        // As a backup's parent the same tree is a baseline, and the entry is counted.
        let parent = crate::archiver::parent::Parent::new(repo.dbe(), repo.index(), Some(id));
        assert_eq!(parent.loaded_root(), Some(id));
        assert_eq!(parent.counts.tree_read_failures(), 0);
        assert_eq!(parent.counts.nodes_rejected(), 1);
        Ok(())
    }
}
