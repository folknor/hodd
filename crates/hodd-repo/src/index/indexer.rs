use std::{
    sync::{Arc, PoisonError, RwLock},
    time::Instant,
};

#[cfg(test)]
use crate::blob::{BlobId, BlobType};
use crate::{
    backend::decrypt::DecryptWriteBackend,
    error::RusticResult,
    repofile::indexfile::{IndexFile, IndexPack},
};

pub(super) mod constants {
    use std::time::Duration;

    /// The maximum number of blobs to index before saving the index.
    pub(super) const MAX_COUNT: usize = 50_000;
    // This bounds how long written packs wait for an index save.
    // The packer's age limit applies to blobs still waiting for a pack write.
    /// The maximum age of an index before saving the index. Checked when a pack is
    /// added, not by a timer; like the packer's, the age is monotonic and not injected.
    pub(super) const MAX_AGE: Duration = Duration::from_mins(5);
}

/// The index of the packs a backup writes, shared by both pack writers. It records
/// packs; whether a blob is already stored this backup is each packer's own decision.
#[derive(Clone, Debug)]
pub(crate) struct SharedIndexer<BE: DecryptWriteBackend>(Arc<RwLock<Indexer<BE>>>);

impl<BE: DecryptWriteBackend> SharedIndexer<BE> {
    pub(crate) fn add(&self, pack: IndexPack) -> RusticResult<()> {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .add(pack)
    }

    /// Whether the index file not yet saved records `id` as a `tpe` blob. Tests only:
    /// an entry is gone from here once the indexer saves its file.
    #[cfg(test)]
    pub(crate) fn pending_has(&self, tpe: BlobType, id: &BlobId) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .file
            .packs
            .iter()
            .flat_map(|pack| &pack.blobs)
            .any(|blob| blob.tpe == tpe && blob.id == *id)
    }

    /// Saves the pending index and clears it after a successful write.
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
    created: Instant,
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
            created: Instant::now(),
        }
    }

    /// Resets the indexer.
    fn reset(&mut self) {
        self.file = IndexFile::default();
        self.count = 0;
        self.created = Instant::now();
    }

    /// Returns a `SharedIndexer` to use in multiple threads.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    pub fn into_shared(self) -> SharedIndexer<BE> {
        SharedIndexer(Arc::new(RwLock::new(self)))
    }

    /// Saves the pending index file and starts a fresh one.
    ///
    /// # Errors
    ///
    /// * If the index file could not be serialized.
    fn finalize(&mut self) -> RusticResult<()> {
        self.save()?;
        self.reset();
        Ok(())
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

        self.file.add(pack);

        if self.count >= constants::MAX_COUNT || self.created.elapsed() >= constants::MAX_AGE {
            self.save()?;
            self.reset();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        KeyOptions, Repository, RepositoryBackends, RepositoryOptions,
        backend::{FileType, ReadBackend, WriteBackend},
        backends::LocalBackend,
        commands::config::ConfigOptions,
    };

    #[test]
    fn finalizing_twice_does_not_write_the_same_packs_again() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let write_backend: Arc<dyn WriteBackend> = backend.clone();
        let backends = RepositoryBackends::new(write_backend);
        let repo = Repository::new(&RepositoryOptions::default(), &backends)
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let indexes_before = backend.list_with_size(FileType::Index)?.len();
        let indexer = Indexer::new(repo.dbe().clone()).into_shared();

        indexer.add(IndexPack::default())?;
        indexer.finalize()?;
        let indexes_after_first_finalize = backend.list_with_size(FileType::Index)?.len();
        assert_eq!(indexes_after_first_finalize, indexes_before + 1);

        indexer.finalize()?;
        assert_eq!(
            backend.list_with_size(FileType::Index)?.len(),
            indexes_after_first_finalize
        );
        Ok(())
    }
}
