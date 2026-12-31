use std::{
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroUsize, TryFromIntError},
    panic::resume_unwind,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{Builder, JoinHandle},
    time::Instant,
};

use bytes::Bytes;
use log::debug;

use crate::{
    backend::{BackendFile, BytesList, decrypt::DecryptWriteBackend},
    blob::{BlobId, BlobType},
    crypto::CryptoKey,
    error::{ErrorKind, RusticError, RusticResult},
    index::indexer::SharedIndexer,
    observe::{Observer, Stage, Ticketed, Work},
    parallelism::budget::{PERSISTENCE_STAGE_AGE, RENDEZVOUS_CAPACITY},
    repofile::{
        indexfile::IndexPack,
        packfile::{PackHeaderLength, PackHeaderRef, PackId},
        snapshotfile::SnapshotSummary,
    },
    units::MIB_U32,
};

/// Maximum blobs in one pack. The limit is checked on admission.
pub(crate) const PACK_BLOB_LIMIT: u32 = 10_000;

/// Bounds hodd's own memory use. `BasicPacker` assembles each pack in a `BytesList`,
/// so a target approaching 4 GiB would let one pack hold that much memory. The
/// 128 MiB ceiling matches restic v0.20.0's largest writer target (`MaxPackSize`,
/// enforced by `New` in `internal/repository/repository.go` for `--pack-size`).
/// This stays within the range stock restic writes and bounds its whole-pack reads
/// of hodd's output. A pack can exceed its target by one blob plus its header.
///
/// Stock restic can read larger packs. Its `Config` in `internal/restic/config.go`
/// has only `version`, `id` and `chunker_polynomial`, so it ignores the pack sizing
/// fields rustic and hodd store. The format limits are 32-bit blob offsets and
/// lengths (`Index.store` in `internal/repository/index/index.go`) and a 16 MiB
/// encrypted header (`readRecords` in `internal/repository/pack/pack.go`).
///
/// For `check --read-data`, `Checker.ReadPacks` and `checkPackInner` in
/// `internal/repository/checker.go` stream through a hashing reader and a 4 MiB
/// buffered reader, decoding one blob at a time. Prune's `repack` in
/// `internal/repository/repack.go` and restore's `fileRestorer.downloadBlobs` in
/// `internal/restorer/filerestorer.go` use `streamPack` and `streamPackPart` in
/// `internal/repository/repository.go`. They split ranges before adding a blob
/// would make a range reach 32 MiB (twice `DefaultPackSize`), with at least one
/// blob per range. Whole-pack reads through `Repository.LoadRaw` in
/// `internal/repository/raw.go` are used by `cat pack` (`runCat` in
/// `cmd/restic/cmd_cat.go`), `repair packs` (`runRepairPacks` in
/// `cmd/restic/cmd_repair_packs.go`) and the debug-only `ExaminePack` in
/// `internal/repository/debug.go`.
///
/// A stored limit gives permission to grow up to it. Clamping it at parse time
/// keeps writes within that permission and lets hodd open valid repositories
/// created by tools that allow larger targets.
pub(crate) const PACK_TARGET_CEILING: u32 = 128 * MIB_U32;

/// One blob type's resolved pack sizing, parsed from the repository config.
///
/// The effective limit is the smaller of the stored limit and
/// [`PACK_TARGET_CEILING`], and the base is capped at that limit, so the target is the
/// same at every repository size as capping the grown target would give.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PackSizing {
    /// The target of an empty repository.
    base: u32,
    /// The factor multiplied by the square root of the bytes already stored.
    grow_factor: u32,
    /// The effective target ceiling, at most [`PACK_TARGET_CEILING`].
    limit: u32,
}

impl PackSizing {
    /// Resolves stored values. `field` names the config's pack fields in errors.
    ///
    /// A stored limit allows any smaller target, so clamp it to
    /// [`PACK_TARGET_CEILING`] to bound the memory used by `BasicPacker`. This
    /// preserves access to valid repositories created with higher limits.
    ///
    /// # Errors
    ///
    /// * If the base size or the size limit is zero: every blob would close its own pack.
    pub(crate) fn resolve(
        base: u32,
        grow_factor: u32,
        limit: u32,
        field: &'static str,
    ) -> RusticResult<Self> {
        if base == 0 || limit == 0 {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "The repository's `{field}` pack size and size limit must be above zero.",
            )
            .attach_context("field", field));
        }
        let limit = limit.min(PACK_TARGET_CEILING);
        Ok(Self {
            base: base.min(limit),
            grow_factor,
            limit,
        })
    }
}

/// The pack sizer is responsible for computing the size of the pack file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PackSizer {
    /// The repository's sizing for this blob type.
    sizing: PackSizing,
    /// The bytes of this blob type already stored.
    current_size: u64,
}

impl PackSizer {
    /// A sizer for a repository already holding `current_size` bytes of the blob type.
    #[must_use]
    pub fn new(sizing: PackSizing, current_size: u64) -> Self {
        Self {
            sizing,
            current_size,
        }
    }

    /// Computes the size of the pack file.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, reason = "at most the u32 limit")]
    pub fn pack_size(&self) -> u32 {
        let PackSizing {
            base,
            grow_factor,
            limit,
        } = self.sizing;
        let size = self
            .current_size
            .isqrt()
            .saturating_mul(u64::from(grow_factor))
            .saturating_add(u64::from(base));
        size.min(u64::from(limit)) as u32
    }

    /// Adds the given size to the current size.
    pub fn add_size(&mut self, added: u32) {
        self.current_size = self.current_size.saturating_add(u64::from(added));
    }
}

/// A cloneable stop signal for one archive.
///
/// Pass a clone to [`crate::BackupOptions::cancellation`] and call [`Self::cancel`]
/// from any thread to request a cooperative stop. Use a fresh handle for each archive.
#[derive(Clone, Debug, Default)]
pub struct ArchiveCancellation(Arc<AtomicBool>);

