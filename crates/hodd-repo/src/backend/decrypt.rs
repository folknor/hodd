use std::{
    cell::RefCell,
    fmt,
    io::{self, Read},
    num::NonZeroU32,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, sync_channel},
    },
    thread::{self, JoinHandle},
};

use bytes::Bytes;
use mzstd::{
    Compressor, Decompressor, EncoderConfig, Level, RetentionPolicy,
    decompressor::io::DecoderReader,
};

use crate::{
    BackendFile, BytesList, Progress, ReadWarningSink,
    backend::{
        BLOB_ID_MISMATCH, FILE_ID_MISMATCH, FILE_UNDECODABLE, FileSink, FileType,
        MAX_STORED_CONFIG, ReadBackend, WriteBackend, check_at_most,
    },
    blob::BlobLocation,
    crypto::{CryptoKey, OVERHEAD, hasher::hash},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    parallelism::Parallelism,
    repofile::{ConfigFile, RepoFile},
};

/// The compression levels zstd accepts; `0` selects its default level.
#[must_use]
pub fn compression_level_range() -> std::ops::RangeInclusive<i32> {
    Level::MIN.get()..=Level::MAX.get()
}

/// The maximum compression level allowed by zstd
#[must_use]
pub fn max_compression_level() -> i32 {
    Level::MAX.get()
}

thread_local! {
    static ENCODER: RefCell<Compressor> = RefCell::new(Compressor::default());
    static DECODER: RefCell<Decompressor> = RefCell::new(Decompressor::default());
}

/// Appends the zstd frame for `data` at `level` to `out`.
fn zstd_encode_into(
    data: &[u8],
    level: i32,
    out: &mut Vec<u8>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let level = Level::try_from(level)?;
    ENCODER.with_borrow_mut(|encoder| {
        if encoder.config().level() != level {
            encoder.reconfigure(EncoderConfig::default().with_level(level))?;
        }
        _ = encoder.compress_into(data, out)?;
        Ok(())
    })
}

/// The most a compressed whole repository file (index, snapshot, config) may decode to.
///
/// These files state no decoded size, so the bound is a fixed one: restic's own ceiling on
/// decoded zstd output (`WithDecoderMaxMemory` in its `getZstdDecoder`), so that this
/// bound refuses no file stock restic's does. It turns a file that inflates without end into an error rather
/// than an allocation until the process dies; it does not keep a reader with less memory
/// than this from running out first. hodd refuses to write a compressed file over it.
pub(crate) const MAX_DECODED_FILE: u64 = 16 << 30;

/// Per-file ceiling for stored metadata read during repository enumeration.
const MAX_STORED_METADATA: u32 = 256 << 20;

fn stored_file_limit(tpe: FileType) -> u32 {
    match tpe {
        FileType::Config => MAX_STORED_CONFIG,
        FileType::Pack => u32::MAX,
        FileType::Index | FileType::Key | FileType::Snapshot => MAX_STORED_METADATA,
    }
}

/// Decodes zstd `data` that may inflate to at most `limit` bytes.
///
/// `limit` may come from a damaged index, so it is neither preallocated in full nor
/// trusted as a bound to inflate past: decoding stops one byte beyond it. Reading to that
/// extra byte, not to `limit`, still makes an exact-length stream prove it ends cleanly
/// (no truncated frame or trailing garbage).
fn decode_at_most(data: &[u8], limit: u64) -> RusticResult<Vec<u8>> {
    const MAX_INITIAL_CAPACITY: u64 = crate::units::MIB_U64;
    #[allow(clippy::cast_possible_truncation)] // at most MAX_INITIAL_CAPACITY
    let mut out = Vec::with_capacity(limit.min(MAX_INITIAL_CAPACITY) as usize);
    _ = read_zstd(data, |reader| {
        reader.take(limit.saturating_add(1)).read_to_end(&mut out)
    })?;
    if out.len() as u64 > limit {
        return Err(RusticError::new(
            ErrorKind::RepositoryDamage,
            "Uncompressed data exceeds the given length `{expected_length}`.",
        )
        .attach_context("expected_length", limit.to_string()));
    }
    Ok(out)
}

