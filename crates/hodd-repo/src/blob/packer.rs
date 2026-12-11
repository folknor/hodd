use std::{
    num::NonZeroU32,
    panic::resume_unwind,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{JoinHandle, scope},
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use crossbeam_channel::{Sender, bounded};
use integer_sqrt::IntegerSquareRoot;
use jiff::Timestamp;
use log::warn;
use pariter::IteratorExt;

use crate::{
    backend::{BytesList, FileType, decrypt::DecryptWriteBackend},
    blob::{BlobId, BlobType},
    crypto::{CryptoKey, hasher::hash_reader},
    error::{ErrorKind, RusticError, RusticResult},
    index::indexer::SharedIndexer,
    repofile::{
        configfile::ConfigFile,
        indexfile::IndexPack,
        packfile::{PackHeaderLength, PackHeaderRef, PackId},
        snapshotfile::SnapshotSummary,
    },
};

/// [`PackerErrorKind`] describes the errors that can be returned for a Packer
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum PackerErrorKind {
    /// Conversion from `{from}` to `{to}` failed: `{source}`
    Conversion {
        to: &'static str,
        from: &'static str,
        source: std::num::TryFromIntError,
    },
}

pub(crate) type PackerResult<T> = Result<T, Box<PackerErrorKind>>;

pub(super) mod constants {
    use std::time::Duration;

    /// Kilobyte in bytes
    pub(super) const KB: u32 = 1024;
    /// Megabyte in bytes
    pub(super) const MB: u32 = 1024 * KB;
    /// The absolute maximum size of a pack: including headers it should not exceed 4 GB
    pub(super) const MAX_SIZE: u32 = 4076 * MB;
    /// The maximum number of blobs in a pack
    pub(super) const MAX_COUNT: u32 = 10_000;
    /// The maximum age of a pack
    pub(super) const MAX_AGE: Duration = Duration::from_mins(5);
}

/// The pack sizer is responsible for computing the size of the pack file.
#[derive(Debug, Clone, Copy)]
pub struct PackSizer {
    /// The default size of a pack file.
    default_size: u32,
    /// The grow factor of a pack file.
    grow_factor: u32,
    /// The size limit of a pack file.
    size_limit: u32,
    /// The current size of a pack file.
    current_size: u64,
}

impl PackSizer {
    /// Creates a new `PackSizer` from a config file.
    ///
    /// # Arguments
    ///
    /// * `config` - The config file.
    /// * `blob_type` - The blob type.
    /// * `current_size` - The current size of the pack file.
    ///
    /// # Returns
    ///
    /// A new `PackSizer`.
    #[must_use]
    pub fn from_config(config: &ConfigFile, blob_type: BlobType, current_size: u64) -> Self {
        let (default_size, grow_factor, size_limit) = config.packsize(blob_type);
        Self {
            default_size,
            grow_factor,
            size_limit,
            current_size,
        }
    }

    /// Computes the size of the pack file.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn pack_size(&self) -> u32 {
        let size = if self.grow_factor == 0 {
            self.default_size
        } else {
            // The cast actually shouldn't pose any problems.
            // `current_size` is `u64`, the maximum value is `2^64-1`.
            // `isqrt(2^64-1) = 2^32-1` which fits into a `u32`. (@aawsome)
            self.current_size.integer_sqrt() as u32 * self.grow_factor + self.default_size
        };
        size.min(self.size_limit).min(constants::MAX_SIZE)
    }

    /// Adds the given size to the current size.
    ///
    /// # Arguments
    ///
    /// * `added` - The size to add
    ///
    /// # Panics
    ///
    /// * If the size is too large
    pub fn add_size(&mut self, added: u32) {
        self.current_size += u64::from(added);
    }
}

/// The `Packer` is responsible for packing blobs into pack files.
///
/// Only [`Packer::finalize`] saves the last, unfinished pack. A packer dropped without it
/// (a backup that failed elsewhere) aborts: blobs still in its pipeline are discarded,
/// packs queued for writing are not written, and the drop waits for a pack write
/// already in progress (and its index entry) before returning.
///
/// After a pack write fails, no later pack is written; the failure is returned by
/// [`Packer::finalize`]. [`Packer::add`] keeps accepting blobs until then.
#[allow(missing_debug_implementations)]
pub struct Packer {
    /// The sender to send blobs to the raw packer; `None` once closed.
    sender: Option<Sender<(Bytes, BlobId)>>,
    /// The packer thread; `None` once joined.
    thread: Option<JoinHandle<RusticResult<PackerStats>>>,
    /// Set when the packer is dropped without `finalize`.
    aborted: Arc<AtomicBool>,
}