impl ArchiveCancellation {
    /// Requests a stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether a stop has been requested, including by an archive failure.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The stop signal of one backup, shared by its packers, its file archiver and its
/// archive loop.
///
/// The first fatal error is recorded where it happens ([`Cancel::fail`]): in a pack
/// writer, in a packer's compression stage, in the tree archiver. Recording sets the
/// flag every stage checks, so the backup stops reading its source instead of reading it
/// to the end, and errors that only follow from the stop carry no cause of their own (a
/// stopped stage returns [`Cancelled`] or [`Cancel::stopped`]). The backup returns the
/// recorded cause ([`Cancel::take_cause`]) once every stage has been joined.
///
/// It also carries the backup's observer, if any ([`Cancel::with_cancellation`]): every stage
/// that holds the stop signal reports to the same one.
#[derive(Clone, Default)]
pub(crate) struct Cancel(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    /// Shared with an external caller when cancellation is enabled.
    flag: ArchiveCancellation,
    /// The first recorded error.
    cause: Mutex<Option<Box<RusticError>>>,
    /// The backup's observer.
    observer: Option<Arc<dyn Observer>>,
}

/// The message of [`Cancel::stopped`].
const STOPPED: &str = "The backup was cancelled.";

/// A stage stopped because the backup was cancelled. Fatal causes are recorded in [`Cancel`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cancelled;

impl Cancel {
    /// A stop signal for a backup watched by `observer`; `None` watches nothing.
    #[cfg(any(test, feature = "bench-harness"))]
    pub(crate) fn observed(observer: Option<Arc<dyn Observer>>) -> Self {
        Self::with_cancellation(observer, ArchiveCancellation::default())
    }

    pub(crate) fn with_cancellation(
        observer: Option<Arc<dyn Observer>>,
        flag: ArchiveCancellation,
    ) -> Self {
        Self(Arc::new(CancelState {
            flag,
            observer,
            cause: Mutex::default(),
        }))
    }

    /// The backup's observer, if any.
    pub(crate) fn observer(&self) -> Option<&dyn Observer> {
        self.0.observer.as_deref()
    }

    /// The joining thread resumes the panic. Stop other stages without
    /// manufacturing a backup error or replacing a recorded cause.
    pub(crate) fn stop_for_panic(&self) {
        self.0.flag.cancel();
    }

    /// Whether the backup has been stopped.
    pub(crate) fn is_set(&self) -> bool {
        let stopped = self.0.flag.is_cancelled();
        if stopped && let Some(observer) = self.observer() {
            observer.cancel_observed(Instant::now());
        }
        stopped
    }

    /// Records `err` as the cause unless one is recorded already, and stops the backup.
    pub(crate) fn fail(&self, err: Box<RusticError>) {
        // a stage passing the stop on is not another error
        if self.is_set() && err.kind() == ErrorKind::Stopped {
            return;
        }
        let mut cause = self.0.cause.lock().unwrap_or_else(PoisonError::into_inner);
        let (recorded, secondary) = if cause.is_none() {
            *cause = Some(err);
            (Some(Instant::now()), None)
        } else {
            (None, Some(err))
        };
        drop(cause);
        if let Some(err) = secondary {
            // The recorded cause carries the detail. A later error is usually its echo.
            debug!("error after the backup was stopped: {:?}", err.kind());
        }
        // the instant is the recording's, whenever this callback runs
        if let (Some(at), Some(observer)) = (recorded, self.observer()) {
            observer.cancel_recorded(at);
        }
        // Publish this stop after recording the cause.
        self.0.flag.cancel();
    }

    /// Records `err` (see [`Cancel::fail`]) and returns the error a stopped stage returns.
    #[allow(
        clippy::unnecessary_box_returns,
        reason = "RusticResult boxes its error"
    )]
    pub(crate) fn record(&self, err: Box<RusticError>) -> Box<RusticError> {
        self.fail(err);
        Self::stopped()
    }

    /// Takes the recorded cause. Call it only once every stage that records is joined.
    pub(crate) fn take_cause(&self) -> Option<Box<RusticError>> {
        self.0
            .cause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The error returned by a stage that stopped because of a recorded cause.
    #[allow(
        clippy::unnecessary_box_returns,
        reason = "RusticResult boxes its error"
    )]
    pub(crate) fn stopped() -> Box<RusticError> {
        RusticError::new(ErrorKind::Stopped, STOPPED)
    }
}

/// The number of packs buffered in each writer's channel.
pub(crate) const PACK_WRITER_QUEUE: usize = 1;

/// The `Packer` is responsible for packing blobs into pack files.
///
/// Only [`Packer::finalize`] saves the last, unfinished pack. A packer dropped without it
/// (a backup that failed elsewhere) aborts: blobs still in its pipeline are discarded,
/// packs queued for writing are not written, and the drop waits for a pack write
/// already in progress and its registration with the shared indexer before returning.
///
/// A failure in the packer (compression, a pack write, indexing a written pack) is
/// recorded in its [`Cancel`] when it happens. From then on no pack write starts,
/// [`Packer::add`] returns [`Cancelled`], and [`Packer::finalize`] returns
/// [`Cancel::stopped`]; the cause is taken from the `Cancel`. The same holds when another
/// stage of the backup records a failure.
#[allow(missing_debug_implementations)]
pub struct Packer {
    /// The sender to send blobs to the raw packer; `None` once closed.
    sender: Option<SyncSender<Work<(Bytes, BlobId)>>>,
    /// The stage its blobs are reported under.
    stage: Stage,
    /// The packer thread; `None` once joined.
    thread: Option<JoinHandle<RusticResult<PackerStats>>>,
    /// Set when the packer is dropped without `finalize`.
    aborted: Arc<AtomicBool>,
    /// The backup's stop signal.
    cancel: Cancel,
}

type CompressedBlob = (Vec<u8>, BlobId, u64, Option<NonZeroU32>);

