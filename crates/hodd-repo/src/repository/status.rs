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

/// Open Status: This repository is open, i.e. the password has been checked and the decryption key is available.
#[derive(Debug, Clone)]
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

/// An open repository with tree locations and data IDs in its index.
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