impl Packer {
    /// Creates a new `Packer`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `blob_type` - The blob type.
    /// * `indexer` - The indexer to write to.
    /// * `config` - The config file.
    /// * `total_size` - The total size of the pack file.
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    /// * If converting the data length to u64 fails
    #[allow(clippy::unnecessary_wraps)]
    pub fn new<BE: DecryptWriteBackend>(
        be: BE,
        blob_type: BlobType,
        indexer: SharedIndexer<BE>,
        pack_sizer: PackSizer,
    ) -> RusticResult<Self> {
        let aborted = Arc::new(AtomicBool::new(false));
        let raw_packer = RwLock::new(RawPacker::new(
            be.clone(),
            blob_type,
            indexer.clone(),
            pack_sizer,
            aborted.clone(),
        ));

        let (tx, rx) = bounded(0);
        let thread_aborted = aborted.clone();
        let thread = std::thread::spawn(move || {
            let aborted = thread_aborted;
            // The scope joins the readahead workers, which drain `rx` until the sender is
            // closed (by `finalize` or `drop`), even after `try_for_each` stopped on an error.
            let status = scope(|scope| {
                rx.into_iter()
                    .readahead_scoped(scope)
                    // early check if id is already contained
                    .filter(|(_, id)| !indexer.read().unwrap().has(id))
                    .filter(|(_, id)| !raw_packer.read().unwrap().has(id))
                    .readahead_scoped(scope)
                    .parallel_map_scoped(scope, |(data, id): (Bytes, BlobId)| {
                        let (data, data_len, uncompressed_length) = be.process_data(&data)?;
                        Ok((data, id, u64::from(data_len), uncompressed_length))
                    })
                    .readahead_scoped(scope)
                    // check again if id is already contained
                    // TODO: We may still save duplicate blobs - the indexer is only updated when the packfile write has completed
                    .filter(|res| {
                        !res.as_ref()
                            .is_ok_and(|(_, id, _, _)| indexer.read().unwrap().has(id))
                    })
                    .try_for_each(|item: RusticResult<_>| -> RusticResult<()> {
                        // a dropped packer discards what is still in its pipeline
                        if aborted.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        let (data, id, data_len, ul) = item?;
                        raw_packer
                            .write()
                            .unwrap()
                            .add_raw(data.into(), &id, data_len, ul)
                    })
            });
            let mut raw_packer = raw_packer
                .into_inner()
                .expect("raw packer lock should not be poisoned");
            match status {
                Ok(()) if !aborted.load(Ordering::SeqCst) => raw_packer.finalize(),
                // Dropped: the unfinished pack is not saved; dropping `raw_packer` stops
                // and joins its writer.
                Ok(()) => Ok(PackerStats::default()),
                Err(err) => {
                    raw_packer.collect_writer_after_error();
                    Err(err)
                }
            }
        });

        Ok(Self {
            sender: Some(tx),
            thread: Some(thread),
            aborted,
        })
    }

    /// Adds the blob to the packfile
    ///
    /// # Arguments
    ///
    /// * `data` - The blob data
    /// * `id` - The blob id
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    pub fn add(&self, data: Bytes, id: BlobId) -> RusticResult<()> {
        let sender = self
            .sender
            .as_ref()
            .expect("the sender is only taken when the packer is consumed");
        sender.send((data, id)).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Sending crossbeam message failed: `id`: `{id}`",
                err,
            )
            .ask_report()
            .attach_context("id", id.to_hex().to_string())
        })?;
        Ok(())
    }

    /// Saves the unfinished pack, waits for every pack write and returns the stats.
    ///
    /// # Errors
    ///
    /// * The first error of the packer pipeline or of a pack write.
    ///
    /// # Panics
    ///
    /// * If the packer thread panicked (the panic is resumed).
    pub fn finalize(mut self) -> RusticResult<PackerStats> {
        drop(self.sender.take());
        let thread = self.thread.take().expect("finalize consumes the packer");
        thread.join().unwrap_or_else(|panic| resume_unwind(panic))
    }
}