fn compress_blob(
    be: &impl DecryptWriteBackend,
    cancel: &Cancel,
    (data, id): (Bytes, BlobId),
) -> Result<CompressedBlob, Cancelled> {
    // Record failures even if the consumer discards the item.
    let (data, data_len, uncompressed_length) = be.process_data(&data).map_err(|err| {
        cancel.fail(err);
        Cancelled
    })?;
    Ok((data, id, u64::from(data_len), uncompressed_length))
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
    /// * `pack_sizer` - The size policy for this pack type.
    /// * `cancel` - The backup's stop signal, where the packer records its failure.
    /// * `compressors` - Blobs compressed and encrypted at once
    ///   ([`crate::parallelism::Parallelism::compressors`]).
    ///
    /// # Errors
    ///
    /// * If either packer thread could not start.
    pub(crate) fn try_new<BE: DecryptWriteBackend>(
        be: BE,
        blob_type: BlobType,
        indexer: SharedIndexer<BE>,
        pack_sizer: PackSizer,
        cancel: Cancel,
        compressors: NonZeroUsize,
    ) -> RusticResult<Self> {
        let aborted = Arc::new(AtomicBool::new(false));
        let mut raw_packer = RawPacker::new(
            be.clone(),
            blob_type,
            indexer,
            pack_sizer,
            aborted.clone(),
            cancel.clone(),
        )?;
        let admitted_ids = raw_packer.basic.ids.clone();

        let stage = match blob_type {
            BlobType::Data => Stage::Data,
            BlobType::Tree => Stage::Trees,
        };
        let (tx, rx) = sync_channel(RENDEZVOUS_CAPACITY);
        let thread_aborted = aborted.clone();
        let thread_cancel = cancel.clone();
        // If spawn refuses the closure, dropping it closes and joins the raw packer's writer.
        let thread = Builder::new()
            .name("hodd-pack-assemble".into())
            .spawn(move || {
                let aborted = thread_aborted;
                let cancel = thread_cancel;
                let _guard = crate::pipeline::StopOnPanic(&cancel);
                let status = crate::pipeline::run(&cancel, Some(&aborted), |pipeline| {
                    let iter = pipeline
                        .readahead(rx.into_iter(), RENDEZVOUS_CAPACITY)
                        // An early skip before compression. `add_raw` makes the decision;
                        // a blob admitted after this check is dropped there.
                        .filter(|blob: &Work<(Bytes, BlobId)>| {
                            !admitted_ids
                                .read()
                                .unwrap_or_else(PoisonError::into_inner)
                                .contains(&blob.item().1)
                        });
                    let iter = pipeline.readahead(iter, RENDEZVOUS_CAPACITY);
                    let iter = pipeline.ordered_map(
                        iter,
                        compressors,
                        |item| {
                            item.run(
                                |item| compress_blob(&be, &cancel, item),
                                |result| result.as_ref().map_or(0, |(data, ..)| data.len()),
                            )
                        },
                        Work::yielded,
                    );
                    let mut output = pipeline.readahead(iter, RENDEZVOUS_CAPACITY);
                    output.try_for_each(|blob| -> Result<(), Cancelled> {
                        // a dropped packer discards what is still in its pipeline
                        if aborted.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        if cancel.is_set() {
                            return Err(Cancelled);
                        }
                        let (blob, ticket) = blob.split();
                        let (data, id, data_len, ul) = blob?;
                        raw_packer
                            .add_raw(data.into(), &id, data_len, ul, ticket)
                            .map_err(|err| {
                                cancel.fail(err);
                                Cancelled
                            })
                    })
                });
                if let Some(observer) = cancel.observer() {
                    observer.joined(stage);
                }
                if aborted.load(Ordering::SeqCst) {
                    // Drop joins the writer and discards the unfinished pack.
                    return Ok(PackerStats::default());
                }
                if status.is_err() || cancel.is_set() {
                    raw_packer.collect_writer();
                    return Err(Cancel::stopped());
                }
                let packed = raw_packer.finalize().map_err(|err| cancel.record(err))?;
                // a stop during the final write may have discarded the last pack
                if cancel.is_set() {
                    return Err(Cancel::stopped());
                }
                Ok(packed)
            })
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to start the pack assembler.",
                    err,
                )
                .attach_context("blob_type", format!("{blob_type:?}"))
            })?;

        Ok(Self {
            sender: Some(tx),
            stage,
            thread: Some(thread),
            aborted,
            cancel,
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
    /// * [`Cancelled`] once the backup is stopped, by this packer's failure or another's.
    ///   A failed send is recorded as the cause first.
    pub(crate) fn add(&self, data: Bytes, id: BlobId) -> Result<(), Cancelled> {
        if self.cancel.is_set() {
            return Err(Cancelled);
        }
        let sender = self.sender.as_ref().ok_or(Cancelled)?;
        // From here until its pack is written, an observer sees the blob's bytes.
        let bytes = data.len();
        let blob = Work::track(self.cancel.observer(), self.stage, (data, id), bytes);
        sender.send(blob).map_err(|_| {
            if self.cancel.is_set() {
                return Cancelled;
            }
            self.cancel.fail(
                RusticError::new(
                    ErrorKind::Internal,
                    "Sending blob to packer failed: `id`: `{id}`",
                )
                .ask_report()
                .attach_context("id", id.to_hex().to_string()),
            );
            Cancelled
        })
    }

    /// Saves the unfinished pack, waits for every pack write and returns the stats.
    ///
    /// # Errors
    ///
    /// * [`Cancel::stopped`] if the backup was stopped; the cause is in the [`Cancel`].
    ///   An error of this packer is recorded there first.
    ///
    /// # Panics
    ///
    /// * If the packer thread panicked (the panic is resumed).
    pub(crate) fn finalize(mut self) -> RusticResult<PackerStats> {
        drop(self.sender.take());
        let Some(thread) = self.thread.take() else {
            unreachable!("try_new returns a packer only with its thread, and finalize consumes it")
        };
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
            // an error of the packer is in its `Cancel`
            Ok(_) => {}
            Err(panic) => {
                if !std::thread::panicking() {
                    resume_unwind(panic);
                }
            }
        }
    }
}