fn read_zstd<T>(
    data: &[u8],
    read: impl FnOnce(DecoderReader<'_, &[u8]>) -> io::Result<T>,
) -> RusticResult<T> {
    DECODER
        .with_borrow_mut(|decoder| {
            let result = read(decoder.reader(data));
            decoder.trim(RetentionPolicy::Bounded { max_bytes: 8 << 20 });
            result
        })
        .map_err(|err| {
            RusticError::with_source(
                ErrorKind::RepositoryDamage,
                "Failed to decode zstd compressed data. The data may be corrupted.",
                err,
            )
        })
}

/// Reads at most one share, growing the output buffer within that allowance.
fn read_metadata_prefix(mut reader: impl Read, share: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut block = [0; 8192];
    while out.len() < share {
        let request = (share - out.len()).min(block.len());
        let count = reader.read(&mut block[..request])?;
        if count == 0 {
            break;
        }
        let needed = out.len() + count;
        if needed > out.capacity() {
            let capacity = needed.max(out.capacity() * 2).min(share);
            out.try_reserve_exact(capacity - out.len())
                .map_err(io::Error::other)?;
        }
        out.extend_from_slice(&block[..count]);
    }
    Ok(out)
}

/// Decrypt and potentially decompress an already read repository file. A compressed
/// file decodes to at most [`MAX_DECODED_FILE`] bytes; an uncompressed one is as large
/// as what was read.
pub(crate) fn decrypt_file(key: &impl CryptoKey, data: &[u8]) -> RusticResult<Vec<u8>> {
    decode_file(key.decrypt_data(data)?, |frame| {
        decode_at_most(frame, MAX_DECODED_FILE)
    })
}

fn decode_file<T: From<Vec<u8>>>(
    decrypted: Vec<u8>,
    decode: impl FnOnce(&[u8]) -> RusticResult<T>,
) -> RusticResult<T> {
    Ok(match decrypted.first() {
        Some(b'{' | b'[') => decrypted.into(), // not compressed
        Some(2) => decode(&decrypted[1..])?,   // 2 indicates compressed data following
        _ => {
            return Err(RusticError::new(
                ErrorKind::RepositoryDamage,
                "Repository file has an unrecognized encoding.",
            ));
        }
    })
}

/// A backend that can decrypt data.
/// This is a trait that is implemented by all backends that can decrypt data.
/// It is implemented for all backends that implement `DecryptWriteBackend` and `DecryptReadBackend`.
/// This trait is used by the `Repository` to decrypt data.
pub trait DecryptFullBackend: DecryptWriteBackend + DecryptReadBackend {}

impl<T: DecryptWriteBackend + DecryptReadBackend> DecryptFullBackend for T {}

/// The outcome of reading a listed repository file whose bytes were returned.
#[derive(Debug)]
pub enum ListedFile<Id, F> {
    /// The file passed verification and decoding.
    Read(Id, F),
    /// The bytes failed verification or decoding.
    Unreadable(Id, Box<RusticError>),
}

type StreamResult<Id, F> = RusticResult<ListedStream<RusticResult<ListedFile<Id, F>>>>;

/// A completion-order stream owns its coordinator. A consumer returning on
/// the first error must disconnect the rendezvous before waiting for reads.
#[derive(Debug)]
pub struct ListedStream<T> {
    rx: Option<Receiver<T>>,
    stop: Arc<AtomicBool>,
    coordinator: Option<JoinHandle<()>>,
}

impl<T> Iterator for ListedStream<T> {
    type Item = thread::Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Ok(file) = self.rx.as_ref()?.recv() {
            return Some(Ok(file));
        }
        // EOF means every file had an outcome. Keep a worker panic distinct
        // from both a normal close and a repository read error.
        self.coordinator.take()?.join().err().map(Err)
    }
}

impl<T> Drop for ListedStream<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.rx.take());
        if let Some(coordinator) = self.coordinator.take()
            && let Err(payload) = coordinator.join()
            && !thread::panicking()
        {
            resume_unwind(payload);
        }
    }
}