impl Drop for Packer {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.aborted.store(true, Ordering::SeqCst);
        drop(self.sender.take());
        match thread.join() {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => warn!(
                "error in a packer dropped without finalize: {}",
                err.display_log()
            ),
            Err(panic) => {
                if !std::thread::panicking() {
                    resume_unwind(panic);
                }
            }
        }
    }
}

// TODO: add documentation!
#[derive(Default, Debug, Clone, Copy)]
pub struct PackerStats {
    /// The number of blobs added
    blobs: u64,
    /// The number of data blobs added
    data: u64,
    /// The number of packed data blobs added
    data_packed: u64,
}

impl PackerStats {
    /// Adds the stats to the summary
    ///
    /// # Arguments
    ///
    /// * `summary` - The summary to add to
    /// * `tpe` - The blob type
    ///
    /// # Panics
    ///
    /// * If the blob type is invalid
    pub fn apply(self, summary: &mut SnapshotSummary, tpe: BlobType) {
        summary.data_added += self.data;
        summary.data_added_packed += self.data_packed;
        match tpe {
            BlobType::Tree => {
                summary.tree_blobs += self.blobs;
                summary.data_added_trees += self.data;
                summary.data_added_trees_packed += self.data_packed;
            }
            BlobType::Data => {
                summary.data_blobs += self.blobs;
                summary.data_added_files += self.data;
                summary.data_added_files_packed += self.data_packed;
            }
        }
    }
}

/// The `RawPacker` is responsible for packing blobs into pack files.
///
/// # Type Parameters
///
/// * `BE` - The backend type.
#[allow(missing_debug_implementations, clippy::module_name_repetitions)]
pub(crate) struct RawPacker<BE: DecryptWriteBackend> {
    /// The basic packer
    basic: BasicPacker,
    /// The backend to write to.
    be: BE,
    /// The actor to write the pack file; `None` once collected.
    file_writer: Option<Actor>,
    /// Set when the owning packer is dropped without `finalize`.
    aborted: Arc<AtomicBool>,
}

impl<BE: DecryptWriteBackend> RawPacker<BE> {
    /// Creates a new `RawPacker`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `blob_type` - The blob type.
    /// * `indexer` - The indexer to write to.
    /// * `config` - The config file.
    /// * `total_size` - The total size of the pack file.
    fn new(
        be: BE,
        blob_type: BlobType,
        indexer: SharedIndexer<BE>,
        pack_sizer: PackSizer,
        aborted: Arc<AtomicBool>,
    ) -> Self {
        let file_writer = Some(Actor::new(
            FileWriterHandle {
                be: be.clone(),
                indexer,
                cacheable: blob_type.is_cacheable(),
            },
            1,
            aborted.clone(),
        ));

        Self {
            basic: BasicPacker::new(blob_type, pack_sizer),
            be,
            file_writer,
            aborted,
        }
    }

    /// Saves the packfile and returns the stats
    ///
    /// # Errors
    ///
    /// * If the packfile could not be saved
    fn finalize(&mut self) -> RusticResult<PackerStats> {
        if !self.basic.is_empty() {
            self.save()?;
        }

        // a successful send says nothing about the write: the writer is always collected
        if let Some(writer) = self.file_writer.take() {
            writer.finalize()?;
        }

        Ok(self.basic.take_stats())
    }

    /// Stops and joins the writer after the packing stage failed, logging a writer error
    /// the packing error that is returned instead would hide.
    fn collect_writer_after_error(&mut self) {
        if let Some(writer) = self.file_writer.take()
            && let Err(err) = writer.finalize()
        {
            warn!(
                "pack writer error after a packer error: {}",
                err.display_log()
            );
        }
    }