/// What one packer added in a backup, applied to the snapshot summary per blob type.
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct PackerStats {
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
    /// The backup's stop signal.
    cancel: Cancel,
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
    /// * `pack_sizer` - The size policy for this pack type.
    /// * `aborted` - Whether the owning packer was dropped.
    /// * `cancel` - The backup's stop signal.
    fn new(
        be: BE,
        blob_type: BlobType,
        indexer: SharedIndexer<BE>,
        pack_sizer: PackSizer,
        aborted: Arc<AtomicBool>,
        cancel: Cancel,
    ) -> RusticResult<Self> {
        let file_writer = Some(Actor::new(
            FileWriterHandle {
                be: be.clone(),
                indexer,
                blob_type,
            },
            aborted.clone(),
            cancel.clone(),
        )?);

        Ok(Self {
            basic: BasicPacker::new(blob_type, pack_sizer),
            be,
            file_writer,
            aborted,
            cancel,
        })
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

    /// Joins the writer after the backup was stopped. The writer admits no pack once the
    /// backup is stopped and records its own failure.
    fn collect_writer(&mut self) {
        if let Some(writer) = self.file_writer.take() {
            _ = writer.finalize();
        }
    }

    /// The error to return when the writer no longer accepts packs: its own error if it
    /// failed, nothing if it stopped because the packer was dropped or the backup stopped.
    fn writer_gone(&mut self) -> RusticResult<()> {
        let result = self.file_writer.take().map_or(Ok(()), Actor::finalize);
        match result {
            Err(err) => Err(err),
            Ok(()) if self.aborted.load(Ordering::SeqCst) || self.cancel.is_set() => Ok(()),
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
    /// * `ticket` - Follows the blob into the pack
    ///
    /// # Errors
    ///
    /// * If the blob or pack exceeds its size field, or a completed pack cannot be queued.
    fn add_raw(
        &mut self,
        data: Bytes,
        id: &BlobId,
        data_len: u64,
        uncompressed_length: Option<NonZeroU32>,
        ticket: Ticketed,
    ) -> RusticResult<()> {
        let admitted = self
            .basic
            .add_raw(data, id, data_len, uncompressed_length)?;

        // a dropped duplicate leaves the pack as it was, which may be empty
        if !admitted {
            return Ok(());
        }
        ticket.pack();
        if self.basic.should_save() {
            self.save()?;
        }
        Ok(())
    }

    /// Saves the packfile
    ///
    /// # Errors
    ///
    /// * If the header cannot be encoded or encrypted, or the pack cannot be queued.
    fn save(&mut self) -> RusticResult<()> {
        // write header
        let data = self.basic.header_bytes();
        // encrypt and write to pack file
        let data = self.be.key().encrypt_data(&data)?.into();
        self.basic.write_header(data)?;

        // write file to backend; hashing here overlaps with the writer's previous write
        let (file, index) = self.basic.take_data();
        let id = PackId::from(file.hash());
        let sent = self
            .file_writer
            .as_ref()
            .is_some_and(|writer| writer.send((file, id, index)));
        if sent { Ok(()) } else { self.writer_gone() }
    }
}

/// The `BasicPacker` is responsible for packing blobs into pack files. It is a basic version providing the functionality without any I/O or encryption involved
#[allow(clippy::module_name_repetitions)]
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
    created: Instant,
    /// The index of the pack
    index: IndexPack,
    /// Every blob id this packer admitted in this backup: in the pack being assembled,
    /// queued for the writer, being written, or written. It is not cleared when a pack is
    /// handed to the writer, so a blob is never in a window where nothing knows it was
    /// stored. An admitted blob that is never written cannot reach a snapshot: a failed
    /// write stops the backup, and a dropped packer means the backup is not committed.
    /// The set is per packer, so per blob type; the index looks blobs up by type and id,
    /// and a data blob whose bytes equal a tree blob's must still be stored as data.
    /// Only the filter reads this concurrently. The consumer alone admits ids, and
    /// pack assembly, hashing and queue sends never hold the ids lock.
    ///
    /// The set grows with what the backup adds, about 55 bytes for each id, on purpose.
    /// Forgetting ids would store blobs twice. A set on disk would lower the peak of a backup
    /// that adds many blobs, at the price of scratch files and lookups on the server, but
    /// memory would still grow with the repository, whose loaded index holds an entry for
    /// every blob. The next backup loads these ids there too. A tree set does without the
    /// spare capacity and the second table a hash set needs whenever it doubles.
    ids: Arc<RwLock<BTreeSet<BlobId>>>,
    /// The pack sizer
    pack_sizer: PackSizer,
    /// The packer stats
    stats: PackerStats,
}

impl BasicPacker {
    /// Creates a new `BasicPacker`.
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
            created: Instant::now(),
            index: IndexPack::default(),
            ids: Arc::default(),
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
    fn write_data(&mut self, data: Bytes) -> Result<u32, TryFromIntError> {
        let len = u32::try_from(data.len())?;
        let size = u32::try_from(u64::from(self.size) + u64::from(len))?;
        self.file.add(data);
        self.size = size;
        Ok(len)
    }

    /// Adds the already compressed/encrypted blob to the packfile unless this packer
    /// admitted its id before. This is the packer's one admission decision.
    ///
    /// # Arguments
    ///
    /// * `data` - The blob data
    /// * `id` - The blob id
    /// * `data_len` - The length of the blob data
    /// * `uncompressed_length` - The length of the blob data before compression
    ///
    /// # Returns
    ///
    /// Whether the blob was admitted; `false` for a duplicate, which is dropped.
    ///
    /// # Errors
    ///
    /// * If the stored blob length or resulting pack size does not fit in a u32.
    pub fn add_raw(
        &mut self,
        data: Bytes,
        id: &BlobId,
        data_len: u64,
        uncompressed_length: Option<NonZeroU32>,
    ) -> RusticResult<bool> {
        if self.has(id) {
            return Ok(false);
        }
        let offset = self.size;
        let data_len_packed = data.len();
        let len = self.write_data(data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to write data to packfile for blob `{id}`.",
                err,
            )
            .attach_context("id", id.to_string())
            .attach_context("pack_size", offset.to_string())
            .attach_context("data_length_packed", data_len_packed.to_string())
        })?;

        self.stats.blobs += 1;
        self.stats.data += data_len;
        self.stats.data_packed += u64::from(len);

        self.index
            .add(*id, self.blob_type, offset, len, uncompressed_length);
        self.count += 1;
        let _ = self
            .ids
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(*id);

        Ok(true)
    }

    pub fn should_save(&self) -> bool {
        let size_limit = self.pack_sizer.pack_size();

        !self.is_empty()
            && (self.count >= PACK_BLOB_LIMIT
                || self.size >= size_limit
                || self.created.elapsed() >= PERSISTENCE_STAGE_AGE)
    }

    pub fn header_bytes(&self) -> Bytes {
        PackHeaderRef::from_index_pack(&self.index)
            .to_binary()
            .into()
    }

    /// Writes the already encrypted header to the packfile
    ///
    /// # Errors
    ///
    /// * If the header length or complete pack size does not fit in a u32.
    pub fn write_header(&mut self, header: Bytes) -> RusticResult<()> {
        let headerlen: u32 = header.len().try_into().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to convert header length `{length}` to u32.",
                err,
            )
            .attach_context("length", header.len().to_string())
        })?;

        let binary_repr = PackHeaderLength::from_u32(headerlen).to_binary();
        // Check both parts before appending anything to the pack.
        let total = u64::from(self.size) + u64::from(headerlen) + binary_repr.len() as u64;
        let size = u32::try_from(total).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Complete pack size `{size}` exceeds the u32 limit.",
                err,
            )
            .attach_context("size", total.to_string())
        })?;
        self.file.add(header);
        self.file.add(Bytes::copy_from_slice(&binary_repr));
        self.size = size;

        Ok(())
    }

    /// Takes the assembled pack and its index and resets the current pack.
    pub fn take_data(&mut self) -> (BytesList, IndexPack) {
        self.size = 0;
        self.pack_sizer.add_size(self.index.pack_size());
        self.count = 0;
        self.created = Instant::now();
        (
            std::mem::take(&mut self.file),
            std::mem::take(&mut self.index),
        )
    }

    pub fn take_stats(&mut self) -> PackerStats {
        std::mem::take(&mut self.stats)
    }

    /// Whether this packer admitted `id` in this backup.
    pub fn has(&self, id: &BlobId) -> bool {
        self.ids
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }
}