pub trait DecryptReadBackend: ReadBackend + Clone + 'static {
    /// Reports a successful read that had to use another copy.
    fn read_warnings(&self) -> &ReadWarningSink;

    /// Decrypts the given data.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to decrypt.
    ///
    /// # Errors
    ///
    /// * If the data could not be decrypted.
    fn decrypt(&self, data: &[u8]) -> RusticResult<Vec<u8>>;

    /// Reads the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `limit` - The most stored bytes the file may have (see
    ///   [`ReadBackend::read_full_at_most`]).
    ///
    /// # Errors
    ///
    /// * If the file could not be read or is longer than `limit`.
    fn read_encrypted_full(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes>;

    /// Reads the given file from partial data.
    ///
    /// # Arguments
    ///
    /// * `data` - The partial data to decrypt.
    /// * `uncompressed_length` - The length of the uncompressed data.
    ///
    /// # Errors
    ///
    /// * If the data could not be decoded.
    /// * If the length of the uncompressed data does not match the given length.
    fn read_encrypted_from_partial(
        &self,
        data: &[u8],
        uncompressed_length: Option<NonZeroU32>,
    ) -> RusticResult<Bytes> {
        let mut data = self.decrypt(data)?;
        if let Some(length) = uncompressed_length {
            data = decode_at_most(&data, length.get().into())?;

            if data.len() != length.get() as usize {
                return Err(RusticError::new(
                    ErrorKind::RepositoryDamage,
                    "Length of uncompressed data `{actual_length}` does not match the given length `{expected_length}`.",
                )
                .attach_context("expected_length", length.get().to_string())
                .attach_context("actual_length", data.len().to_string()));
            }
        }
        Ok(data.into())
    }

    /// Reads the blob `blob_id` stored in file `tpe`/`id` at `location`, decrypts it and
    /// checks that its plaintext hashes to `blob_id`.
    ///
    /// A cached copy that fails any step is replaced by a read from the store (see
    /// [`ReadBackend::read_partial_checked`]).
    ///
    /// # Arguments
    ///
    /// * `file` - The file being read.
    /// * `id` - The id of the file.
    /// * `location` - Where the blob is in the file.
    /// * `blob_id` - The id of the blob.
    ///
    /// # Errors
    ///
    /// * If the location is shorter than the encryption overhead.
    /// * If the file could not be read.
    /// * If the blob could not be decrypted or decompressed.
    /// * If the plaintext does not hash to `blob_id` (code [`BLOB_ID_MISMATCH`]).
    fn read_encrypted_partial(
        &self,
        file: BackendFile,
        id: &Id,
        location: BlobLocation,
        blob_id: &Id,
    ) -> RusticResult<Bytes> {
        let tpe = file.file_type();
        // nonce and MAC; anything shorter is a corrupt index entry
        if location.length < OVERHEAD {
            return Err(RusticError::new(
                ErrorKind::RepositoryDamage,
                "Blob {blob_id} in {tpe}:{id} at {location} is shorter than the encryption overhead. The index is damaged.",
            )
            .attach_context("blob_id", blob_id.to_string())
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_string())
            .attach_context("location", format!("{location:?}")));
        }
        let check = |data: Bytes| -> RusticResult<Bytes> {
            if data.len() != location.length as usize {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "Read {actual} bytes of {tpe}:{id} at {location}, expected {length}.",
                )
                .attach_context("actual", data.len().to_string())
                .attach_context("length", location.length.to_string())
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_context("location", format!("{location:?}")));
            }
            let plain = self
                .read_encrypted_from_partial(&data, location.uncompressed_length)
                .map_err(|err| {
                    RusticError::with_source(
                        err.kind(),
                        "error processing {tpe}:{id} at {location}",
                        err,
                    )
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                    .attach_context("location", format!("{location:?}"))
                })?;
            let actual = hash(&plain);
            if actual != *blob_id {
                return Err(RusticError::new(
                    ErrorKind::RepositoryDamage,
                    "Blob {blob_id} in {tpe}:{id} at {location} does not match its id: its plaintext hashes to {actual}.",
                )
                .attach_context("blob_id", blob_id.to_string())
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_context("location", format!("{location:?}"))
                .attach_context("actual", actual.to_string())
                .attach_error_code(BLOB_ID_MISMATCH));
            }
            Ok(plain)
        };
        self.read_partial_checked(file, id, location.offset, location.length, &check)
    }

    /// Gets the given file with a ceiling on its stored size.
    ///
    /// # Errors
    ///
    /// * If the file could not be read or exceeds the ceiling.
    /// * If it could not be decrypted, decompressed or parsed (code [`FILE_UNDECODABLE`]).
    fn get_file_at_most<F: RepoFile>(&self, id: &F::Id, limit: u32) -> RusticResult<F> {
        let data = if F::ENCRYPTED {
            self.read_encrypted_full(F::TYPE, id, limit)?
        } else {
            self.read_full_at_most(F::TYPE, id, limit)?
        };
        parse_file::<F>(&data, id)
    }

    /// Reads a listed file, separating bad bytes from failures to obtain bytes.
    ///
    /// # Errors
    ///
    /// A failed read returns an error without making a claim about the stored file.
    /// Bytes that fail the id check or decoding become an unreadable entry. A caching
    /// backend already retries a cached id mismatch from the store.
    fn read_listed<F: RepoFile>(
        &self,
        id: F::Id,
        limit: u32,
    ) -> RusticResult<ListedFile<F::Id, F>> {
        let limit = limit.min(stored_file_limit(F::TYPE));
        listed_result(id, self.get_file_at_most::<F>(&id, limit))
    }

    /// Streams all files.
    ///
    /// Note: The result comes in arbitrary order!
    ///
    /// # Arguments
    ///
    /// * `p` - The progress bar.
    ///
    /// # Errors
    ///
    /// Fails if the backend cannot list the files. Individual read outcomes are sent
    /// through the receiver.
    ///
    /// Each file is read with the size its listing gave as a ceiling, so a reply that
    /// claims more than the listing did is refused before it is buffered. Metadata also
    /// has a fixed stored-size ceiling independent of the listing. Config listings can
    /// omit the size, so config uses only the repository config ceiling.
    fn stream_all<F: RepoFile>(
        &self,
        p: &Progress,
    ) -> RusticResult<impl Iterator<Item = RusticResult<ListedFile<F::Id, F>>>> {
        let list = self.list_with_size(F::TYPE)?;
        let list: Vec<_> = list
            .into_iter()
            // The REST config listing reports existence without a size.
            .map(|(id, size)| {
                let limit = if F::TYPE == FileType::Config {
                    MAX_STORED_CONFIG
                } else {
                    size
                };
                (F::Id::from(id), limit)
            })
            .collect();
        Ok(self
            .stream_sized(list, p)?
            .map(|outcome| outcome.unwrap_or_else(|payload| resume_unwind(payload))))
    }

    /// Streams files with a size ceiling per file (see
    /// [`ReadBackend::read_full_at_most`]).
    ///
    /// Failed reads and unreadable files are sent through the receiver.
    fn stream_sized<F: RepoFile>(
        &self,
        list: Vec<(F::Id, u32)>,
        p: &Progress,
    ) -> StreamResult<F::Id, F> {
        p.set_length(list.len() as u64);
        let (tx, rx) = sync_channel(0);
        let be = self.clone();
        let p = p.clone();
        let workers = Parallelism::get().metadata_reads.min(list.len()).max(1);
        let work = Mutex::new(list.into_iter());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);

        // A paused stream blocks only its own readers.
        let coordinator = thread::Builder::new()
            .name("hodd-read-listed".into())
            .spawn(move || {
                let budget = MetadataBudget {
                    share: METADATA_DECODE_BUDGET / workers,
                    stop: &stopped,
                    access: RwLock::default(),
                };
                let worker = || loop {
                    let mut queue = work.lock().unwrap_or_else(PoisonError::into_inner);
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Some((id, limit)) = queue.next() else {
                        break;
                    };
                    drop(queue);
                    let result = budget.read::<F>(&be, &id, limit);
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(result) = result.transpose() else {
                        break;
                    };
                    let file = listed_result(id, result);
                    p.inc(1);
                    if tx.send(file).is_err() {
                        break;
                    }
                };
                thread::scope(|scope| {
                    let read = || {
                        if let Err(payload) = catch_unwind(AssertUnwindSafe(worker)) {
                            stopped.store(true, Ordering::Release);
                            resume_unwind(payload);
                        }
                    };
                    let handles: Vec<_> = (0..workers).map(|_| scope.spawn(read)).collect();
                    for handle in handles {
                        if let Err(payload) = handle.join() {
                            resume_unwind(payload);
                        }
                    }
                });
            })
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Could not start a thread to read repository files.",
                    err,
                )
            })?;
        Ok(ListedStream {
            rx: Some(rx),
            stop,
            coordinator: Some(coordinator),
        })
    }
}