    /// The error to return when the writer no longer accepts packs: its own error if it
    /// failed, nothing if it stopped because the packer was dropped.
    fn writer_gone(&mut self) -> RusticResult<()> {
        let result = self.file_writer.take().map_or(Ok(()), Actor::finalize);
        match result {
            Err(err) => Err(err),
            Ok(()) if self.aborted.load(Ordering::SeqCst) => Ok(()),
            Ok(()) => Err(RusticError::new(
                ErrorKind::Internal,
                "The pack writer stopped without an error before the packer was finalized.",
            )
            .ask_report()),
        }
    }

    /// Adds the already compressed/encrypted blob to the packfile without any check
    ///
    /// # Arguments
    ///
    /// * `data` - The blob data
    /// * `id` - The blob id
    /// * `data_len` - The length of the blob data
    /// * `uncompressed_length` - The length of the blob data before compression
    /// * `size_limit` - The size limit for the pack file
    ///
    /// # Errors
    ///
    /// * If converting the data length to u64 fails
    fn add_raw(
        &mut self,
        data: Bytes,
        id: &BlobId,
        data_len: u64,
        uncompressed_length: Option<NonZeroU32>,
    ) -> RusticResult<()> {
        self.basic
            .add_raw(data, id, data_len, uncompressed_length)?;

        if self.basic.should_save() {
            self.save()?;
        }
        Ok(())
    }

    /// Saves the packfile
    ///
    /// # Errors
    ///
    /// If the header could not be written
    ///
    /// # Errors
    ///
    /// * If converting the header length to u32 fails
    /// * If the header could not be written
    fn save(&mut self) -> RusticResult<()> {
        // write header
        let data = self.basic.header_bytes()?;
        // encrypt and write to pack file
        let data = self.be.key().encrypt_data(&data)?.into();
        self.basic.write_header(data)?;

        // write file to backend; hashing here overlaps with the writer's previous write
        let (file, index) = self.basic.take_data();
        let id = PackId::from(
            hash_reader(file.clone().reader()).expect("reading from memory cannot fail"),
        );
        let sent = self
            .file_writer
            .as_ref()
            .is_some_and(|writer| writer.send((file, id, index)));
        if sent { Ok(()) } else { self.writer_gone() }
    }

    fn has(&self, id: &BlobId) -> bool {
        self.basic.has(id)
    }
}

/// The `BasicPacker` is responsible for packing blobs into pack files. It is a basic version providing the functionality without any I/O or encryption involved
#[allow(missing_debug_implementations, clippy::module_name_repetitions)]
#[derive(Debug)]
pub(crate) struct BasicPacker {
    /// The blob type to pack.
    blob_type: BlobType,
    /// The file to write to
    file: BytesList,
    /// The size of the file
    size: u32,
    /// The number of blobs in the pack
    count: u32,
    /// The time the pack was created
    created: SystemTime,
    /// The index of the pack
    index: IndexPack,
    /// The pack sizer
    pack_sizer: PackSizer,
    /// The packer stats
    stats: PackerStats,
}

impl BasicPacker {
    /// Creates a new `RawPacker`.
    ///
    /// # Arguments
    ///
    /// * `blob_type` - The blob type.
    /// * `pack_sizer` - pack sizer to use
    pub fn new(blob_type: BlobType, pack_sizer: PackSizer) -> Self {
        Self {
            blob_type,
            file: BytesList::default(),
            size: 0,
            count: 0,
            created: SystemTime::now(),
            index: IndexPack::default(),
            pack_sizer,
            stats: PackerStats::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Writes the given data to the packfile.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to write.
    ///
    /// # Returns
    ///
    /// The number of bytes written.
    fn write_data(&mut self, data: Bytes) -> PackerResult<u32> {
        let len = data
            .len()
            .try_into()
            .map_err(|err| PackerErrorKind::Conversion {
                to: "u32",
                from: "usize",
                source: err,
            })?;
        self.file.add(data);
        self.size += len;
        Ok(len)
    }

    /// Adds the already compressed/encrypted blob to the packfile without any check
    ///
    /// # Arguments
    ///
    /// * `data` - The blob data
    /// * `id` - The blob id
    /// * `data_len` - The length of the blob data
    /// * `uncompressed_length` - The length of the blob data before compression
    ///
    /// # Errors
    ///
    /// * If converting the data length to u64 fails
    pub fn add_raw(
        &mut self,
        data: Bytes,
        id: &BlobId,
        data_len: u64,
        uncompressed_length: Option<NonZeroU32>,
    ) -> RusticResult<()> {
        if self.has(id) {
            return Ok(());
        }
        self.stats.blobs += 1;

        self.stats.data += data_len;

        let data_len_packed: u64 = data.len().try_into().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to convert data length `{length}` to u64.",
                err,
            )
            .attach_context("length", data.len().to_string())
        })?;

