use crate::{
    Id,
    backend::{cache::Cache, decrypt::DecryptBackend},
    crypto::aespoly1305::Key,
    index::GlobalIndex,
    repofile::RepoConfig,
};

/// A repository which is open, i.e. the password has been checked and the decryption key is available.
pub trait Open {
    /// Get the open status
    fn open_status(&self) -> &OpenStatus;
    /// Get the open status
    fn into_open_status(self) -> OpenStatus;
}

/// A repository which is indexed such that all tree blobs are contained in the index.
pub trait IndexedTree: Open {
    /// Returns the used indexes
    fn index(&self) -> &GlobalIndex;
}

/// A repository which is indexed such that all tree blobs are contained in the index
/// and additionally the `Id`s of data blobs are also contained in the index.
///
/// This is the only indexed state: hodd backs up and looks up trees, and never needs
/// data blob locations. The upstream full-index state (data blob locations plus a blob
/// cache, for restore) and the transitions that dropped data or the whole index were
/// removed unused; a restore builds what it needs when it is designed.
pub trait IndexedIds: IndexedTree {}

/// Open Status: This repository is open, i.e. the password has been checked and the decryption key is available.
#[derive(Debug)]
pub struct OpenStatus {
    /// The [`DecryptBackend`]
    pub(super) dbe: DecryptBackend<Key>,
    /// The parsed repository config
    pub(super) config: RepoConfig,
    /// Key files the password open passed over, with why (`Repository::passed_over_keys`)
    pub(super) passed_over: Vec<(Id, String)>,
    /// The disk cache in use, for evicting packs no index names (`Repository::to_indexed_ids`)
    pub(super) cache: Option<Cache>,
}

impl Open for OpenStatus {
    fn open_status(&self) -> &OpenStatus {
        self
    }
    fn into_open_status(self) -> OpenStatus {
        self
    }
}

/// Indexed Ids Status: The repository is open and the index contains tree packs and the ids for data packs.
#[derive(Debug)]
pub struct IndexedIdsStatus {
    /// The open status
    pub(super) open: OpenStatus,
    /// The index backend
    pub(super) index: GlobalIndex,
}

impl Open for IndexedIdsStatus {
    fn open_status(&self) -> &OpenStatus {
        &self.open
    }
    fn into_open_status(self) -> OpenStatus {
        self.open
    }
}

impl IndexedTree for IndexedIdsStatus {
    fn index(&self) -> &GlobalIndex {
        &self.index
    }
}

impl IndexedIds for IndexedIdsStatus {}