fn undecodable_file(
    tpe: FileType,
    id: &Id,
) -> impl FnOnce(Box<RusticError>) -> Box<RusticError> + '_ {
    move |err| {
        RusticError::with_source(
            ErrorKind::RepositoryDamage,
            "error processing {tpe}:{id}",
            err,
        )
        .attach_context("tpe", tpe.to_string())
        .attach_context("id", id.to_string())
        .attach_error_code(FILE_UNDECODABLE)
    }
}

fn parse_file<F: RepoFile>(data: &[u8], id: &F::Id) -> RusticResult<F> {
    serde_json::from_slice(data).map_err(|err| {
        RusticError::with_source(
            ErrorKind::RepositoryDamage,
            "Failed to deserialize {tpe}:{id} from JSON.",
            err,
        )
        .attach_context("tpe", F::TYPE.to_string())
        .attach_context("id", id.to_hex().as_str())
        .attach_error_code(FILE_UNDECODABLE)
    })
}

fn listed_result<I, F>(id: I, result: RusticResult<F>) -> RusticResult<ListedFile<I, F>> {
    match result {
        Ok(file) => Ok(ListedFile::Read(id, file)),
        Err(err) if err.is_code(FILE_ID_MISMATCH) || err.is_code(FILE_UNDECODABLE) => {
            Ok(ListedFile::Unreadable(id, err))
        }
        Err(err) => Err(err),
    }
}

/// Aggregate zstd output allowance when an enumeration decodes in parallel.
const METADATA_DECODE_BUDGET: usize = 512 << 20;

/// Reserves one share per reader through JSON parsing. A reader that exhausts
/// its share discards its output and retries with exclusive access. The budget
/// accounts for decoded payloads. Stored buffers, codec scratch and parsed
/// objects are outside that accounting.
struct MetadataBudget<'a> {
    share: usize,
    stop: &'a AtomicBool,
    access: RwLock<()>,
}

impl MetadataBudget<'_> {
    fn acquire<T>(&self, lock: impl FnOnce() -> T) -> Option<T> {
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        let guard = lock();
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        Some(guard)
    }

    fn read<F: RepoFile>(
        &self,
        be: &impl DecryptReadBackend,
        id: &F::Id,
        limit: u32,
    ) -> RusticResult<Option<F>> {
        let limit = limit.min(stored_file_limit(F::TYPE));
        if !F::ENCRYPTED {
            return be.get_file_at_most::<F>(id, limit).map(Some);
        }
        let stored = be.read_full_verified_at_most(F::TYPE, id, limit)?;
        let decrypted = be.decrypt(&stored).map_err(undecodable_file(F::TYPE, id))?;
        drop(stored);
        self.decode_and_parse(
            decrypted,
            |plain| parse_file::<F>(plain, id),
            undecodable_file(F::TYPE, id),
        )
    }

    fn decode_and_parse<T>(
        &self,
        decrypted: Vec<u8>,
        parse: impl FnOnce(&[u8]) -> RusticResult<T>,
        wrap_decode_error: impl FnOnce(Box<RusticError>) -> Box<RusticError>,
    ) -> RusticResult<Option<T>> {
        let mut shared =
            self.acquire(|| self.access.read().unwrap_or_else(PoisonError::into_inner));
        if shared.is_none() {
            return Ok(None);
        }
        let mut exclusive = None;
        let Some(plain) = decode_file(decrypted, |frame| {
            let prefix = read_zstd(frame, |reader| read_metadata_prefix(reader, self.share))?;
            if prefix.len() < self.share {
                return Ok(Some(prefix));
            }
            drop(prefix);
            drop(shared.take());
            exclusive =
                self.acquire(|| self.access.write().unwrap_or_else(PoisonError::into_inner));
            if exclusive.is_none() {
                return Ok(None);
            }
            decode_at_most(frame, MAX_DECODED_FILE).map(Some)
        })
        .map_err(wrap_decode_error)?
        else {
            return Ok(None);
        };
        let result = parse(&plain).map(Some);
        drop(plain);
        drop(exclusive);
        drop(shared);
        result
    }
}

pub trait DecryptWriteBackend: WriteBackend + Clone + 'static {
    /// The type of the key.
    type Key: CryptoKey;

    /// Gets the key.
    fn key(&self) -> &Self::Key;

    /// Writes the given data to the backend and returns the id of the data.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `data` - The data to write.
    ///
    /// # Errors
    ///
    /// * If the data could not be written.
    ///
    /// # Returns
    ///
    /// The hash of the written data.
    fn hash_write_full(&self, tpe: FileType, data: &[u8]) -> RusticResult<Id>;

    /// Process some blob data.
    /// This compresses and encrypts the data as requested
    ///
    /// # Returns
    ///
    /// The processed data, the original data length and when compression is used, the uncomressed length
    fn process_data(&self, data: &[u8]) -> RusticResult<(Vec<u8>, u32, Option<NonZeroU32>)>;

    /// Saves the given file.
    ///
    /// # Arguments
    ///
    /// * `file` - The file to save.
    ///
    /// # Errors
    ///
    /// * If the file could not be serialized to json.
    ///
    /// # Returns
    ///
    /// The id of the file.
    fn save_file<F: RepoFile>(&self, file: &F) -> RusticResult<Id> {
        let data = serde_json::to_vec(file).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to serialize file to JSON.",
                err,
            )
            .ask_report()
        })?;

        if F::ENCRYPTED {
            self.hash_write_full(F::TYPE, &data)
        } else {
            let id = hash(&data);
            check_at_most(F::TYPE, &id, data.len() as u64, stored_file_limit(F::TYPE))?;
            self.write_bytes(F::TYPE.into(), &id, data.into())?;
            Ok(id)
        }
    }
}

