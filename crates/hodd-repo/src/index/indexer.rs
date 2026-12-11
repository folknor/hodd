use std::{
    collections::BTreeSet,
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, SystemTime},
};

use crate::{
    backend::decrypt::DecryptWriteBackend,
    blob::BlobId,
    error::RusticResult,
    repofile::indexfile::{IndexFile, IndexPack},
};

pub(super) mod constants {
    use std::time::Duration;

    /// The maximum number of blobs to index before saving the index.
    pub(super) const MAX_COUNT: usize = 50_000;
    // This bounds how long written packs wait for an index save.
    // The packer's age limit applies to blobs still waiting for a pack write.
    /// The maximum age of an index before saving the index.
    pub(super) const MAX_AGE: Duration = Duration::from_mins(5);
}

/// Shared index state used by both pack writers and their deduplication stages.
#[derive(Clone, Debug)]
pub(crate) struct SharedIndexer<BE: DecryptWriteBackend>(Arc<RwLock<Indexer<BE>>>);

impl<BE: DecryptWriteBackend> SharedIndexer<BE> {
    pub(crate) fn add(&self, pack: IndexPack) -> RusticResult<()> {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .add(pack)
    }

    pub(crate) fn has(&self, id: &BlobId) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .has(id)
    }

    pub(crate) fn finalize(&self) -> RusticResult<()> {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .finalize()
    }
}

/// The `Indexer` is responsible for indexing blobs.
#[derive(Debug)]
pub(crate) struct Indexer<BE>
where
    BE: DecryptWriteBackend,
{
    /// The backend to write to.
    be: BE,
    /// The index file.
    file: IndexFile,
    /// The number of blobs indexed.
    count: usize,
    /// The time the indexer was created.
    created: SystemTime,
    /// The set of indexed blob ids.
    indexed: BTreeSet<BlobId>,
}

impl<BE: DecryptWriteBackend> Indexer<BE> {
    /// Creates a new `Indexer`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    pub fn new(be: BE) -> Self {
        Self {
            be,
            file: IndexFile::default(),
            count: 0,
            created: SystemTime::now(),
            indexed: BTreeSet::new(),
        }
    }

    /// Resets the indexer.
    fn reset(&mut self) {
        self.file = IndexFile::default();
        self.count = 0;
        self.created = SystemTime::now();
    }

    /// Returns a `SharedIndexer` to use in multiple threads.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    pub fn into_shared(self) -> SharedIndexer<BE> {
        SharedIndexer(Arc::new(RwLock::new(self)))
    }

    /// Finalizes the `Indexer`.
    ///
    /// # Errors
    ///
    /// * If the index file could not be serialized.
    fn finalize(&self) -> RusticResult<()> {
        self.save()
    }

    /// Save file if it contains packs.
    ///
    /// # Errors
    ///
    /// * If the index file could not be serialized.
    fn save(&self) -> RusticResult<()> {
        if !self.file.is_empty() {
            _ = self.be.save_file(&self.file)?;
        }
        Ok(())
    }

    /// Adds a pack to the `Indexer`.
    ///
    /// # Arguments
    ///
    /// * `pack` - The pack to add.
    ///
    /// # Errors
    ///
    /// * If the index file could not be serialized.
    fn add(&mut self, pack: IndexPack) -> RusticResult<()> {
        self.count += pack.blobs.len();

        self.indexed.extend(pack.blobs.iter().map(|blob| blob.id));

        self.file.add(pack);

        // After a backward clock adjustment, the count limit still applies.
        let elapsed = self.created.elapsed().unwrap_or(Duration::ZERO);
        if self.count >= constants::MAX_COUNT || elapsed >= constants::MAX_AGE {
            self.save()?;
            self.reset();
        }
        Ok(())
    }

    /// Returns whether the given id is indexed.
    ///
    /// # Arguments
    ///
    /// * `id` - The id to check.
    fn has(&self, id: &BlobId) -> bool {
        self.indexed.contains(id)
    }
}
