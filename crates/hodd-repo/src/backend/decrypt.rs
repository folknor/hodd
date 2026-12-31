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
    BackendFile, BytesList, ReadWarningSink,
    backend::{
        BLOB_ID_MISMATCH, BLOB_UNDECODABLE, FILE_ID_MISMATCH, FILE_TOO_LARGE, FILE_UNDECODABLE,
        FileSink, FileType, ReadBackend, WriteBackend, check_at_most,
    },
    blob::BlobLocation,
    crypto::{CryptoKey, OVERHEAD, hasher::hash},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    parallelism::METADATA_READS,
    repofile::{RepoConfig, RepoFile},
};

thread_local! {
    static ENCODER: RefCell<Compressor> = RefCell::new(Compressor::default());
    static DECODER: RefCell<Decompressor> = RefCell::new(Decompressor::default());
}

/// Appends the zstd frame for `data` at `level` to `out`.
fn zstd_encode_into(
    data: &[u8],
    level: Level,
    out: &mut Vec<u8>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
    decode_decrypted_file(key.decrypt_data(data)?)
}

/// The decoding half of [`decrypt_file`], for plaintext a caller already authenticated.
pub(crate) fn decode_decrypted_file(decrypted: Vec<u8>) -> RusticResult<Vec<u8>> {
    decode_file(decrypted, |frame| decode_at_most(frame, MAX_DECODED_FILE))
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
pub(crate) trait DecryptFullBackend: DecryptWriteBackend + DecryptReadBackend {}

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
    #[cfg(test)]
    worker_count: Receiver<usize>,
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

pub(crate) trait DecryptReadBackend: ReadBackend + Clone + 'static {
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

    /// Reads the stored bytes of a whole repository file, checked against its id.
    ///
    /// The one bounded read of a typed file: `listed` (the size a listing gave, or
    /// `u32::MAX` when none did) can only tighten [`FileType::max_stored`].
    ///
    /// # Errors
    ///
    /// * If the file could not be read, fails its id check, or is longer than the
    ///   tighter of the two bounds (code `FILE_TOO_LARGE`).
    fn read_stored(&self, tpe: FileType, id: &Id, listed: u32) -> RusticResult<Bytes> {
        self.read_full_verified_at_most(tpe, id, listed.min(tpe.max_stored()), self.read_warnings())
    }

    /// Reads the given file through [`Self::read_stored`], then decrypts and
    /// decompresses it. A compressed file decodes to at most [`MAX_DECODED_FILE`] bytes.
    ///
    /// # Errors
    ///
    /// * See [`Self::read_stored`].
    /// * If it cannot be decrypted or decompressed (code [`FILE_UNDECODABLE`]).
    fn read_encrypted_full(&self, tpe: FileType, id: &Id, listed: u32) -> RusticResult<Bytes> {
        let stored = self.read_stored(tpe, id, listed)?;
        self.decrypt(&stored)
            .and_then(|decrypted| {
                decode_file(decrypted, |frame| decode_at_most(frame, MAX_DECODED_FILE))
            })
            .map_err(undecodable_file(tpe, id))
            .map(Into::into)
    }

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
    /// A cached copy that fails any step is replaced by a read from the store, and bytes
    /// from the store that may have been damaged on the way are read a second time (see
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
    /// * If the file could not be read.
    /// * If the location is shorter than the encryption overhead, or the blob could not be
    ///   decrypted, or decompressed to the length the index gives (code
    ///   [`BLOB_UNDECODABLE`]).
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
            .attach_context("location", format!("{location:?}"))
            .attach_error_code(BLOB_UNDECODABLE));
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
                        ErrorKind::RepositoryDamage,
                        "Blob {blob_id} in {tpe}:{id} at {location} could not be decoded as the index describes it. The data or the index may be damaged.",
                        err,
                    )
                    .attach_context("blob_id", blob_id.to_string())
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                    .attach_context("location", format!("{location:?}"))
                    .attach_error_code(BLOB_UNDECODABLE)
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
        self.read_partial_checked(
            file,
            id,
            location.offset,
            location.length,
            &check,
            self.read_warnings(),
        )
    }

    /// Gets the given file, bounded as [`Self::read_stored`] bounds it.
    ///
    /// # Errors
    ///
    /// * See [`Self::read_stored`].
    /// * If it could not be decrypted, decompressed or parsed (code [`FILE_UNDECODABLE`]).
    fn get_file_at_most<F: RepoFile>(&self, id: &F::Id, listed: u32) -> RusticResult<F> {
        let data = if F::ENCRYPTED {
            self.read_encrypted_full(F::TYPE, id, listed)?
        } else {
            self.read_stored(F::TYPE, id, listed)?
        };
        parse_file::<F>(&data, id)
    }

    /// Streams all files.
    ///
    /// Note: The result comes in arbitrary order!
    ///
    /// # Errors
    ///
    /// Fails if the backend cannot list the files. Individual read outcomes are sent
    /// through the receiver.
    ///
    /// Each file is read with the size its listing gave as a ceiling, so a reply that
    /// claims more than the listing did is refused before it is buffered. Every file is
    /// also bounded by [`FileType::max_stored`]. Config listings can omit the size, so
    /// config is bounded by its type alone.
    fn stream_all<F: RepoFile>(
        &self,
    ) -> RusticResult<impl Iterator<Item = RusticResult<ListedFile<F::Id, F>>>> {
        let list = self.list_with_size(F::TYPE)?;
        let list: Vec<_> = list
            .into_iter()
            // The REST config listing reports existence without a size.
            .map(|(id, size)| {
                let limit = if F::TYPE == FileType::Config {
                    u32::MAX
                } else {
                    size
                };
                (F::Id::from(id), limit)
            })
            .collect();
        Ok(self
            .stream_sized(list)?
            .map(|outcome| outcome.unwrap_or_else(|payload| resume_unwind(payload))))
    }

    /// Streams files with a size ceiling per file (see
    /// [`ReadBackend::read_full_at_most`]).
    ///
    /// Failed reads and unreadable files are sent through the receiver.
    fn stream_sized<F: RepoFile>(&self, list: Vec<(F::Id, u32)>) -> StreamResult<F::Id, F> {
        let (tx, rx) = sync_channel(0);
        let be = self.clone();
        let workers = METADATA_READS.min(list.len()).max(1);
        let work = Mutex::new(list.into_iter());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        #[cfg(test)]
        let (spawned, worker_count) = sync_channel(1);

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
                    // A read callback cannot distinguish a missing worker from a late one.
                    #[cfg(test)]
                    let _ = spawned.send(handles.len());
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
            #[cfg(test)]
            worker_count,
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
        Err(err)
            if err.is_code(FILE_ID_MISMATCH)
                || err.is_code(FILE_UNDECODABLE)
                || err.is_code(FILE_TOO_LARGE) =>
        {
            Ok(ListedFile::Unreadable(id, err))
        }
        // The id is not added here: a backend's read error names the file already (see
        // `ReadBackend`).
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
        listed: u32,
    ) -> RusticResult<Option<F>> {
        if !F::ENCRYPTED {
            return be.get_file_at_most::<F>(id, listed).map(Some);
        }
        let stored = be.read_stored(F::TYPE, id, listed)?;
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

pub(crate) trait DecryptWriteBackend: WriteBackend + Clone + 'static {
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
    /// Encrypts the data and compresses nonempty data when requested.
    ///
    /// # Returns
    ///
    /// The processed data, the original data length and, when compressed, the uncompressed length.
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
            check_at_most(F::TYPE, &id, data.len() as u64, F::TYPE.max_stored())?;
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
    /// The zstd level to write with; `None` writes uncompressed.
    zstd: Option<Level>,
    /// Check prepared bytes before upload. Repair and copy must verify unconditionally
    /// and also read back the stored result before relying on it.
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
    pub fn new(
        be: Arc<dyn WriteBackend>,
        key: C,
        config: &RepoConfig,
        read_warnings: ReadWarningSink,
    ) -> Self {
        Self {
            be,
            key,
            zstd: config.compression(),
            extra_verify: config.extra_verify(),
            read_warnings,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_write_settings(
        be: Arc<dyn WriteBackend>,
        key: C,
        zstd: Option<Level>,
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

    /// Encodes `data` as a repository file of type `tpe` and gives it its id, without
    /// writing it.
    pub(crate) fn prepare_file(&self, tpe: FileType, data: &[u8]) -> RusticResult<(Id, Vec<u8>)> {
        let data_encrypted = self.encrypt_file(data)?;

        let id = hash(&data_encrypted);
        check_at_most(tpe, &id, data_encrypted.len() as u64, tpe.max_stored())?;
        self.verify_file(&data_encrypted, data)?;
        Ok((id, data_encrypted))
    }

    fn verify_file(&self, data_encrypted: &[u8], data: &[u8]) -> RusticResult<()> {
        if self.extra_verify {
            let check_data = decrypt_file(&self.key, data_encrypted).map_err(|mut err| {
                err.overwrite_kind(ErrorKind::Verification);
                err
            })?;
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

        // The pack index uses a nonzero original length to mark a compressed blob.
        let (data_encrypted, uncompressed_length) = match (self.zstd, NonZeroU32::new(data_len)) {
            (Some(level), Some(length)) => {
                let mut compressed = Vec::new();
                zstd_encode_into(data, level, &mut compressed).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Internal,
                        "Failed to encode zstd compressed data. The data may be corrupted.",
                        err,
                    )
                    .attach_context("compression_level", level.to_string())
                })?;
                (self.key.encrypt_data(&compressed)?, Some(length))
            }
            _ => (self.key.encrypt_data(data)?, None),
        };
        Ok((data_encrypted, data_len, uncompressed_length))
    }

    fn verify_data(
        &self,
        data_encrypted: &[u8],
        uncompressed_length: Option<NonZeroU32>,
        data: &[u8],
    ) -> RusticResult<()> {
        if self.extra_verify {
            let data_check = self
                .read_encrypted_from_partial(data_encrypted, uncompressed_length)
                .map_err(|mut err| {
                    err.overwrite_kind(ErrorKind::Verification);
                    err
                })?;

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
        let (id, data_encrypted) = self.prepare_file(tpe, data)?;
        self.write_bytes(tpe.into(), &id, data_encrypted.into())?;
        Ok(id)
    }

    fn process_data(&self, data: &[u8]) -> RusticResult<(Vec<u8>, u32, Option<NonZeroU32>)> {
        let (data_encrypted, data_len, uncompressed_length) = self.encrypt_data(data)?;

        self.verify_data(&data_encrypted, uncompressed_length, data)?;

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
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        self.be.read_full_verified_at_most(tpe, id, limit, warnings)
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
        warnings: &ReadWarningSink,
    ) -> RusticResult<Bytes> {
        self.be
            .read_partial_checked(file, id, offset, length, check, warnings)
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
        crypto::{NONCE_LEN, aespoly1305::Key},
        repofile::{
            configfile::{ConfigFile, RepositoryId},
            indexfile::{IndexFile, IndexId},
            keyfile::find_key,
        },
    };
    use anyhow::Result;

    use super::*;

    fn init(extra_verify: bool) -> Result<(DecryptBackend<Key>, &'static [u8])> {
        let be = Arc::new(ScriptedBackend::new(|call| {
            panic!("unexpected backend call: {call:?}")
        }));
        let key = Key::new()?;
        let be = DecryptBackend::with_write_settings(be, key, Some(Level::DEFAULT), extra_verify);
        let data = b"{test}"; // Note we use braces as this should be detected as valid json
        Ok((be, data))
    }

    /// A decrypt backend whose store serves `stored` for every full and partial read.
    fn serving(stored: &[u8], key: Key) -> DecryptBackend<Key> {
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
        DecryptBackend::with_write_settings(Arc::new(mock), key, Some(Level::DEFAULT), false)
    }

    const RESTIC_CONFIG: &[u8] = include_bytes!("../../tests/fixtures/restic-v2/config.bin");

    fn restic_fixture_key() -> Result<Key> {
        let data = Bytes::from_static(include_bytes!("../../tests/fixtures/restic-v2/key.bin"));
        let id = hash(&data);
        let size = u32::try_from(data.len())?;
        let backend = ScriptedBackend::new(move |call| match *call {
            Call::List(FileType::Key) => Ok(Reply::List(vec![(id, size)])),
            Call::Read(FileType::Key, key_id, limit) if key_id == id && limit == size => {
                Ok(Reply::Bytes(data.clone()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        });
        let warnings: ReadWarningSink = Arc::new(crate::repository::log_read_warning);
        let found = find_key(&backend, &"hodd-restic-fixture", RESTIC_CONFIG, &warnings)?;
        assert_eq!(*found.id, id);
        Ok(found.key)
    }

    #[test]
    fn opens_a_restic_key_and_config() -> Result<()> {
        let key = restic_fixture_key()?;
        let config: ConfigFile = serde_json::from_slice(&decrypt_file(&key, RESTIC_CONFIG)?)?;
        assert_eq!(config.version, 2);
        assert_eq!(config.chunker_polynomial, 0x002a_da07_b7f1_4555);
        let parsed = RepoConfig::parse(&config)?;
        assert_eq!(
            parsed.id,
            "6d070e3ec335e29315950e31e70d4b5a69f17ff55a969de3899f8c833645b07e"
                .parse::<RepositoryId>()?
        );
        Ok(())
    }

    #[test]
    fn reads_restic_indexes_and_packed_data() -> Result<()> {
        let key = restic_fixture_key()?;
        let compressed = b"restic fixture payload\n".repeat(1000);
        for (index, pack, plain, uncompressed_length) in [
            (
                &include_bytes!("../../tests/fixtures/restic-v2/compressed-index.bin")[..],
                &include_bytes!("../../tests/fixtures/restic-v2/compressed-pack.bin")[..],
                compressed.as_slice(),
                NonZeroU32::new(23_000),
            ),
            (
                &include_bytes!("../../tests/fixtures/restic-v2/raw-index.bin")[..],
                &include_bytes!("../../tests/fixtures/restic-v2/raw-pack.bin")[..],
                &b"raw restic fixture\n"[..],
                None,
            ),
        ] {
            // Version 2 indexes use the whole-file compression marker. Pack blobs
            // instead signal compression through the index's uncompressed length.
            assert_eq!(key.decrypt_data(index)?.first(), Some(&2));
            let index: IndexFile = serde_json::from_slice(&decrypt_file(&key, index)?)?;
            let pack_id = hash(pack);
            let entry = index
                .packs
                .iter()
                .find(|entry| *entry.id == pack_id)
                .ok_or_else(|| anyhow::anyhow!("fixture data pack is missing from index"))?;
            let [blob] = entry.blobs.as_slice() else {
                anyhow::bail!("expected exactly one data blob in the fixture pack");
            };
            assert_eq!(blob.tpe, crate::BlobType::Data);
            assert_eq!(blob.location.uncompressed_length, uncompressed_length);

            let backend = serving(pack, key.clone());
            let decoded = backend.read_encrypted_partial(
                BackendFile::Pack(blob.tpe),
                &pack_id,
                blob.location,
                &blob.id,
            )?;
            assert_eq!(&*decoded, plain);
        }
        Ok(())
    }

    #[test]
    fn listed_index_reads_clamp_the_advertised_size() -> Result<()> {
        use crate::repofile::indexfile::IndexFile;

        let ceiling = FileType::Index.max_stored();
        let mock = ScriptedBackend::new(move |call| match *call {
            Call::Read(FileType::Index, id, limit) if limit == ceiling => {
                check_at_most(FileType::Index, &id, u64::from(ceiling) + 1, ceiling)?;
                Ok(Reply::Bytes(Bytes::new()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(1);
        let be = DecryptBackend::with_write_settings(Arc::new(mock), Key::new()?, None, false);
        // Refused, not failed: one oversized file leaves the listing incomplete
        // rather than ending it.
        let mut stream = be.stream_sized::<IndexFile>(vec![(Id::random()?.into(), u32::MAX)])?;
        let file = stream
            .next()
            .expect("one listed file")
            .expect("reader did not panic")?;
        let ListedFile::Unreadable(_, err) = file else {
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
                let i = files[id];
                read(i);
                // Matches its id, so it is read only once, but does not decrypt.
                Ok(Reply::Bytes(Bytes::copy_from_slice(&i.to_le_bytes())))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        });
        let be = DecryptBackend::with_write_settings(Arc::new(mock), Key::new()?, None, false);
        Ok(be.stream_sized::<IndexFile>(list)?)
    }

    #[test]
    fn a_stream_runs_exactly_its_limit_of_reads_in_parallel() -> Result<()> {
        use std::{sync::mpsc::channel, time::Duration};

        let (started, reads) = channel();
        let (release, wait) = sync_channel::<()>(0);
        let wait = Mutex::new(wait);
        let count = METADATA_READS + 1;
        let stream = stream_of(count, move |_| {
            let _ = started.send(());
            // All first-wave reads stay in flight until the sender is dropped.
            let _ = wait.lock().unwrap_or_else(PoisonError::into_inner).recv();
        })?;
        let timeout = Duration::from_secs(5);
        let spawned = stream.worker_count.recv_timeout(timeout);
        let first_wave = (0..METADATA_READS).try_for_each(|_| reads.recv_timeout(timeout));
        drop(release);
        assert_eq!(spawned?, METADATA_READS);
        first_wave?;
        assert_eq!(stream.count(), count);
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
        // The test backend's files do not decrypt.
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
        let (started, reads) = std::sync::mpsc::channel();
        let owner = Arc::new(started);
        let reader = Arc::clone(&owner);
        let paused = stream_of(100, move |_| {
            assert!(reader.send(()).is_ok());
        })?;
        assert_eq!(
            paused
                .worker_count
                .recv_timeout(std::time::Duration::from_secs(5))?,
            METADATA_READS
        );
        for _ in 0..METADATA_READS {
            reads.recv_timeout(std::time::Duration::from_secs(5))?;
        }
        assert_eq!(stream_of(8, |_| {})?.count(), 8);
        drop(paused);
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(reads.try_iter().count(), 0);
        Ok(())
    }

    #[test]
    fn dropping_a_stream_propagates_an_in_flight_read_panic() -> Result<()> {
        let (started, reads) = sync_channel(1);
        let (release, wait) = sync_channel(1);
        let wait = Mutex::new(wait);
        let stream = stream_of(1, move |_| {
            assert!(started.send(()).is_ok());
            if wait
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv()
                .is_ok()
            {
                std::panic::panic_any(123_u32);
            }
        })?;
        let started = reads.recv_timeout(std::time::Duration::from_secs(5));
        if started.is_ok() {
            release.send(())?;
        }
        drop(release);
        started?;
        let result = catch_unwind(AssertUnwindSafe(|| drop(stream)));
        let panic = result.err().and_then(|err| err.downcast::<u32>().ok());
        assert_eq!(panic.as_deref(), Some(&123));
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
        zstd_encode_into(&plain, Level::DEFAULT, &mut frame).map_err(anyhow::Error::from_boxed)?;

        assert_eq!(decode_at_most(&frame, 100_000)?, plain);
        // concatenated frames decode as one stream
        let mut two = frame.clone();
        zstd_encode_into(b"tail", Level::DEFAULT, &mut two).map_err(anyhow::Error::from_boxed)?;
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
            zstd_encode_into(&data, Level::DEFAULT, &mut frame)
                .map_err(anyhow::Error::from_boxed)?;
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
        zstd_encode_into(&[b'['; 1000], Level::DEFAULT, &mut frame)
            .map_err(anyhow::Error::from_boxed)?;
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
            let level = Level::try_from(level)?;
            zstd_encode_into(&data, level, &mut frame).map_err(anyhow::Error::from_boxed)?;
            let config = EncoderConfig::default().with_level(level);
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
        let be = serving(&stored, be.key);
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

    /// A store whose first read is damaged is read again; one that stays damaged fails
    /// with the code of its second read. A failed fetch is not repeated.
    #[test]
    fn damaged_store_bytes_are_read_a_second_time() -> Result<()> {
        let (be, data) = init(false)?;
        let (stored, _, uncompressed_length) = be.encrypt_data(data)?;
        let mut damaged = stored.clone();
        damaged[NONCE_LEN as usize] ^= 1;
        let location = BlobLocation {
            offset: 0,
            length: stored.len().try_into()?,
            uncompressed_length,
        };
        let stored = Bytes::from(stored);
        let damaged = Bytes::from(damaged);
        let id = hash(&stored);
        let file = BackendFile::Pack(crate::BlobType::Data);
        // (replies in order, whether the read succeeds); None is a failed fetch
        for (replies, good) in [
            (vec![Some(&stored)], true),
            (vec![Some(&damaged), Some(&stored)], true),
            (vec![Some(&damaged), Some(&damaged)], false),
            (vec![Some(&damaged), None], false),
            (vec![None], false),
        ] {
            for whole in [true, false] {
                let queue: Vec<_> = replies.iter().rev().map(|reply| reply.cloned()).collect();
                let queue = Mutex::new(queue);
                let store = ScriptedBackend::new(move |_| {
                    let reply = queue.lock().unwrap_or_else(PoisonError::into_inner).pop();
                    reply
                        .expect("no further read")
                        .map(Reply::Bytes)
                        .ok_or_else(|| RusticError::new(ErrorKind::Backend, "unreachable"))
                })
                .with_call_count(replies.len());
                let warnings = Arc::new(Mutex::new(Vec::new()));
                let sink = Arc::clone(&warnings);
                let mut be = DecryptBackend::with_write_settings(
                    Arc::new(store),
                    be.key.clone(),
                    None,
                    false,
                );
                be.read_warnings = Arc::new(move |warning| {
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(warning);
                });
                let read = if whole {
                    be.read_stored(FileType::Snapshot, &id, u32::MAX)
                } else {
                    be.read_encrypted_partial(file, &id, location, &hash(data))
                };
                assert_eq!(read.is_ok(), good, "{replies:?}");
                let warnings = warnings.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(warnings.len(), usize::from(good && replies.len() == 2));
                if let Err(err) = read {
                    let text = err.display_log();
                    assert_eq!(text.contains("read twice"), replies.len() == 2, "{text}");
                    if replies.last() == Some(&None) {
                        assert_eq!(err.kind(), ErrorKind::Backend);
                    } else if whole {
                        assert!(err.is_code(FILE_ID_MISMATCH), "{text}");
                    } else {
                        assert!(err.is_code(BLOB_UNDECODABLE), "{text}");
                        assert_eq!(err.kind(), ErrorKind::RepositoryDamage);
                        // The cause keeps the code of the failed authentication.
                        assert!(text.contains("C001"), "{text}");
                    }
                }
            }
        }
        Ok(())
    }

    /// The listing forwards a read failure as it is, so the backend has to name the file.
    #[test]
    fn a_listed_file_that_cannot_be_opened_is_named() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let store = Arc::new(crate::backends::LocalBackend::new(dir.path()));
        store.create()?;
        let be = DecryptBackend::with_write_settings(store, Key::new()?, None, false);
        let id = Id::random()?;
        let outcome = be
            .stream_sized::<IndexFile>(vec![(id.into(), 100)])?
            .next()
            .expect("one listed file")
            .expect("reader did not panic");
        let err = outcome.expect_err("the file does not exist");
        assert!(
            err.display_log().contains(id.to_hex().as_str()),
            "{}",
            err.display_log()
        );
        Ok(())
    }

    #[test]
    fn read_encrypted_partial_checks_the_blob_id() -> Result<()> {
        let (be, data) = init(false)?;
        let (stored, _, uncompressed_length) = be.encrypt_data(data)?;
        let be = serving(&stored, be.key);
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

        // Index entries that cannot be right for this blob.
        let short = BlobLocation {
            length: 31,
            ..location
        };
        let decoded = |length: usize| -> Result<BlobLocation> {
            Ok(BlobLocation {
                uncompressed_length: NonZeroU32::new(length.try_into()?),
                ..location
            })
        };
        for wrong in [short, decoded(data.len() - 1)?, decoded(data.len() + 1)?] {
            let err = be
                .read_encrypted_partial(file, &pack, wrong, &hash(data))
                .unwrap_err();
            assert!(err.is_code(BLOB_UNDECODABLE), "{err}");
            assert_eq!(err.kind(), ErrorKind::RepositoryDamage);
        }
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_ok() -> Result<()> {
        let (be, data) = init(true)?;
        let data_encrypted = be.encrypt_file(data)?;
        be.verify_file(&data_encrypted, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_rejects_damage_and_mismatch() -> Result<()> {
        let (mut be, _) = init(true)?;
        let data = br#"{"value":"original"}"#;
        for compression in [None, Some(Level::DEFAULT)] {
            be.zstd = compression;
            let mut ciphertext = be.encrypt_file(data)?;
            let marker = if compression.is_some() { 2 } else { b'{' };
            assert_eq!(be.key().decrypt_data(&ciphertext)?.first(), Some(&marker));

            let err = be
                .verify_file(&ciphertext, br#"{"value":"different"}"#)
                .unwrap_err();
            assert!(err.is_code(ErrorCode::VerificationMismatch), "{err}");

            ciphertext[NONCE_LEN as usize] ^= 1;
            let err = be.verify_file(&ciphertext, data).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Verification);
            assert!(!err.is_code(ErrorCode::VerificationMismatch), "{err}");
        }
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_ok() -> Result<()> {
        let (be, data) = init(true)?;
        let (data_encrypted, _, ul) = be.encrypt_data(data)?;
        be.verify_data(&data_encrypted, ul, data)?;
        Ok(())
    }

    #[test]
    fn empty_blob_round_trips_with_compression_enabled() -> Result<()> {
        for extra_verify in [false, true] {
            let (be, _) = init(extra_verify)?;
            let (encrypted, original_length, uncompressed_length) = be.process_data(b"")?;
            assert_eq!(original_length, 0);
            assert_eq!(uncompressed_length, None);
            assert!(
                be.read_encrypted_from_partial(&encrypted, uncompressed_length)?
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_rejects_damage_and_mismatch() -> Result<()> {
        let (mut be, _) = init(true)?;
        let data = b"blob data";
        let length = NonZeroU32::new(u32::try_from(data.len())?);
        for (compression, expected_length) in [(None, None), (Some(Level::DEFAULT), length)] {
            be.zstd = compression;
            let (mut ciphertext, _, uncompressed_length) = be.encrypt_data(data)?;
            assert_eq!(uncompressed_length, expected_length);

            let err = be
                .verify_data(&ciphertext, uncompressed_length, b"wrong data")
                .unwrap_err();
            assert!(err.is_code(ErrorCode::VerificationMismatch), "{err}");

            ciphertext[NONCE_LEN as usize] ^= 1;
            let err = be
                .verify_data(&ciphertext, uncompressed_length, data)
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Verification);
            assert!(!err.is_code(ErrorCode::VerificationMismatch), "{err}");
        }
        Ok(())
    }
}