/// A backend that can decrypt data.
///
/// # Type Parameters
///
/// * `C` - The type of the key to decrypt the backend with.
#[derive(Clone)]
pub struct DecryptBackend<C: CryptoKey> {
    /// The backend to decrypt.
    be: Arc<dyn WriteBackend>,
    /// The key to decrypt the backend with.
    key: C,
    /// The compression level to use for zstd.
    zstd: Option<i32>,
    /// Whether to do an extra verification by decompressing and decrypting the data
    extra_verify: bool,
    read_warnings: ReadWarningSink,
}

/// Redacts the key whatever `C`'s own `Debug` prints.
impl<C: CryptoKey> fmt::Debug for DecryptBackend<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecryptBackend")
            .field("be", &self.be)
            .field("key", &format_args!("[redacted]"))
            .field("zstd", &self.zstd)
            .field("extra_verify", &self.extra_verify)
            .field("read_warnings", &format_args!("<sink>"))
            .finish()
    }
}

impl<C: CryptoKey> DecryptBackend<C> {
    /// Creates a decrypt backend with the repository's write settings.
    ///
    /// # Errors
    ///
    /// * If the repository's compression settings are invalid.
    pub fn new(
        be: Arc<dyn WriteBackend>,
        key: C,
        config: &ConfigFile,
        read_warnings: ReadWarningSink,
    ) -> RusticResult<Self> {
        Ok(Self {
            be,
            key,
            zstd: config.zstd()?,
            extra_verify: config.extra_verify(),
            read_warnings,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_write_settings(
        be: Arc<dyn WriteBackend>,
        key: C,
        zstd: Option<i32>,
        extra_verify: bool,
    ) -> Self {
        Self {
            be,
            key,
            zstd,
            extra_verify,
            read_warnings: Arc::new(crate::repository::log_read_warning),
        }
    }

    /// encrypt and potentially compress a repository file
    fn encrypt_file(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        let data_encrypted = match self.zstd {
            Some(_) if data.len() as u64 > MAX_DECODED_FILE => {
                return Err(RusticError::new(
                    ErrorKind::Internal,
                    "A repository file of {length} bytes is over the {limit} bytes a compressed file may decode to; readers would refuse it.",
                )
                .attach_context("length", data.len().to_string())
                .attach_context("limit", MAX_DECODED_FILE.to_string()));
            }
            Some(level) => {
                let mut out = vec![2_u8];
                zstd_encode_into(data, level, &mut out).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Internal,
                        "Compressing and appending data failed. The data may be corrupted.",
                        err,
                    )
                    .attach_context("compression_level", level.to_string())
                })?;

                self.key().encrypt_data(&out)?
            }
            None => self.key().encrypt_data(data)?,
        };
        Ok(data_encrypted)
    }

    fn very_file(&self, data_encrypted: &[u8], data: &[u8]) -> RusticResult<()> {
        if self.extra_verify {
            let check_data = decrypt_file(&self.key, data_encrypted)
                .map_err(|err| err.overwrite_kind(ErrorKind::Verification))?;
            if data != check_data {
                return Err(
                    RusticError::new(
                        ErrorKind::Verification,
                        "Write verification failed: decrypting and decompressing the prepared data changed its contents.",
                    ).attach_error_code(ErrorCode::VerificationMismatch)
                );
            }
        }
        Ok(())
    }

    /// encrypt and potentially compress some data
    fn encrypt_data(&self, data: &[u8]) -> RusticResult<(Vec<u8>, u32, Option<NonZeroU32>)> {
        let data_len: u32 = data.len().try_into().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to convert data length `{length}` to u32.",
                err,
            )
            .attach_context("length", data.len().to_string())
            .ask_report()
        })?;

        let (data_encrypted, uncompressed_length) = match self.zstd {
            None => (self.key.encrypt_data(data)?, None),
            // compress if requested
            Some(level) => {
                let mut compressed = Vec::new();
                zstd_encode_into(data, level, &mut compressed).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Internal,
                        "Failed to encode zstd compressed data. The data may be corrupted.",
                        err,
                    )
                    .attach_context("compression_level", level.to_string())
                })?;
                (
                    self.key.encrypt_data(&compressed)?,
                    NonZeroU32::new(data_len),
                )
            }
        };
        Ok((data_encrypted, data_len, uncompressed_length))
    }

    fn very_data(
        &self,
        data_encrypted: &[u8],
        uncompressed_length: Option<NonZeroU32>,
        data: &[u8],
    ) -> RusticResult<()> {
        if self.extra_verify {
            let data_check = self
                .read_encrypted_from_partial(data_encrypted, uncompressed_length)
                .map_err(|err| err.overwrite_kind(ErrorKind::Verification))?;

            if data != data_check {
                return Err(
                    RusticError::new(
                        ErrorKind::Verification,
                        "Write verification failed: decrypting and decompressing the prepared data changed its contents.",
                    ).attach_error_code(ErrorCode::VerificationMismatch)
                );
            }
        }

        Ok(())
    }
}

impl<C: CryptoKey> DecryptWriteBackend for DecryptBackend<C> {
    /// The type of the key.
    type Key = C;

    /// Gets the key.
    fn key(&self) -> &Self::Key {
        &self.key
    }

    /// Writes the given data to the backend and returns the id of the data.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `data` - The data to write.
    ///
    /// # Errors
    ///
    /// * If the data could not be encoded.
    ///
    /// # Returns
    ///
    /// The id of the data.
    fn hash_write_full(&self, tpe: FileType, data: &[u8]) -> RusticResult<Id> {
        let data_encrypted = self.encrypt_file(data)?;

        let id = hash(&data_encrypted);
        check_at_most(
            tpe,
            &id,
            data_encrypted.len() as u64,
            stored_file_limit(tpe),
        )?;
        self.very_file(&data_encrypted, data)?;

        self.write_bytes(tpe.into(), &id, data_encrypted.into())?;
        Ok(id)
    }