        self.stats.data_packed += data_len_packed;

        let offset = self.size;

        let len = self.write_data(data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to write data to packfile for blob `{id}`.",
                err,
            )
            .attach_context("id", id.to_string())
            .attach_context("data_length_packed", data_len_packed.to_string())
        })?;

        self.index
            .add(*id, self.blob_type, offset, len, uncompressed_length);
        self.count += 1;

        Ok(())
    }

    pub fn should_save(&self) -> bool {
        let size_limit = self.pack_sizer.pack_size();

        // check if PackFile needs to be saved
        let elapsed = self.created.elapsed().unwrap_or_else(|err| {
            warn!("couldn't get elapsed time from system time: {err:?}");
            Duration::ZERO
        });

        self.count >= constants::MAX_COUNT
            || self.size >= size_limit
            || elapsed >= constants::MAX_AGE
    }

    pub fn header_bytes(&self) -> RusticResult<Bytes> {
        PackHeaderRef::from_index_pack(&self.index)
            .to_binary()
            .map_err(|err| -> Box<RusticError> {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Failed to convert pack header `{index_pack_id}` to binary representation.",
                    err,
                )
                .attach_context("index_pack_id", self.index.id.to_string())
            })
            .map(Into::into)
    }

    /// Writes the already encrypted header to the packfile
    ///
    /// # Errors
    ///
    /// * If converting the header length to u32 fails
    /// * If the header could not be written
    pub fn write_header(&mut self, header: Bytes) -> RusticResult<()> {
        let headerlen: u32 = header.len().try_into().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to convert header length `{length}` to u32.",
                err,
            )
            .attach_context("length", header.len().to_string())
        })?;

        // write header to pack file
        _ = self.write_data(header).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to write header with length `{length}` to packfile.",
                err,
            )
            .attach_context("length", headerlen.to_string())
        })?;

        // convert header length to binary representation
        let binary_repr = PackHeaderLength::from_u32(headerlen)
            .to_binary()
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Failed to convert header length `{length}` to binary representation.",
                    err,
                )
                .attach_context("length", headerlen.to_string())
            })?;

        // finally write length of header unencrypted to pack file
        _ = self.write_data(binary_repr.into()).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to write header length `{length}` to packfile.",
                err,
            )
            .attach_context("length", headerlen.to_string())
        })?;

        Ok(())
    }

    /// Saves the packfile
    ///
    /// # Errors
    ///
    /// If the header could not be written
    ///
    /// # Errors
    ///
    /// * If converting the header length to u32 fails
    /// * If the header could not be written
    pub fn take_data(&mut self) -> (BytesList, IndexPack) {
        self.size = 0;
        self.pack_sizer.add_size(self.index.pack_size());
        self.count = 0;
        self.created = SystemTime::now();
        (
            std::mem::take(&mut self.file),
            std::mem::take(&mut self.index),
        )
    }

    pub fn take_stats(&mut self) -> PackerStats {
        std::mem::take(&mut self.stats)
    }

    pub fn has(&self, id: &BlobId) -> bool {
        self.index.blobs.iter().any(|b| &b.id == id)
    }
}

// TODO: add documentation
/// # Type Parameters
///
/// * `BE` - The backend type.
#[derive(Clone)]
pub(crate) struct FileWriterHandle<BE: DecryptWriteBackend> {
    /// The backend to write to.
    be: BE,
    /// The shared indexer containing the backend.
    indexer: SharedIndexer<BE>,
    /// Whether the file is cacheable.
    cacheable: bool,
}

impl<BE: DecryptWriteBackend> FileWriterHandle<BE> {
    // TODO: add documentation
    fn process(&self, load: (BytesList, PackId, IndexPack)) -> RusticResult<IndexPack> {
        let (file, id, mut index) = load;
        index.id = id;
        self.be
            .write_bytes(FileType::Pack, &id, self.cacheable, file)?;
        index.time = Some(Timestamp::now());
        Ok(index)
    }

