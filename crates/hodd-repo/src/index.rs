use std::{sync::Arc, thread::sleep, time::Duration};

use bytes::Bytes;

use crate::{
    RepositoryWarning,
    backend::{
        BackendFile,
        decrypt::{DecryptReadBackend, ListedFile},
    },
    blob::{BlobId, BlobLocation, BlobType, DataId, tree::TreeId},
    error::{ErrorKind, RusticError, RusticResult},
    index::binarysorted::{Index, IndexCollector, IndexType},
    progress::Progress,
    repofile::{
        indexfile::{IndexBlob, IndexFile},
        packfile::PackId,
    },
};

pub(crate) mod binarysorted;
pub(crate) mod indexer;

/// An entry in the index
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    /// The type of the blob
    pub blob_type: BlobType,
    /// The pack the blob is in
    pub pack: PackId,
    /// The location of the blob in the pack
    pub location: BlobLocation,
}

impl IndexEntry {
    /// Create an [`IndexEntry`] from an [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `blob` - The [`IndexBlob`] to create the [`IndexEntry`] from
    /// * `pack` - The pack the blob is in
    #[must_use]
    pub const fn from_index_blob(blob: &IndexBlob, pack: PackId) -> Self {
        Self {
            blob_type: blob.tpe,
            pack,
            location: blob.location,
        }
    }

    /// Get a blob described by [`IndexEntry`] from the backend
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from
    /// * `id` - The id of the blob, checked against the hash of its plaintext
    ///
    /// # Errors
    ///
    /// * If the pack could not be read or the blob could not be decrypted.
    /// * If the plaintext does not hash to `id`.
    pub fn read_data<B: DecryptReadBackend>(&self, be: &B, id: &BlobId) -> RusticResult<Bytes> {
        be.read_encrypted_partial(
            BackendFile::Pack(self.blob_type),
            &self.pack,
            self.location,
            id,
        )
    }

    /// Get the length of the data described by the [`IndexEntry`]
    #[must_use]
    pub const fn data_length(&self) -> u32 {
        self.location.data_length()
    }
}

/// The index of the repository
///
/// The index is a list of [`IndexEntry`]s
pub trait ReadIndex {
    /// Get an [`IndexEntry`] from the index
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blob
    /// * `id` - The id of the blob
    ///
    /// # Returns
    ///
    /// The [`IndexEntry`] - If it exists otherwise `None`
    fn get_id(&self, tpe: BlobType, id: &BlobId) -> Option<IndexEntry>;

    /// Get every [`IndexEntry`] the index holds for a blob.
    ///
    /// The index keeps duplicates (a blob written again into a second pack
    /// keeps both entries), and [`get_id`](Self::get_id) returns an arbitrary
    /// one of them. A reader that must survive one unreadable copy tries them
    /// all, as restic does.
    fn get_ids(&self, tpe: BlobType, id: &BlobId) -> Vec<IndexEntry>;

    /// Get the total size of all blobs of the given type
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blobs
    fn total_size(&self, tpe: BlobType) -> u64;

    /// Check if the index contains the given blob
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blob
    /// * `id` - The id of the blob
    fn has(&self, tpe: BlobType, id: &BlobId) -> bool;

    /// Check if the index contains the given tree
    ///
    /// # Arguments
    ///
    /// * `id` - The id of the tree
    ///
    /// # Returns
    ///
    /// `true` if the index contains the tree otherwise `false`
    fn has_tree(&self, id: &TreeId) -> bool {
        self.has(BlobType::Tree, &BlobId::from(**id))
    }

    /// Locations of a tree in packs a pruner has marked for deletion or
    /// recovery, to read a backup's parent from when no live copy reads.
    ///
    /// That is a read hint, never proof the repository holds the tree: a pack
    /// marked for deletion may already be gone, and stock restic does not see
    /// marked packs. Use it only where every decision taken from the tree's
    /// content is checked against the live index again (parent reuse checks
    /// `has_data`/`has_tree`), never for dedupe or for checking a committed
    /// snapshot.
    fn get_marked_trees(&self, _id: &TreeId) -> Vec<IndexEntry> {
        Vec::new()
    }

    /// Check if the index contains the given data blob
    ///
    /// # Arguments
    ///
    /// * `id` - The id of the data blob
    ///
    /// # Returns
    ///
    /// `true` if the index contains the data blob otherwise `false`
    fn has_data(&self, id: &DataId) -> bool {
        self.has(BlobType::Data, &BlobId::from(**id))
    }

    /// Get a blob from the backend
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blob
    /// * `id` - The id of the blob
    ///
    /// Every indexed copy is tried in turn until one passes its id check.
    ///
    /// # Errors
    ///
    /// * If the blob could not be found in the index
    /// * If no indexed copy could be read (the last copy's error)
    fn blob_from_backend(
        &self,
        be: &impl DecryptReadBackend,
        tpe: BlobType,
        id: &BlobId,
    ) -> RusticResult<Bytes> {
        read_first(be, &self.get_ids(tpe, id), id).unwrap_or_else(|| {
            Err(RusticError::new(
                ErrorKind::RepositoryDamage,
                "Blob `{id}` with type `{type}` not found in index",
            )
            .attach_context("id", id.to_string())
            .attach_context("type", tpe.to_string()))
        })
    }
}

