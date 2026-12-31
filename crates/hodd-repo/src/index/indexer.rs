use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

#[cfg(test)]
use crate::blob::{BlobId, BlobType};
use crate::{
    backend::decrypt::DecryptWriteBackend,
    blob::packer::Cancel,
    error::RusticResult,
    parallelism::budget::PERSISTENCE_STAGE_AGE,
    repofile::indexfile::{IndexFile, IndexPack},
};

/// Number of pending blobs that triggers a save after admitting a whole pack.
pub(crate) const INDEX_BATCH_BLOB_THRESHOLD: usize = 50_000;

/// The index of the packs a backup writes, shared by both pack writers. It records
/// packs; whether a blob is already stored this backup is each packer's own decision.
#[derive(Clone, Debug)]
pub(crate) struct SharedIndexer<BE: DecryptWriteBackend>(Arc<Indexer<BE>>);

impl<BE: DecryptWriteBackend> SharedIndexer<BE> {
    pub(crate) fn add(&self, pack: IndexPack) -> RusticResult<()> {
        let should_save = {
            let mut pending = self
                .0
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.count += pack.blobs.len();
            pending.file.add(pack);
            self.0.report_pending(&pending);
            pending.should_save()
        };
        if should_save {
            self.0.save(false)?;
        }
        Ok(())
    }

    /// Whether the pending batch contains the blob. A detached batch is being uploaded.
    #[cfg(test)]
    pub(crate) fn pending_has(&self, tpe: BlobType, id: &BlobId) -> bool {
        self.0
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .file
            .packs
            .iter()
            .flat_map(|pack| &pack.blobs)
            .any(|blob| blob.tpe == tpe && blob.id == *id)
    }

    /// Saves the remaining packs after the writers have joined.
    pub(crate) fn finalize(&self) -> RusticResult<()> {
        self.0.save(true)
    }
}

/// Collects written packs and saves their index.
pub(crate) struct Indexer<BE: DecryptWriteBackend> {
    be: BE,
    pending: Mutex<PendingIndex>,
    // Serializes uploads and lets finalize wait for a batch already detached by a writer.
    // Writers can append during an upload. Reaching the next save threshold applies
    // backpressure to bound the backlog during a slow upload.
    upload: Mutex<()>,
    /// The backup's stop signal, for its observer.
    cancel: Cancel,
}

impl<BE: DecryptWriteBackend + std::fmt::Debug> std::fmt::Debug for Indexer<BE> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Indexer")
            .field("be", &self.be)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct PendingIndex {
    file: IndexFile,
    count: usize,
    /// Blobs of the batch being uploaded.
    uploading: usize,
    created: Instant,
}

impl PendingIndex {
    fn new(uploading: usize) -> Self {
        Self {
            file: IndexFile::default(),
            count: 0,
            uploading,
            created: Instant::now(),
        }
    }

    /// Checked when a pack is added, not by a timer. Once both pack writers have drained, a
    /// backup that finds nothing new leaves the last packs pending until it ends, which can
    /// take hours. A crash then costs what it can cost during steady writing: at most the
    /// batches the entry limit allows are missing from the index. The next backup stores
    /// again what it needs of them, and prune removes the unindexed packs. Waiting makes
    /// that more likely, not larger. A periodic save would add repository writes to an idle
    /// walk, which could then stall or fail while the server is away for a while.
    fn should_save(&self) -> bool {
        self.count >= INDEX_BATCH_BLOB_THRESHOLD || self.created.elapsed() >= PERSISTENCE_STAGE_AGE
    }
}

impl<BE: DecryptWriteBackend> Indexer<BE> {
    #[cfg(any(test, feature = "verify-pipelines"))]
    pub fn new(be: BE) -> Self {
        Self::observed(be, Cancel::default())
    }

    /// An indexer that reports to the observer of `cancel`, if any.
    pub fn observed(be: BE, cancel: Cancel) -> Self {
        Self {
            be,
            pending: Mutex::new(PendingIndex::new(0)),
            upload: Mutex::new(()),
            cancel,
        }
    }

    fn report_pending(&self, pending: &PendingIndex) {
        if let Some(observer) = self.cancel.observer() {
            observer.index_pending(pending.count + pending.uploading);
        }
    }

    pub fn into_shared(self) -> SharedIndexer<BE> {
        SharedIndexer(Arc::new(self))
    }

    fn save(&self, force: bool) -> RusticResult<()> {
        let _upload = self.upload.lock().unwrap_or_else(PoisonError::into_inner);
        let mut batch = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            // Another writer may already have saved the pack that triggered this call.
            if !force && !pending.should_save() {
                return Ok(());
            }
            let uploading = pending.count;
            std::mem::replace(&mut *pending, PendingIndex::new(uploading))
        };