    fn process_data(&self, data: &[u8]) -> RusticResult<(Vec<u8>, u32, Option<NonZeroU32>)> {
        let (data_encrypted, data_len, uncompressed_length) = self.encrypt_data(data)?;

        self.very_data(&data_encrypted, uncompressed_length, data)?;

        Ok((data_encrypted, data_len, uncompressed_length))
    }
}

impl<C: CryptoKey> DecryptReadBackend for DecryptBackend<C> {
    fn read_warnings(&self) -> &ReadWarningSink {
        &self.read_warnings
    }

    /// Decrypts the given data.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to decrypt.
    ///
    /// # Returns
    ///
    /// A vector containing the decrypted data.
    fn decrypt(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        self.key.decrypt_data(data)
    }

    /// Reads encrypted data from the backend.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the stored data does not hash to `id` (except for the config).
    /// * If the backend does not support decryption.
    /// * If the data could not be decoded.
    fn read_encrypted_full(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        decrypt_file(
            &self.key,
            &self.be.read_full_verified_at_most(tpe, id, limit)?,
        )
        .map_err(undecodable_file(tpe, id))
        .map(Into::into)
    }
}

impl<C: CryptoKey> ReadBackend for DecryptBackend<C> {
    fn location(&self) -> String {
        self.be.location()
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        self.be.list(tpe)
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.be.list_with_size(tpe)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.be.read_partial(tpe, id, offset, length)
    }

    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.be.read_full_at_most(tpe, id, limit)
    }

    fn read_full_verified_at_most(
        &self,
        tpe: FileType,
        id: &Id,
        limit: u32,
    ) -> RusticResult<Bytes> {
        self.be.read_full_verified_at_most(tpe, id, limit)
    }

    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        self.be.read_full_into(tpe, id, sink)
    }

    fn read_partial_checked(
        &self,
        file: BackendFile,
        id: &Id,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
    ) -> RusticResult<Bytes> {
        self.be
            .read_partial_checked(file, id, offset, length, check)
    }
}