/// Writes finished packs of one blob type to the backend and hands their index entries
/// to the shared indexer.
///
/// # Type Parameters
///
/// * `BE` - The backend type.
#[derive(Clone)]
pub(crate) struct FileWriterHandle<BE: DecryptWriteBackend> {
    /// The backend to write to.
    be: BE,
    /// The shared indexer containing the backend.
    indexer: SharedIndexer<BE>,
    /// The blob type of packs sent to this writer.
    blob_type: BlobType,
}

impl<BE: DecryptWriteBackend> FileWriterHandle<BE> {
    /// Writes one pack under `id` and returns its index entry with the id and write time
    /// set.
    ///
    /// # Errors
    ///
    /// * If the backend write fails.
    fn process(&self, load: (BytesList, PackId, IndexPack)) -> RusticResult<IndexPack> {
        let (file, id, mut index) = load;
        index.id = id;
        self.be
            .write_bytes(BackendFile::Pack(self.blob_type), &id, file)?;
        index.time = Some(crate::repofile::snapshotfile::now_utc().timestamp());
        Ok(index)
    }

    fn index(&self, index: IndexPack) -> RusticResult<()> {
        self.indexer.add(index)
    }
}

type PackLoad = (BytesList, PackId, IndexPack);

/// The pack writer: writes the packs a [`RawPacker`] saves, in order, on its own thread.
pub(crate) struct Actor {
    /// The queue of packs to write; `None` once closed.
    sender: Option<SyncSender<Work<PackLoad>>>,
    /// This writer's stage for the backup's observer.
    stage: Stage,
    /// The backup's stop signal, for its observer.
    cancel: Cancel,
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
    /// * `aborted` - Set when the owning packer is dropped without `finalize`.
    /// * `cancel` - The backup's stop signal; a write or index failure is recorded there.
    fn new<BE: DecryptWriteBackend>(
        fwh: FileWriterHandle<BE>,
        aborted: Arc<AtomicBool>,
        cancel: Cancel,
    ) -> RusticResult<Self> {
        let (tx, rx) = sync_channel::<Work<PackLoad>>(PACK_WRITER_QUEUE);
        let stage = match fwh.blob_type {
            BlobType::Data => Stage::DataWriter,
            BlobType::Tree => Stage::TreeWriter,
        };
        let thread_cancel = cancel.clone();

        // One pack at a time: write it, index it, then take the next. The loop owns `rx`,
        // so stopping at the first error (or at an abort) drops it and the packer's next
        // send fails at once instead of queueing packs that would never be written.
        let thread = Builder::new()
            .name("hodd-pack-write".into())
            .spawn(move || -> RusticResult<()> {
                let cancel = thread_cancel;
                let _guard = crate::pipeline::StopOnPanic(&cancel);
                for load in rx {
                    // The admission point: a dropped packer or a stopped backup finishes only
                    // the write in progress, with its index entry.
                    if aborted.load(Ordering::SeqCst) || cancel.is_set() {
                        break;
                    }
                    // recorded before the thread ends, so it is the cause even if the packer
                    // only notices later
                    let written = load
                        .run(|load| fwh.process(load), |_| 0)
                        .yielded()
                        .consume();
                    written
                        .and_then(|index| fwh.index(index))
                        .map_err(|err| cancel.record(err))?;
                }
                Ok(())
            })
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to start the pack writer.",
                    err,
                )
                .attach_context("stage", format!("{stage:?}"))
            })?;

        Ok(Self {
            sender: Some(tx),
            stage,
            cancel,
            thread: Some(thread),
        })
    }

    /// Sends the given pack to the writer; `false` if the writer has stopped.
    fn send(&self, load: PackLoad) -> bool {
        let bytes = load.0.size();
        let load = Work::track(self.cancel.observer(), self.stage, load, bytes);
        self.sender
            .as_ref()
            .is_some_and(|sender| sender.send(load).is_ok())
    }

    /// Closes the queue, waits for the queued writes and returns the writer's result.
    ///
    /// # Errors
    ///
    /// * [`Cancel::stopped`] if a pack write or indexing a written pack failed; the
    ///   failure is recorded in the backup's [`Cancel`].
    ///
    /// # Panics
    ///
    /// * If the writer thread panicked (the panic is resumed).
    fn finalize(mut self) -> RusticResult<()> {
        drop(self.sender.take());
        let Some(thread) = self.thread.take() else {
            unreachable!("finalize consumes the actor")
        };
        let result = thread.join().unwrap_or_else(|panic| resume_unwind(panic));
        if let Some(observer) = self.cancel.observer() {
            observer.joined(self.stage);
        }
        result
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        drop(self.sender.take());
        let result = thread.join();
        if let Some(observer) = self.cancel.observer() {
            observer.joined(self.stage);
        }
        match result {
            // a write error is in the backup's `Cancel`
            Ok(_) => {}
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
        sync::{
            Mutex,
            atomic::AtomicUsize,
            mpsc::{Receiver, Sender, channel},
        },
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{observe::Observer, parallelism::Parallelism};

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn isqrt_floors_as_pack_sizer_expects() {
        assert_eq!(0_u64.isqrt(), 0);
        assert_eq!(1_u64.isqrt(), 1);
        assert_eq!(15_u64.isqrt(), 3);
        assert_eq!(16_u64.isqrt(), 4);
        assert_eq!(17_u64.isqrt(), 4);
        assert_eq!(u64::MAX.isqrt(), u64::from(u32::MAX));
    }

    #[test]
    fn a_later_failure_does_not_replace_the_first_cause() {
        let cancel = Cancel::default();
        cancel.fail(RusticError::new(ErrorKind::Backend, "first"));
        cancel.fail(RusticError::new(ErrorKind::Internal, "second"));
        assert!(cancel.is_set());
        let cause = cancel.take_cause().expect("a recorded cause");
        assert_eq!(cause.kind(), ErrorKind::Backend);
        assert!(cause.to_string().contains("first"));
    }

    use crate::{
        FileType,
        backend::{ReadBackend, WriteBackend, decrypt::DecryptBackend},
        crypto::{aespoly1305::Key, hasher::hash},
        id::Id,
        index::indexer::Indexer,
    };

    /// Counts writes and can hold the first pack in the backend until released.
    #[derive(Default)]
    struct PackStore {
        gate: Option<WriteGate>,
        observer: Option<Arc<PackEvents>>,
        fail: bool,
        started: AtomicUsize,
        done: AtomicUsize,
    }

    struct WriteGate {
        started: Sender<()>,
        release: Mutex<Receiver<()>>,
    }

    enum PackEvent {
        Offered,
        Cancelled,
    }

    struct PackEvents(Sender<PackEvent>);

    impl Observer for PackEvents {
        fn track(&self, stage: Stage, _bytes: usize) -> Option<Box<dyn crate::observe::Ticket>> {
            if matches!(stage, Stage::DataWriter) {
                _ = self.0.send(PackEvent::Offered);
            }
            None
        }

        fn cancel_recorded(&self, _at: Instant) {
            _ = self.0.send(PackEvent::Cancelled);
        }
    }

    impl PackStore {
        fn gated(fail: bool) -> (Arc<Self>, Receiver<()>, Sender<()>, Receiver<PackEvent>) {
            let (started, wait_for_start) = channel();
            let (release, wait_for_release) = channel();
            let (events, wait_for_event) = channel();
            let store = Arc::new(Self {
                fail,
                gate: Some(WriteGate {
                    started,
                    release: Mutex::new(wait_for_release),
                }),
                observer: Some(Arc::new(PackEvents(events))),
                ..Self::default()
            });
            (store, wait_for_start, release, wait_for_event)
        }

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

        fn read_full_at_most(&self, _tpe: FileType, _id: &Id, _limit: u32) -> RusticResult<Bytes> {
            Err(RusticError::new(ErrorKind::Backend, "not readable"))
        }

        fn read_partial(
            &self,
            _tpe: FileType,
            _id: &Id,
            _offset: u32,
            _length: u32,
        ) -> RusticResult<Bytes> {
            Err(RusticError::new(ErrorKind::Backend, "not readable"))
        }
    }

    impl WriteBackend for PackStore {
        fn create(&self) -> RusticResult<()> {
            Ok(())
        }

        fn write_bytes(
            &self,
            file: BackendFile,
            _id: &Id,
            _content: BytesList,
        ) -> RusticResult<()> {
            if file.file_type() != FileType::Pack {
                return Ok(());
            }
            let attempt = self.started.fetch_add(1, Ordering::SeqCst);
            if attempt == 0
                && let Some(gate) = &self.gate
            {
                gate.started.send(()).unwrap();
                gate.release
                    .lock()
                    .unwrap()
                    .recv_timeout(TEST_TIMEOUT)
                    .unwrap();
            }
            _ = self.done.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(RusticError::new(ErrorKind::Backend, "pack write failed"));
            }
            Ok(())
        }

        fn write_new(&self, _tpe: FileType, _id: &Id, _content: Bytes) -> RusticResult<()> {
            Ok(())
        }

        fn remove(&self, _tpe: FileType, _id: &Id) -> RusticResult<()> {
            Ok(())
        }
    }

    type TestIndexer = SharedIndexer<DecryptBackend<Key>>;

    #[test]
    fn pack_size_clamps_before_narrowing() {
        let sizing = PackSizing::resolve(u32::MAX, u32::MAX, 1000, "datapack").unwrap();
        assert_eq!(PackSizer::new(sizing, u64::MAX).pack_size(), 1000);

        let sizing = PackSizing::resolve(u32::MAX, u32::MAX, u32::MAX, "datapack").unwrap();
        assert_eq!(
            PackSizer::new(sizing, u64::MAX).pack_size(),
            PACK_TARGET_CEILING
        );
        assert!(PackSizing::resolve(0, 0, 1000, "datapack").is_err());
        assert!(PackSizing::resolve(1000, 0, 0, "datapack").is_err());
    }

    /// A data packer on `store` whose packs are saved once they reach 1000 bytes.
    fn packer(store: &Arc<PackStore>) -> (Packer, TestIndexer, Cancel) {
        let be = DecryptBackend::with_write_settings(
            store.clone(),
            Key::from_keys(&[1; 32], &[2; 16], &[3; 16]),
            None,
            false,
        );
        let indexer = Indexer::new(be.clone()).into_shared();
        let observer = store
            .observer
            .as_ref()
            .map(Arc::clone)
            .map(|observer| -> Arc<dyn Observer> { observer });
        let cancel = Cancel::observed(observer);
        let packer = packer_on(&be, BlobType::Data, &indexer, &cancel);
        (packer, indexer, cancel)
    }

    /// A packer of `blob_type` on `be` writing to `indexer`, with 1000-byte packs.
    fn packer_on(
        be: &DecryptBackend<Key>,
        blob_type: BlobType,
        indexer: &TestIndexer,
        cancel: &Cancel,
    ) -> Packer {
        let sizer = PackSizer::new(PackSizing::resolve(1000, 0, 1000, "datapack").unwrap(), 0);
        Packer::try_new(
            be.clone(),
            blob_type,
            indexer.clone(),
            sizer,
            cancel.clone(),
            Parallelism::for_cores(4).compressors(blob_type),
        )
        .unwrap()
    }

    /// The recorded cause, asserted to be the store's write failure.
    fn assert_write_failure(cancel: &Cancel) {
        assert!(cancel.is_set());
        let cause = cancel.take_cause().expect("a recorded cause");
        assert!(cause.to_string().contains("pack write failed"), "{cause}");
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
    fn overflowing_blob_leaves_pack_unchanged() {
        let sizing = PackSizing::resolve(1000, 0, 1000, "datapack").unwrap();
        let mut pack = BasicPacker::new(BlobType::Data, PackSizer::new(sizing, 0));
        // Simulate a pack near the limit without allocating gigabytes.
        pack.size = u32::MAX - 1;
        let (data, id) = blob(0, 2);

        assert!(pack.add_raw(data, &id, 2, None).is_err());
        assert_eq!(pack.size, u32::MAX - 1);
        assert_eq!(pack.file.size(), 0);
        assert!(pack.is_empty());
        assert!(pack.header_bytes().is_empty());
        assert!(!pack.has(&id));
        assert_eq!(pack.stats.blobs, 0);
    }

    #[test]
    fn header_and_length_must_fit_together() {
        let sizing = PackSizing::resolve(1000, 0, 1000, "datapack").unwrap();
        let mut pack = BasicPacker::new(BlobType::Data, PackSizer::new(sizing, 0));
        pack.size = u32::MAX - 4;
        let header = Bytes::from_static(b"h");

        assert!(pack.write_header(header.clone()).is_err());
        assert_eq!(pack.size, u32::MAX - 4);
        assert_eq!(pack.file.size(), 0);

        pack.size -= 1;
        pack.write_header(header).unwrap();
        assert_eq!(pack.size, u32::MAX);
        assert_eq!(pack.file.size(), 5);
    }

    #[test]
    fn finalize_saves_the_unfinished_pack() {
        let store = Arc::new(PackStore::default());
        let (packer, indexer, cancel) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        _ = packer.finalize().unwrap();
        assert_eq!(store.done(), 1);
        assert!(indexer.pending_has(BlobType::Data, &id));
        assert!(!cancel.is_set());
    }

    #[test]
    fn written_pack_header_and_saved_index_locate_each_encrypted_blob() -> anyhow::Result<()> {
        for compression in [None, Some(mzstd::Level::DEFAULT)] {
            assert_written_pack(compression)?;
        }
        Ok(())
    }

    fn assert_written_pack(compression: Option<mzstd::Level>) -> anyhow::Result<()> {
        use crate::{
            backend::decrypt::{DecryptReadBackend, ListedFile},
            backends::LocalBackend,
            repofile::indexfile::IndexFile,
        };

        let dir = hodd_test_fixture::TestDir::new()?;
        let store = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        store.create()?;
        let be = DecryptBackend::with_write_settings(
            store,
            Key::from_keys(&[1; 32], &[2; 16], &[3; 16]),
            compression,
            false,
        );
        let indexer = Indexer::new(be.clone()).into_shared();
        let packer = packer_on(&be, BlobType::Data, &indexer, &Cancel::default());
        let inputs = [blob(0, 100), blob(1, 233)];
        for (data, id) in &inputs {
            packer.add(data.clone(), *id).unwrap();
        }
        _ = packer.finalize()?;
        indexer.finalize()?;

        let listed = be
            .stream_all::<IndexFile>()?
            .collect::<RusticResult<Vec<_>>>()?;
        let [ListedFile::Read(_, index)] = listed.as_slice() else {
            anyhow::bail!("expected a single readable index");
        };
        let [pack] = index.packs.as_slice() else {
            anyhow::bail!("expected both blobs in one pack");
        };
        let listed = be.list_with_size(FileType::Pack)?;
        let [(pack_id, size)] = listed.as_slice() else {
            anyhow::bail!("expected a single pack file");
        };
        assert_eq!(pack_id, &*pack.id);
        let bytes = be.read_stored(FileType::Pack, pack_id, *size)?;
        let (body, trailer) = bytes.split_at(bytes.len() - 4);
        let header_len = u32::from_le_bytes(trailer.try_into()?) as usize;
        let (payload, header) = body.split_at(body.len() - header_len);

        let mut expected_header = Vec::new();
        let mut offset = 0;
        assert_eq!(pack.blobs.len(), inputs.len());
        for ((data, id), entry) in inputs.iter().zip(&pack.blobs) {
            let plaintext_len = u32::try_from(data.len())?;
            let length = entry.location.length;
            assert_eq!(entry.id, *id);
            assert_eq!(entry.tpe, BlobType::Data);
            assert_eq!(entry.location.offset, offset);
            if compression.is_some() {
                assert_eq!(
                    entry.location.uncompressed_length,
                    NonZeroU32::new(plaintext_len)
                );
                expected_header.push(2); // restic's compressed data tag
                expected_header.extend_from_slice(&length.to_le_bytes());
                expected_header.extend_from_slice(&plaintext_len.to_le_bytes());
            } else {
                assert_eq!(length, plaintext_len + crate::crypto::OVERHEAD);
                assert_eq!(entry.location.uncompressed_length, None);
                expected_header.push(0); // restic's uncompressed data tag
                expected_header.extend_from_slice(&length.to_le_bytes());
            }
            expected_header.extend_from_slice(id.as_bytes());
            let actual = be.read_encrypted_partial(
                BackendFile::Pack(BlobType::Data),
                pack_id,
                entry.location,
                id,
            )?;
            assert_eq!(&actual, data);
            offset += length;
        }

        assert_eq!(offset as usize, payload.len());
        assert_eq!(be.decrypt(header)?, expected_header);
        Ok(())
    }

    #[test]
    fn a_blob_sent_again_while_its_pack_is_being_written_is_not_stored_again() {
        let (store, started, release, events) = PackStore::gated(false);
        let (packer, indexer, _) = packer(&store);
        let (data, x) = blob(0, 2000);
        packer.add(data.clone(), x).unwrap();
        started.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            events.recv_timeout(TEST_TIMEOUT),
            Ok(PackEvent::Offered)
        ));
        assert!(!indexer.pending_has(BlobType::Data, &x));

        packer.add(data, x).unwrap();
        let (data, y) = blob(1, 2000);
        packer.add(data, y).unwrap();
        // The next offer proves the ordered pipeline reached the duplicate while
        // the original was still being written. A duplicate offer would add a pack.
        assert!(matches!(
            events.recv_timeout(TEST_TIMEOUT),
            Ok(PackEvent::Offered)
        ));
        release.send(()).unwrap();
        _ = packer.finalize().unwrap();
        assert_eq!(store.done(), 2, "x was stored in a second pack");
        assert!(indexer.pending_has(BlobType::Data, &x));
        assert!(indexer.pending_has(BlobType::Data, &y));
    }

    #[test]
    fn a_tree_with_the_bytes_of_a_stored_data_blob_is_still_stored() {
        // The index looks blobs up by type and id; the same bytes stored as data do not
        // make the tree present.
        let store = Arc::new(PackStore::default());
        let be = DecryptBackend::with_write_settings(
            store.clone(),
            Key::from_keys(&[1; 32], &[2; 16], &[3; 16]),
            None,
            false,
        );
        let indexer = Indexer::new(be.clone()).into_shared();
        let cancel = Cancel::default();
        let (data, id) = blob(0, 100);
        let data_packer = packer_on(&be, BlobType::Data, &indexer, &cancel);
        data_packer.add(data.clone(), id).unwrap();
        _ = data_packer.finalize().unwrap();
        let tree_packer = packer_on(&be, BlobType::Tree, &indexer, &cancel);
        tree_packer.add(data, id).unwrap();
        _ = tree_packer.finalize().unwrap();
        assert_eq!(store.done(), 2);
        assert!(indexer.pending_has(BlobType::Data, &id));
        assert!(indexer.pending_has(BlobType::Tree, &id));
    }

    #[test]
    fn a_dropped_packer_saves_no_unfinished_pack() {
        let store = Arc::new(PackStore::default());
        let (packer, _, _) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        drop(packer);
        assert_eq!(store.started(), 0);
    }

    #[test]
    fn a_failed_pack_write_stops_the_packer() {
        let (store, started, release, events) = PackStore::gated(true);
        let (packer, _, cancel) = packer(&store);
        let (data, id) = blob(0, 2000);
        packer.add(data, id).unwrap();
        started.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            events.recv_timeout(TEST_TIMEOUT),
            Ok(PackEvent::Offered)
        ));
        release.send(()).unwrap();
        assert!(matches!(
            events.recv_timeout(TEST_TIMEOUT),
            Ok(PackEvent::Cancelled)
        ));
        // The callback precedes publication of the stop flag.
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !cancel.is_set() {
            assert!(
                Instant::now() < deadline,
                "packer did not publish cancellation"
            );
            std::thread::yield_now();
        }
        let (data, id) = blob(1, 2000);
        assert!(packer.add(data, id).is_err());
        _ = packer.finalize().unwrap_err();
        assert_eq!(store.started(), 1);
        assert_write_failure(&cancel);
    }

    #[test]
    fn finalize_fails_with_the_last_pack_write() {
        let store = Arc::new(PackStore {
            fail: true,
            ..PackStore::default()
        });
        let (packer, _, cancel) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        // the send of the last pack succeeds; only joining the writer reports the failure
        _ = packer.finalize().unwrap_err();
        assert_eq!(store.started(), 1);
        assert_write_failure(&cancel);
    }

    #[test]
    fn a_dropped_packer_records_the_failure_of_its_last_write() {
        let (store, started, release, _events) = PackStore::gated(true);
        let (packer, _, cancel) = packer(&store);
        let (data, id) = blob(0, 2000);
        packer.add(data, id).unwrap();
        started.recv_timeout(TEST_TIMEOUT).unwrap();
        drop_while_writing(packer, &release);
        assert_write_failure(&cancel);
    }

    #[test]
    fn another_stage_stopping_the_backup_stops_the_packer() {
        let store = Arc::new(PackStore::default());
        let (packer, _, cancel) = packer(&store);
        let (data, id) = blob(0, 100);
        packer.add(data, id).unwrap();
        cancel.fail(RusticError::new(ErrorKind::Backend, "elsewhere"));
        let (data, id) = blob(1, 100);
        assert!(packer.add(data, id).is_err());
        _ = packer.finalize().unwrap_err();
        // the unfinished pack is not written after the stop
        assert_eq!(store.started(), 0);
        assert!(
            cancel
                .take_cause()
                .unwrap()
                .to_string()
                .contains("elsewhere")
        );
    }

    /// Keep the write blocked until Drop has set its abort flag. The flag is
    /// private to the packer, so observe it here without adding a production hook.
    fn drop_while_writing(packer: Packer, release: &Sender<()>) {
        let aborted = packer.aborted.clone();
        std::thread::scope(|scope| {
            let dropping = scope.spawn(move || drop(packer));
            let deadline = Instant::now() + TEST_TIMEOUT;
            while !aborted.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "packer drop did not signal abort"
                );
                std::thread::yield_now();
            }
            release.send(()).unwrap();
            dropping.join().unwrap();
        });
    }

    #[test]
    fn dropping_a_packer_finishes_the_write_in_progress_and_skips_queued_ones() {
        let (store, started, release, events) = PackStore::gated(false);
        let (packer, indexer, _) = packer(&store);
        let (data, first) = blob(0, 2000);
        packer.add(data, first).unwrap();
        started.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            events.recv_timeout(TEST_TIMEOUT),
            Ok(PackEvent::Offered)
        ));

        // One more offer than the writer queue can hold proves the queue has
        // filled. The last offer is blocked behind it until the writer moves.
        for i in 1..=PACK_WRITER_QUEUE + 1 {
            let (data, id) = blob(i, 2000);
            packer.add(data, id).unwrap();
            assert!(matches!(
                events.recv_timeout(TEST_TIMEOUT),
                Ok(PackEvent::Offered)
            ));
        }
        // With the consumer stuck in the send, the input filter can still skip
        // duplicates. Send more than the input handoffs alone can hold.
        std::thread::scope(|scope| {
            let (skipped, wait_for_skips) = channel();
            let packer = &packer;
            let producer = scope.spawn(move || {
                let (data, _) = blob(0, 2000);
                for _ in 0..4 {
                    packer.add(data.clone(), first).unwrap();
                }
                skipped.send(()).unwrap();
            });
            let result = wait_for_skips.recv_timeout(TEST_TIMEOUT / 2);
            if result.is_err() {
                // Unblock the writer before the scope joins the producer.
                _ = release.send(());
            }
            producer.join().unwrap();
            result.unwrap();
        });
        assert_eq!(store.done(), 0);
        drop_while_writing(packer, &release);
        assert_eq!(store.done(), 1, "drop must finish the admitted write");
        assert_eq!(store.started(), 1);
        assert!(indexer.pending_has(BlobType::Data, &first));
    }
}