    fn index(&self, index: IndexPack) -> RusticResult<()> {
        self.indexer.write().unwrap().add(index)?;
        Ok(())
    }
}

/// The pack writer: writes the packs a [`RawPacker`] saves, in order, on its own thread.
pub(crate) struct Actor {
    /// The queue of packs to write; `None` once closed.
    sender: Option<Sender<(BytesList, PackId, IndexPack)>>,
    /// The writer thread; `None` once joined.
    thread: Option<JoinHandle<RusticResult<()>>>,
}

impl Actor {
    /// Creates a new `Actor`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    ///
    /// # Arguments
    ///
    /// * `fwh` - The file writer handle.
    /// * `queue_len` - The length of the queue.
    /// * `aborted` - Set when the owning packer is dropped without `finalize`.
    fn new<BE: DecryptWriteBackend>(
        fwh: FileWriterHandle<BE>,
        queue_len: usize,
        aborted: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = bounded::<(BytesList, PackId, IndexPack)>(queue_len);

        // One pack at a time: write it, index it, then take the next. The loop owns `rx`,
        // so stopping at the first error (or at an abort) drops it and the packer's next
        // send fails at once instead of queueing packs that would never be written.
        let thread = std::thread::spawn(move || -> RusticResult<()> {
            for load in rx {
                // the admission point: a dropped packer finishes only the write in progress
                if aborted.load(Ordering::SeqCst) {
                    break;
                }
                let index = fwh.process(load)?;
                fwh.index(index)?;
            }
            Ok(())
        });

        Self {
            sender: Some(tx),
            thread: Some(thread),
        }
    }

    /// Sends the given pack to the writer; `false` if the writer has stopped.
    fn send(&self, load: (BytesList, PackId, IndexPack)) -> bool {
        self.sender
            .as_ref()
            .is_some_and(|sender| sender.send(load).is_ok())
    }