impl<C: CryptoKey> WriteBackend for DecryptBackend<C> {
    fn create(&self) -> RusticResult<()> {
        self.be.create()
    }

    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        self.be.write_bytes(file, id, content)
    }

    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.be.write_new(tpe, id, content)
    }

    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        self.be.remove(tpe, id)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        backend::scripted::{Call, Reply, ScriptedBackend},
        crypto::aespoly1305::Key,
        progress::{NoProgress, Progress},
        repofile::indexfile::{IndexFile, IndexId},
    };
    use anyhow::Result;

    use super::*;

    fn init(extra_verify: bool) -> Result<(DecryptBackend<Key>, &'static [u8])> {
        let be = Arc::new(ScriptedBackend::new(|call| {
            panic!("unexpected backend call: {call:?}")
        }));
        let key = Key::new()?;
        let be = DecryptBackend::with_write_settings(be, key, Some(0), extra_verify);
        let data = b"{test}"; // Note we use braces as this should be detected as valid json
        Ok((be, data))
    }

    /// A decrypt backend whose store serves `stored` for every full and partial read.
    fn serving(stored: &[u8]) -> Result<DecryptBackend<Key>> {
        let stored = Bytes::copy_from_slice(stored);
        let mock = ScriptedBackend::new(move |call| match *call {
            Call::Read(tpe, id, limit) => {
                check_at_most(tpe, &id, stored.len() as u64, limit)?;
                Ok(Reply::Bytes(stored.clone()))
            }
            Call::ReadPartial(_, _, offset, length) => Ok(Reply::Bytes(
                stored.slice(offset as usize..(offset + length) as usize),
            )),
            _ => panic!("unexpected backend call: {call:?}"),
        });
        Ok(DecryptBackend::with_write_settings(
            Arc::new(mock),
            Key::new()?,
            Some(0),
            false,
        ))
    }

    #[test]
    fn listed_index_reads_clamp_the_advertised_size() -> Result<()> {
        use crate::{FILE_TOO_LARGE, repofile::indexfile::IndexFile};

        let mock = ScriptedBackend::new(|call| match *call {
            Call::Read(FileType::Index, id, MAX_STORED_METADATA) => {
                check_at_most(
                    FileType::Index,
                    &id,
                    u64::from(MAX_STORED_METADATA) + 1,
                    MAX_STORED_METADATA,
                )?;
                Ok(Reply::Bytes(Bytes::new()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(1);
        let be = DecryptBackend::with_write_settings(Arc::new(mock), Key::new()?, None, false);
        let Err(err) = be.read_listed::<IndexFile>(Id::random()?.into(), u32::MAX) else {
            anyhow::bail!("an oversized listed index was accepted");
        };
        assert!(err.is_code(FILE_TOO_LARGE));
        Ok(())
    }

    fn stream_of(
        count: usize,
        read: impl Fn(usize) + Send + Sync + 'static,
    ) -> Result<ListedStream<RusticResult<ListedFile<IndexId, IndexFile>>>> {
        let mut files = std::collections::HashMap::with_capacity(count);
        let mut list = Vec::with_capacity(count);
        for i in 0..count {
            let id = hash(&i.to_le_bytes());
            _ = files.insert(id, i);
            list.push((id.into(), 100));
        }
        let mock = ScriptedBackend::new(move |call| match call {
            Call::Read(FileType::Index, id, _) => {
                read(files[id]);
                Ok(Reply::Bytes(Bytes::new()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        });
        let be = DecryptBackend::with_write_settings(Arc::new(mock), Key::new()?, None, false);
        Ok(be.stream_sized::<IndexFile>(list, &Progress::new(NoProgress))?)
    }

    #[test]
    fn a_stream_reads_no_more_files_at_once_than_its_limit() -> Result<()> {
        use std::sync::atomic::AtomicUsize;

        let r = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let m = most.clone();
        let rx = stream_of(24, move |_| {
            let now = r.fetch_add(1, Ordering::SeqCst) + 1;
            _ = m.fetch_max(now, Ordering::SeqCst);
            thread::sleep(std::time::Duration::from_millis(10));
            _ = r.fetch_sub(1, Ordering::SeqCst);
        })?;
        assert_eq!(rx.count(), 24);
        let most = most.load(Ordering::SeqCst);
        assert!(
            most <= Parallelism::get().metadata_reads,
            "{most} reads at once"
        );
        Ok(())
    }

    #[test]
    fn metadata_results_do_not_wait_for_the_first_read() -> Result<()> {
        let (release, wait) = sync_channel(1);
        let wait = Mutex::new(wait);
        let mut stream = stream_of(2, move |i| {
            if i == 0 {
                assert!(
                    wait.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .is_ok()
                );
            }
        })?;
        // The test backend returns empty bytes under nonmatching IDs.
        for i in [1_usize, 0] {
            let Some(Ok(Ok(ListedFile::Unreadable(id, _)))) = stream.next() else {
                anyhow::bail!("expected an unreadable entry");
            };
            assert_eq!(*id, hash(&i.to_le_bytes()));
            if i == 1 {
                release.send(())?;
            }
        }
        assert!(stream.next().is_none());
        Ok(())
    }

    #[test]
    fn paused_stream_is_independent_and_drop_joins_its_readers() -> Result<()> {
        let (started, reads) = sync_channel(16);
        let owner = Arc::new(started);
        let reader = Arc::clone(&owner);
        let paused = stream_of(100, move |_| {
            assert!(reader.try_send(()).is_ok());
        })?;
        for _ in 0..Parallelism::get().metadata_reads {
            reads.recv_timeout(std::time::Duration::from_secs(5))?;
        }
        assert_eq!(stream_of(8, |_| {})?.count(), 8);
        drop(paused);
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(reads.try_iter().count(), 0);
        Ok(())
    }

    #[test]
    fn a_panicking_read_ends_the_stream_with_an_error() -> Result<()> {
        let rx = stream_of(3, |_| std::panic::panic_any(123_u32))?;
        let outcomes: Vec<_> = rx.collect();
        let Some(Err(payload)) = outcomes.last() else {
            anyhow::bail!("missing terminal worker panic");
        };
        assert_eq!(payload.downcast_ref::<u32>(), Some(&123));
        Ok(())
    }

    #[test]
    fn decode_at_most_stops_at_the_given_length() -> Result<()> {
        let plain = vec![7_u8; 100_000];
        let mut frame = Vec::new();
        zstd_encode_into(&plain, 0, &mut frame).map_err(anyhow::Error::from_boxed)?;

        assert_eq!(decode_at_most(&frame, 100_000)?, plain);
        // concatenated frames decode as one stream
        let mut two = frame.clone();
        zstd_encode_into(b"tail", 0, &mut two).map_err(anyhow::Error::from_boxed)?;
        assert_eq!(decode_at_most(&two, 100_004)?.len(), 100_004);
        // a damaged length: more output than claimed is refused, a huge claim only
        // yields what the data holds (the exact-length check is the caller's)
        assert!(decode_at_most(&frame, 10).is_err());
        assert_eq!(decode_at_most(&frame, MAX_DECODED_FILE)?.len(), 100_000);
        // an exact-length prefix followed by a truncated frame or garbage is refused
        let mut truncated = frame.clone();
        truncated.extend_from_slice(&frame[..frame.len() / 2]);
        assert!(decode_at_most(&truncated, 100_000).is_err());
        let mut garbage = frame;
        garbage.extend_from_slice(b"garbage");
        assert!(decode_at_most(&garbage, 100_000).is_err());
        Ok(())
    }

    #[test]
    fn metadata_prefix_caps_the_buffer_capacity() -> Result<()> {
        let share = 21_000;
        let output = read_metadata_prefix(io::repeat(b'x'), share)?;
        assert_eq!(output.len(), share);
        assert!(output.capacity() <= share);
        Ok(())
    }

    #[test]
    fn metadata_decode_uses_exclusive_access_only_above_its_share() -> Result<()> {
        let budget = MetadataBudget {
            share: 64,
            stop: &AtomicBool::new(false),
            access: RwLock::default(),
        };
        for (length, exclusive) in [(63, false), (64, true), (1_000, true)] {
            let data = vec![b'['; length];
            let mut frame = vec![2];
            zstd_encode_into(&data, 0, &mut frame).map_err(anyhow::Error::from_boxed)?;
            let parsed = budget.decode_and_parse(
                frame,
                |decoded| {
                    assert_eq!(decoded, data);
                    assert_eq!(budget.access.try_read().is_err(), exclusive);
                    assert!(budget.access.try_write().is_err());
                    Ok(())
                },
                std::convert::identity,
            )?;
            assert_eq!(parsed, Some(()));
            assert!(budget.access.try_write().is_ok());
        }
        Ok(())
    }

    #[test]
    fn metadata_decode_observes_stop_around_budget_lock_acquisition() -> Result<()> {
        let stop = AtomicBool::new(false);
        let budget = MetadataBudget {
            share: 64,
            stop: &stop,
            access: RwLock::default(),
        };

        // Model cancellation while the lock call is pending.
        let acquired = budget.acquire(|| {
            stop.store(true, Ordering::Release);
            budget
                .access
                .write()
                .unwrap_or_else(PoisonError::into_inner)
        });
        assert!(acquired.is_none());
        drop(acquired);
        assert!(budget.access.try_write().is_ok());

        let acquired: Option<()> = budget.acquire(|| panic!("lock attempted after stop"));
        assert!(acquired.is_none());
        let cancelled = budget.decode_and_parse::<()>(
            vec![2],
            |_| panic!("parse attempted after stop"),
            |_| panic!("decode attempted after stop"),
        )?;
        assert!(cancelled.is_none());
        Ok(())
    }

    #[test]
    fn metadata_decode_releases_exclusive_access_after_bad_input() -> Result<()> {
        let budget = MetadataBudget {
            share: 64,
            stop: &AtomicBool::new(false),
            access: RwLock::default(),
        };
        let mut frame = vec![2];
        zstd_encode_into(&[b'['; 1000], 0, &mut frame).map_err(anyhow::Error::from_boxed)?;
        frame.extend_from_slice(b"garbage");
        assert!(
            budget
                .decode_and_parse(frame, |_| Ok(()), std::convert::identity)
                .is_err()
        );
        assert!(budget.access.try_write().is_ok());
        Ok(())
    }

    #[test]
    fn reused_codec_handles_level_changes_and_interrupted_decodes() -> Result<()> {
        let data = b"reusable zstd state".repeat(8192);
        for level in [0, -3, 6, 0] {
            let mut frame = Vec::new();
            zstd_encode_into(&data, level, &mut frame).map_err(anyhow::Error::from_boxed)?;
            let config = EncoderConfig::default().with_level(Level::try_from(level)?);
            assert_eq!(frame, Compressor::new(config)?.compress(&data)?);
            assert!(decode_at_most(&frame, 1).is_err());
            assert_eq!(decode_at_most(&frame, data.len() as u64)?, data);
        }
        Ok(())
    }

    #[test]
    fn decrypt_file_decodes_a_compressed_file() -> Result<()> {
        let (be, _) = init(false)?;
        let plain = vec![b'['; 100_000];
        let stored = be.encrypt_file(&plain)?;
        assert_eq!(be.key().decrypt_data(&stored)?[0], 2);
        assert_eq!(decrypt_file(&be.key, &stored)?, plain);
        Ok(())
    }

    #[test]
    fn read_encrypted_full_checks_the_file_id() -> Result<()> {
        let (be, data) = init(false)?;
        let stored = be.encrypt_file(data)?;
        let be = DecryptBackend {
            key: be.key,
            ..serving(&stored)?
        };
        let id = hash(&stored);

        assert_eq!(
            &*be.read_encrypted_full(FileType::Snapshot, &id, u32::MAX)?,
            data
        );
        let other = Id::random()?;
        for tpe in [FileType::Snapshot, FileType::Index] {
            let err = be.read_encrypted_full(tpe, &other, u32::MAX).unwrap_err();
            assert!(err.is_code(FILE_ID_MISMATCH), "{err}");
        }
        // the config has a fixed name and is not checked
        assert_eq!(
            &*be.read_encrypted_full(FileType::Config, &Id::default(), u32::MAX)?,
            data
        );
        // a file longer than its ceiling is refused
        #[allow(clippy::cast_possible_truncation)]
        let short = stored.len() as u32 - 1;
        assert!(
            be.read_encrypted_full(FileType::Snapshot, &id, short)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn read_encrypted_partial_checks_the_blob_id() -> Result<()> {
        let (be, data) = init(false)?;
        let (stored, _, uncompressed_length) = be.encrypt_data(data)?;
        let be = DecryptBackend {
            key: be.key,
            ..serving(&stored)?
        };
        let location = BlobLocation {
            offset: 0,
            length: stored.len().try_into()?,
            uncompressed_length,
        };
        let pack = Id::random()?;

        let file = BackendFile::Pack(crate::BlobType::Data);
        let blob = be.read_encrypted_partial(file, &pack, location, &hash(data))?;
        assert_eq!(&*blob, data);

        let err = be
            .read_encrypted_partial(file, &pack, location, &Id::random()?)
            .unwrap_err();
        assert!(err.is_code(BLOB_ID_MISMATCH), "{err}");

        let short = BlobLocation {
            length: 31,
            ..location
        };
        assert!(
            be.read_encrypted_partial(file, &pack, short, &hash(data))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_ok() -> Result<()> {
        let (be, data) = init(true)?;
        let data_encrypted = be.encrypt_file(data)?;
        be.very_file(&data_encrypted, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_no_test() -> Result<()> {
        let (be, data) = init(false)?;
        let mut data_encrypted = be.encrypt_file(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // won't be detected
        be.very_file(&data_encrypted, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_nok() -> Result<()> {
        let (be, data) = init(true)?;
        let mut data_encrypted = be.encrypt_file(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // will be detected
        assert!(be.very_file(&data_encrypted, data).is_err());
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_ok() -> Result<()> {
        let (be, data) = init(true)?;
        let (data_encrypted, _, ul) = be.encrypt_data(data)?;
        be.very_data(&data_encrypted, ul, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_no_test() -> Result<()> {
        let (be, data) = init(false)?;
        let (mut data_encrypted, _, ul) = be.encrypt_data(data)?;
        // modify some data
        data_encrypted[0] = !data_encrypted[0];
        // won't be detected
        be.very_data(&data_encrypted, ul, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_nok() -> Result<()> {
        let (be, data) = init(true)?;
        let (mut data_encrypted, _, ul) = be.encrypt_data(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // will be detected
        assert!(be.very_data(&data_encrypted, ul, data).is_err());
        Ok(())
    }
}
