use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result};
use bytes::Bytes;

use crate::blob::BlobId;
use crate::{
    BackendFile, BlobType, BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError,
    RusticResult, WriteBackend,
    backend::decrypt::{DecryptReadBackend, ListedFile},
    backends::LocalBackend,
    index::{IndexEntry, binarysorted::IndexCollector},
    repofile::indexfile::IndexFile,
};

use super::{Event, Fault, PACK_FAILURE, PACK_WRITER_QUEUE, Probe, WRITER_PANIC};

pub(super) type Locations = BTreeMap<(BlobType, BlobId), Vec<IndexEntry>>;
pub(super) type Blobs = BTreeSet<(BlobType, BlobId)>;

#[derive(Debug)]
pub(super) struct PackWrite {
    pub(super) kind: BlobType,
    pub(super) id: Id,
    pub(super) published: bool,
}

#[derive(Debug)]
pub(super) struct Store {
    inner: LocalBackend,
    control: Mutex<Option<(Fault, Arc<Probe>)>>,
}

impl Store {
    pub(super) fn new(path: &Path) -> Result<Self> {
        let inner = LocalBackend::new(path.to_str().context("non-Unicode repository path")?);
        Ok(Self {
            inner,
            control: Mutex::new(None),
        })
    }

    pub(super) fn arm(&self, fault: Fault, probe: Arc<Probe>) {
        *self.control.lock().unwrap_or_else(PoisonError::into_inner) = Some((fault, probe));
    }

    pub(super) fn disarm(&self) {
        *self.control.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn data_write(fault: Fault, first: bool, probe: &Probe) -> RusticResult<()> {
        if fault == Fault::SlowWriter && first {
            // One pack is in this write and the queue fills behind it. A further
            // submission is made before send(), which can proceed once we release.
            probe.wait("slow-writer: waiting for writer queue pressure", |state| {
                state.data_writer_submissions > 1 + PACK_WRITER_QUEUE
            });
            probe.mark(Event::SlowWriterReleased);
        }
        if matches!(fault, Fault::PackWrite | Fault::FinalWrite) {
            return Err(RusticError::new(ErrorKind::Backend, PACK_FAILURE));
        }
        if fault == Fault::WriterPanic {
            std::panic::panic_any(WRITER_PANIC);
        }
        Ok(())
    }
}

pub(super) fn read_index(backend: &impl DecryptReadBackend) -> Result<(IndexCollector, Locations)> {
    let mut collector = IndexCollector::new();
    let mut blobs = Locations::new();
    for result in backend.stream_all::<IndexFile>()? {
        let index = match result? {
            ListedFile::Read(_, index) => index,
            ListedFile::Unreadable(_, error) => return Err(error.into()),
        };
        for pack in &index.packs {
            for blob in &pack.blobs {
                blobs
                    .entry((blob.tpe, blob.id))
                    .or_default()
                    .push(IndexEntry {
                        pack: pack.id,
                        blob_type: blob.tpe,
                        location: blob.location,
                    });
            }
        }
        collector.extend(index.packs);
    }
    Ok((collector, blobs))
}

impl ReadBackend for Store {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, kind: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.inner.list_with_size(kind)
    }

    fn read_full_at_most(&self, kind: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.inner.read_full_at_most(kind, id, limit)
    }

    fn read_partial(
        &self,
        kind: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.inner.read_partial(kind, id, offset, length)
    }
}

impl WriteBackend for Store {
    fn create(&self) -> RusticResult<()> {
        self.inner.create()
    }

    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        let control = self
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (BackendFile::Pack(kind), Some((fault, probe))) = (file, control) else {
            return self.inner.write_bytes(file, id, content);
        };
        // The writer calls the backend directly after admitting a pack. Record the
        // attempt before a fault can return or unwind, and publication after success.
        let (attempt, first_data_write) = probe.update(|state| {
            let attempt = state.pack_writes.len();
            state.pack_writes.push(PackWrite {
                kind,
                id: *id,
                published: false,
            });
            if kind == BlobType::Data {
                state
                    .data_writes_after_walk
                    .push(state.events.contains(&Event::WalkFinished));
            }
            (attempt, state.data_writes_after_walk.len() == 1)
        });
        if kind == BlobType::Data {
            Self::data_write(fault, first_data_write, &probe)?;
        }
        self.inner.write_bytes(file, id, content)?;
        probe.update(|state| state.pack_writes[attempt].published = true);
        Ok(())
    }

    fn write_new(&self, kind: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.inner.write_new(kind, id, content)
    }

    fn remove(&self, kind: FileType, id: &Id) -> RusticResult<()> {
        self.inner.remove(kind, id)
    }
}