    /// Closes the queue, waits for the queued writes and returns the writer's result.
    ///
    /// # Errors
    ///
    /// * The first error of a pack write or of indexing a written pack.
    ///
    /// # Panics
    ///
    /// * If the writer thread panicked (the panic is resumed).
    fn finalize(mut self) -> RusticResult<()> {
        drop(self.sender.take());
        let thread = self.thread.take().expect("finalize consumes the actor");
        thread.join().unwrap_or_else(|panic| resume_unwind(panic))
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        drop(self.sender.take());
        match thread.join() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("pack writer error: {}", err.display_log()),
            Err(panic) => {
                if !std::thread::panicking() {
                    resume_unwind(panic);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::AtomicUsize,
        thread::sleep,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        backend::{ReadBackend, WriteBackend, decrypt::DecryptBackend},
        crypto::{aespoly1305::Key, hasher::hash},
        id::Id,
        index::indexer::Indexer,
    };

    /// A store that counts pack writes, each taking `delay`, and fails them if `fail`.
    #[derive(Default)]
    struct PackStore {
        delay: Duration,
        fail: bool,
        started: AtomicUsize,
        done: AtomicUsize,
    }

    impl PackStore {
        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn done(&self) -> usize {
            self.done.load(Ordering::SeqCst)
        }
    }

    impl ReadBackend for PackStore {
        fn location(&self) -> String {
            "test".to_string()
        }

        fn list_with_size(&self, _tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            Ok(Vec::new())
        }

        fn read_full(&self, _tpe: FileType, _id: &Id) -> RusticResult<Bytes> {
            Err(RusticError::new(ErrorKind::Backend, "not readable"))
        }

        fn read_partial(
            &self,
            _tpe: FileType,
            _id: &Id,
            _cacheable: bool,
            _offset: u32,
            _length: u32,
        ) -> RusticResult<Bytes> {
            Err(RusticError::new(ErrorKind::Backend, "not readable"))
        }
    }

    impl WriteBackend for PackStore {
        fn write_bytes(
            &self,
            tpe: FileType,
            _id: &Id,
            _cacheable: bool,
            _content: BytesList,
        ) -> RusticResult<()> {
            if tpe != FileType::Pack {
                return Ok(());
            }
            _ = self.started.fetch_add(1, Ordering::SeqCst);
            sleep(self.delay);
            _ = self.done.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(RusticError::new(ErrorKind::Backend, "pack write failed"));
            }
            Ok(())
        }

        fn write_new(&self, _tpe: FileType, _id: &Id, _content: Bytes) -> RusticResult<()> {
            Ok(())
        }

        fn remove(&self, _tpe: FileType, _id: &Id, _cacheable: bool) -> RusticResult<()> {
            Ok(())
        }
    }

    type TestIndexer = SharedIndexer<DecryptBackend<Key>>;

    /// A data packer on `store` whose packs are saved once they reach 1000 bytes.
    fn packer(store: &Arc<PackStore>) -> (Packer, TestIndexer) {
        let be = DecryptBackend::new(store.clone(), Key::new());
        let indexer = Indexer::new(be.clone()).into_shared();
        let sizer = PackSizer {
            default_size: 1000,
            grow_factor: 0,
            size_limit: 1000,
            current_size: 0,
        };
        let packer = Packer::new(be, BlobType::Data, indexer.clone(), sizer).unwrap();
        (packer, indexer)
    }

    /// A blob of `len` bytes; one of 2000 fills a pack on its own.
    fn blob(i: usize, len: usize) -> (Bytes, BlobId) {
        let data: Vec<u8> = (0..len)
            .map(|j| u8::try_from((i * 7 + j) % 251).unwrap())
            .collect();
        let id = BlobId::from(hash(&data));
        (data.into(), id)
    }

    #[test]
    fn finalize_saves_the_unfinished_pack() {
        let store = Arc::new(PackStore::default());
        let (packer, indexer) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        _ = packer.finalize().unwrap();
        assert_eq!(store.done(), 1);
        assert!(indexer.read().unwrap().has(&id));
    }

    #[test]
    fn a_dropped_packer_saves_no_unfinished_pack() {
        let store = Arc::new(PackStore::default());
        let (packer, _) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        drop(packer);
        assert_eq!(store.started(), 0);
    }

    #[test]
    fn no_pack_write_starts_after_a_failed_one() {
        let store = Arc::new(PackStore {
            fail: true,
            ..PackStore::default()
        });
        let (packer, _) = packer(&store);
        for i in 0..10 {
            let (data, id) = blob(i, 2000);
            packer.add(data, id).unwrap();
        }
        let err = packer.finalize().unwrap_err();
        assert!(err.to_string().contains("pack write failed"), "{err}");
        assert_eq!(store.started(), 1);
    }

    #[test]
    fn finalize_returns_the_failure_of_the_last_pack_write() {
        let store = Arc::new(PackStore {
            fail: true,
            ..PackStore::default()
        });
        let (packer, _) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        // the send of the last pack succeeds; only joining the writer reports the failure
        let err = packer.finalize().unwrap_err();
        assert!(err.to_string().contains("pack write failed"), "{err}");
        assert_eq!(store.started(), 1);
    }

    #[test]
    fn dropping_a_packer_finishes_the_write_in_progress_and_skips_queued_ones() {
        let store = Arc::new(PackStore {
            delay: Duration::from_secs(1),
            ..PackStore::default()
        });
        let (packer, indexer) = packer(&store);
        // The pipeline hands blobs on in batches, so keep adding full packs until a write
        // has started; the rest are queued for the writer or still in the pipeline. With
        // a one-second write, the first is still in progress when the packer is dropped.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ids = Vec::new();
        while store.started() == 0 {
            assert!(Instant::now() < deadline, "no pack write started");
            let (data, id) = blob(ids.len(), 2000);
            packer.add(data, id).unwrap();
            ids.push(id);
            sleep(Duration::from_millis(5));
        }
        assert!(ids.len() > 1, "no full pack besides the one being written");
        drop(packer);
        assert_eq!(
            store.done(),
            1,
            "the drop returned before the write finished"
        );
        // nothing was left running to start another write
        sleep(Duration::from_millis(1500));
        assert_eq!(store.started(), 1);
        assert!(indexer.read().unwrap().has(&ids[0]));
    }
}