/// Read `id` from the first of `entries` whose copy passes its id check.
///
/// Returns `None` when `entries` is empty, otherwise the first success or, if
/// every copy failed, the last error. A successful fallback reports the failed copies.
pub(crate) fn read_first(
    be: &impl DecryptReadBackend,
    entries: &[IndexEntry],
    id: &BlobId,
) -> Option<RusticResult<Bytes>> {
    let mut failures: Vec<(PackId, Box<RusticError>)> = Vec::new();
    for entry in entries {
        match entry.read_data(be, id) {
            Ok(data) => {
                for (pack, err) in failures {
                    (be.read_warnings())(RepositoryWarning::RecoveredRead {
                        message: format!(
                            "read blob {id} from pack {} after pack {pack} failed: {}",
                            entry.pack,
                            err.display_log()
                        ),
                    });
                }
                return Some(Ok(data));
            }
            Err(err) => failures.push((entry.pack, err)),
        }
    }
    failures.pop().map(|(_, err)| Err(err))
}

/// A trait for a global index
pub trait ReadGlobalIndex: ReadIndex + Clone + Sync + Send + 'static {}

/// A global index
#[derive(Clone, Debug)]
pub struct GlobalIndex {
    /// The atomic reference counted, sharable index.
    index: Arc<Index>,
}

impl ReadIndex for GlobalIndex {
    /// Get an [`IndexEntry`] from the index
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blob
    /// * `id` - The id of the blob
    ///
    /// # Returns
    ///
    /// The [`IndexEntry`] - If it exists otherwise `None`
    fn get_id(&self, tpe: BlobType, id: &BlobId) -> Option<IndexEntry> {
        self.index.get_id(tpe, id)
    }

    fn get_ids(&self, tpe: BlobType, id: &BlobId) -> Vec<IndexEntry> {
        self.index.get_ids(tpe, id)
    }

    /// Get the total size of all blobs of the given type
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blobs
    fn total_size(&self, tpe: BlobType) -> u64 {
        self.index.total_size(tpe)
    }

    /// Check if the index contains the given blob
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the blob
    /// * `id` - The id of the blob
    ///
    /// # Returns
    ///
    /// `true` if the index contains the blob otherwise `false`
    fn has(&self, tpe: BlobType, id: &BlobId) -> bool {
        self.index.has(tpe, id)
    }

    fn get_marked_trees(&self, id: &TreeId) -> Vec<IndexEntry> {
        self.index.get_marked_trees(id)
    }
}

impl GlobalIndex {
    /// Create a new [`GlobalIndex`] from an [`Index`]
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from
    /// * `index` - The index to use
    pub fn new_from_index(index: Index) -> Self {
        Self {
            index: Arc::new(index),
        }
    }

    /// Create a new [`GlobalIndex`] from an [`IndexCollector`]
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from
    /// * `p` - The progress tracker
    /// * `collector` - The [`IndexCollector`] to use
    ///
    /// # Errors
    ///
    /// * If the index could not be read
    fn new_from_collector(
        be: &impl DecryptReadBackend,
        p: &Progress,
        mut collector: IndexCollector,
    ) -> RusticResult<Self> {
        p.set_title("reading index...");
        for index in be.stream_all::<IndexFile>(p)? {
            let index = match index? {
                ListedFile::Read(_, file) => file,
                // Missing index entries can change which blobs are trusted for backup.
                ListedFile::Unreadable(_, err) => return Err(err),
            };
            collector.extend(index.packs);
            // Packs a pruner (rustic) marked stay out of the index proper;
            // their trees are kept only as parent read hints.
            collector.extend_marked(index.packs_to_delete);
            collector.extend_marked(index.packs_to_recover);
        }

        p.finish();

        Ok(Self::new_from_index(collector.into_index()))
    }

    /// Create a new [`GlobalIndex`]
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from
    /// * `p` - The progress tracker
    pub fn new(be: &impl DecryptReadBackend, p: &Progress) -> RusticResult<Self> {
        Self::new_from_collector(be, p, IndexCollector::new(IndexType::Full))
    }

    /// Create a new [`GlobalIndex`] with only full trees
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from
    /// * `p` - The progress tracker
    ///
    /// # Errors
    ///
    /// * If the index could not be read
    pub fn only_full_trees(be: &impl DecryptReadBackend, p: &Progress) -> RusticResult<Self> {
        Self::new_from_collector(be, p, IndexCollector::new(IndexType::DataIds))
    }

    /// Convert the `Arc<Index>` to an Index
    pub fn into_index(self) -> Index {
        match Arc::try_unwrap(self.index) {
            Ok(index) => index,
            Err(arc) => {
                // Seems index is still in use; this could be due to some threads using it which didn't yet completely shut down.
                // sleep a bit to let threads using the index shut down, after this index should be available to unwrap
                sleep(Duration::from_millis(100));
                Arc::try_unwrap(arc).expect("index still in use")
            }
        }
    }

    pub(crate) fn drop_data(self) -> Self {
        Self {
            index: Arc::new(self.into_index().drop_data()),
        }
    }
}

impl ReadGlobalIndex for GlobalIndex {}