        // Only packs whose backend writes succeeded are added by the pack writers.
        if !batch.file.is_empty()
            && let Err(err) = self.be.save_file(&batch.file)
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            // Keep the original age and prepend the failed batch to packs written
            // during the upload. Finalization after the writers join can retry it.
            batch.file.packs.append(&mut pending.file.packs);
            batch.count += pending.count;
            *pending = batch;
            drop(pending);
            return Err(err);
        }
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.uploading = 0;
        self.report_pending(&pending);
        drop(pending);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, mpsc::channel},
        thread,
        time::Duration,
    };

    use super::*;
    use crate::{
        KeyOptions, Repository, RepositoryOptions,
        backend::{
            BackendFile, FileType, ReadBackend, WriteBackend,
            decrypt::{DecryptBackend, DecryptReadBackend, ListedFile},
            scripted::{Call, Reply, ScriptedBackend},
        },
        backends::LocalBackend,
        commands::config::ConfigOptions,
        crypto::{aespoly1305::Key, hasher::hash},
        error::{ErrorKind, RusticError},
        repofile::packfile::PackId,
    };

    fn test_indexer(
        dir: &hodd_test_fixture::TestDir,
    ) -> RusticResult<(Indexer<DecryptBackend<Key>>, Arc<LocalBackend>)> {
        let backend = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        let write_backend: Arc<dyn WriteBackend> = backend.clone();
        let repo = Repository::new(&RepositoryOptions::default(), write_backend)
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        Ok((Indexer::new(repo.dbe().clone()), backend))
    }

    /// Restic's development tree refuses an index file over 128 MiB.
    ///
    /// The bound is the one `parallelism::budget` gives: an upload that failed, merged with
    /// what was added meanwhile, each over the threshold by at most a pack from each writer.
    /// It cannot grow by a third batch, since a writer whose save fails ends (`Actor::new` in
    /// `blob::packer`). With more writers, or writers that go on after a failed save, this
    /// bound is wrong.
    #[test]
    fn the_largest_index_is_far_below_the_limit_of_coming_restic_releases() -> anyhow::Result<()> {
        use crate::{parallelism::budget::MAX_PENDING_INDEX_BLOBS, units::MIB_USIZE};

        let blobs = MAX_PENDING_INDEX_BLOBS;
        // Every blob in a pack of its own, with the longest numbers and timestamp.
        let mut pack = IndexPack {
            time: Some("2026-12-31T23:59:59.999999999Z".parse()?),
            size: Some(u32::MAX),
            ..IndexPack::default()
        };
        let max = std::num::NonZeroU32::MAX;
        pack.add(
            BlobId::default(),
            BlobType::Data,
            max.get(),
            max.get(),
            Some(max),
        );
        let entry = serde_json::to_vec(&pack)?.len() + 1;
        // The other half is left for the frame, encryption and data that does not compress.
        assert!(blobs * entry < 64 * MIB_USIZE, "{blobs} entries of {entry}");
        Ok(())
    }

    #[test]
    fn a_writer_can_append_during_an_upload() -> anyhow::Result<()> {
        assert_add_during_upload(false)
    }

    #[test]
    fn finalization_retries_a_failed_batch_alongside_concurrent_additions() -> anyhow::Result<()> {
        assert_add_during_upload(true)
    }

    fn assert_add_during_upload(fail_first: bool) -> anyhow::Result<()> {
        const TIMEOUT: Duration = Duration::from_secs(10);

        let dir = hodd_test_fixture::TestDir::new()?;
        let store = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        store.create()?;
        let (started, wait_for_start) = channel();
        let (release, wait_for_release) = channel();
        let gate = Mutex::new(Some((started, wait_for_release)));
        let write_store = store.clone();
        let scripted = ScriptedBackend::new(move |call| {
            let Call::Write(BackendFile::Index, id, bytes) = call else {
                panic!("unexpected backend call: {call:?}");
            };
            let first = gate.lock().unwrap().take();
            if let Some((started, wait_for_release)) = first {
                started.send(()).unwrap();
                wait_for_release.recv_timeout(TIMEOUT).unwrap();
                if fail_first {
                    return Err(RusticError::new(ErrorKind::Backend, "index write failed"));
                }
            }
            write_store.write_bytes(BackendFile::Index, id, bytes.clone())?;
            Ok(Reply::Written)
        })
        .with_call_count(2);
        let key = Key::from_keys(&[1; 32], &[2; 16], &[3; 16]);
        let reader = DecryptBackend::with_write_settings(store, key.clone(), None, false);
        let be = DecryptBackend::with_write_settings(Arc::new(scripted), key, None, false);
        let indexer = Indexer::new(be).into_shared();
        let ids = [
            PackId::from(hash(b"first pack")),
            PackId::from(hash(b"second pack")),
        ];
        let [mut first, second] = ids.map(|id| {
            let mut pack = IndexPack {
                id,
                ..IndexPack::default()
            };
            pack.add(BlobId::default(), BlobType::Data, 0, 32, None);
            pack
        });
        first
            .blobs
            .resize(INDEX_BATCH_BLOB_THRESHOLD, first.blobs[0]);

        thread::scope(|scope| -> anyhow::Result<()> {
            let first_add = scope.spawn(|| indexer.add(first));
            wait_for_start.recv_timeout(TIMEOUT)?;
            let (added, wait_for_add) = channel();
            let indexer = &indexer;
            let second_add = scope.spawn(move || added.send(indexer.add(second)).unwrap());
            let result = wait_for_add.recv_timeout(TIMEOUT);
            release.send(())?;
            second_add.join().unwrap();
            result??;
            assert_eq!(first_add.join().unwrap().is_err(), fail_first);
            Ok(())
        })?;

        // Finalization must save the second pack and retry the first only on failure.
        assert_eq!(
            reader.list(FileType::Index)?.len(),
            usize::from(!fail_first)
        );
        indexer.finalize()?;
        let mut saved = Vec::new();
        for file in reader.stream_all::<IndexFile>()? {
            let ListedFile::Read(_, index) = file? else {
                anyhow::bail!("expected a readable index");
            };
            saved.extend(index.packs.into_iter().map(|pack| pack.id));
        }
        assert_eq!(saved.len(), ids.len());
        assert!(ids.iter().all(|id| saved.contains(id)));
        Ok(())
    }

    #[test]
    fn finalizing_twice_does_not_write_the_same_packs_again() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (indexer, backend) = test_indexer(&dir)?;
        let indexes_before = backend.list_with_size(FileType::Index)?.len();
        let indexer = indexer.into_shared();
        let id = BlobId::default();
        let mut pack = IndexPack::default();
        pack.add(id, BlobType::Data, 0, 32, None);

        indexer.add(pack)?;
        assert!(indexer.pending_has(BlobType::Data, &id));
        indexer.finalize()?;
        assert!(!indexer.pending_has(BlobType::Data, &id));
        let indexes_after_first_finalize = backend.list_with_size(FileType::Index)?.len();
        assert_eq!(indexes_after_first_finalize, indexes_before + 1);

        indexer.finalize()?;
        assert_eq!(
            backend.list_with_size(FileType::Index)?.len(),
            indexes_after_first_finalize
        );
        Ok(())
    }

    #[test]
    fn flushes_at_blob_count_limit_and_starts_a_fresh_index() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (indexer, backend) = test_indexer(&dir)?;
        let indexer = indexer.into_shared();
        let before = backend.list_with_size(FileType::Index)?.len();
        let mut pack = IndexPack::default();
        pack.add(BlobId::default(), BlobType::Data, 0, 32, None);
        let blob = pack.blobs[0];
        pack.blobs.resize(INDEX_BATCH_BLOB_THRESHOLD - 1, blob);
        indexer.add(pack)?;
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before);

        let one_blob = IndexPack {
            blobs: vec![blob],
            ..IndexPack::default()
        };
        indexer.add(one_blob.clone())?;
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before + 1);
        {
            let pending = indexer.0.pending.lock().unwrap();
            assert!(pending.file.is_empty());
            assert_eq!(pending.count, 0);
        }

        indexer.add(one_blob)?;
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before + 1);
        assert_eq!(indexer.0.pending.lock().unwrap().count, 1);
        Ok(())
    }

    #[test]
    fn an_add_flushes_an_aged_index_and_refreshes_its_age() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (indexer, backend) = test_indexer(&dir)?;
        let indexer = indexer.into_shared();
        let before = backend.list_with_size(FileType::Index)?.len();
        indexer.add(IndexPack::default())?;
        let now = Instant::now();
        indexer.0.pending.lock().unwrap().created = now.checked_sub(PERSISTENCE_STAGE_AGE).unwrap();
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before);

        indexer.add(IndexPack::default())?;
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before + 1);
        let (empty, created) = {
            let pending = indexer.0.pending.lock().unwrap();
            (pending.file.is_empty(), pending.created)
        };
        assert!(empty);
        assert!(created >= now);

        indexer.add(IndexPack::default())?;
        assert_eq!(backend.list_with_size(FileType::Index)?.len(), before + 1);
        assert_eq!(indexer.0.pending.lock().unwrap().file.packs.len(), 1);
        Ok(())
    }
}
