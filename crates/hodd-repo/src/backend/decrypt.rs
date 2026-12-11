use std::{io::Read, num::NonZeroU32, sync::Arc};

use bytes::Bytes;
use crossbeam_channel::{Receiver, bounded};
use rayon::{prelude::*, spawn};
use zstd::stream::{copy_encode, encode_all, read::Decoder};

pub use zstd::compression_level_range;

use crate::{
    BytesList, Progress,
    backend::{
        BLOB_ID_MISMATCH, FILE_ID_MISMATCH, FILE_UNDECODABLE, FileSink, FileType, ReadBackend,
        WriteBackend,
    },
    blob::BlobLocation,
    crypto::{CryptoKey, OVERHEAD, hasher::hash},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::RepoFile,
};

/// The maximum compression level allowed by zstd
#[must_use]
pub fn max_compression_level() -> i32 {
    *compression_level_range().end()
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
    const MAX_INITIAL_CAPACITY: u64 = 1 << 20;
    #[allow(clippy::cast_possible_truncation)] // at most MAX_INITIAL_CAPACITY
    let mut out = Vec::with_capacity(limit.min(MAX_INITIAL_CAPACITY) as usize);
    let undecodable = |err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to decode zstd compressed data. The data may be corrupted.",
            err,
        )
    };
    _ = Decoder::with_buffer(data)
        .map_err(undecodable)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(undecodable)?;
    if out.len() as u64 > limit {
        return Err(RusticError::new(
            ErrorKind::Internal,
            "Uncompressed data exceeds the given length `{expected_length}`.",
        )
        .attach_context("expected_length", limit.to_string()));
    }
    Ok(out)
}

/// A backend that can decrypt data.
/// This is a trait that is implemented by all backends that can decrypt data.
/// It is implemented for all backends that implement `DecryptWriteBackend` and `DecryptReadBackend`.
/// This trait is used by the `Repository` to decrypt data.
pub trait DecryptFullBackend: DecryptWriteBackend + DecryptReadBackend {}

impl<T: DecryptWriteBackend + DecryptReadBackend> DecryptFullBackend for T {}

type StreamResult<Id, F> = RusticResult<Receiver<RusticResult<(Id, F)>>>;

pub trait DecryptReadBackend: ReadBackend + Clone + 'static {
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
    ///   [`ReadBackend::read_full_at_most`]); `u32::MAX` where nothing tells its size.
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
                    ErrorKind::Internal,
                    "Length of uncompressed data `{actual_length}` does not match the given length `{expected_length}`.",
                )
                .attach_context("expected_length", length.get().to_string())
                .attach_context("actual_length", data.len().to_string())
                .ask_report());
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
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file should be cached.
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
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        location: BlobLocation,
        blob_id: &Id,
    ) -> RusticResult<Bytes> {
        // nonce and MAC; anything shorter is a corrupt index entry
        if location.length < OVERHEAD {
            return Err(RusticError::new(
                ErrorKind::Verification,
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
                        ErrorKind::Cryptography,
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
                    ErrorKind::Verification,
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
        self.read_partial_checked(tpe, id, cacheable, location.offset, location.length, &check)
    }

    /// Gets the given file.
    ///
    /// # Arguments
    ///
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If it could not be decrypted, decompressed or parsed (code [`FILE_UNDECODABLE`]).
    fn get_file<F: RepoFile>(&self, id: &F::Id) -> RusticResult<F> {
        self.get_file_at_most(id, u32::MAX)
    }

    /// [`DecryptReadBackend::get_file`] of a file of at most `limit` stored bytes (see
    /// [`ReadBackend::read_full_at_most`]).
    ///
    /// # Errors
    ///
    /// * See [`DecryptReadBackend::get_file`]; also if the file is longer than `limit`.
    fn get_file_at_most<F: RepoFile>(&self, id: &F::Id, limit: u32) -> RusticResult<F> {
        let data = if F::ENCRYPTED {
            self.read_encrypted_full(F::TYPE, id, limit)?
        } else {
            self.read_full_at_most(F::TYPE, id, limit)?
        };
        serde_json::from_slice(&data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to deserialize {tpe}:{id} from JSON.",
                err,
            )
            .attach_context("tpe", F::TYPE.to_string())
            .attach_context("id", id.to_hex().as_str())
            .attach_error_code(FILE_UNDECODABLE)
        })
    }

    /// Gets the given file, keeping apart the two ways that can fail.
    ///
    /// The outer error is a read that did not return the file's bytes (the backend failed
    /// or is unreachable); it says nothing about the file. The inner error is bytes that
    /// were read and are bad: they do not hash to `id` ([`FILE_ID_MISMATCH`]) or cannot be
    /// decrypted, decompressed or parsed ([`FILE_UNDECODABLE`]). A caching backend has
    /// already retried such bytes from the store, so the inner error describes the stored
    /// copy (or a response that was well framed but wrong).
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    fn get_file_checked<F: RepoFile>(&self, id: &F::Id) -> RusticResult<RusticResult<F>> {
        match self.get_file(id) {
            Err(err) if err.is_code(FILE_ID_MISMATCH) || err.is_code(FILE_UNDECODABLE) => {
                Ok(Err(err))
            }
            res => res.map(Ok),
        }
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
    /// If the files could not be read.
    ///
    /// Each file is read with the size its listing gave as a ceiling, so a reply that
    /// claims more than the listing did is refused before it is buffered. The listing comes
    /// from the same server, so this catches a reply inconsistent with it, not a server
    /// that lies consistently.
    fn stream_all<F: RepoFile>(&self, p: &Progress) -> StreamResult<F::Id, F> {
        let list = self.list_with_size(F::TYPE)?;
        let list: Vec<_> = list
            .into_iter()
            // a config listing gives no size, only that the file exists
            .map(|(id, size)| {
                let limit = if F::TYPE == FileType::Config {
                    u32::MAX
                } else {
                    size
                };
                (F::Id::from(id), limit)
            })
            .collect();
        self.stream_sized(list, p)
    }

    /// [`DecryptReadBackend::stream_list`] with a size ceiling per file (see
    /// [`ReadBackend::read_full_at_most`]).
    ///
    /// # Errors
    ///
    /// If the files could not be read.
    fn stream_sized<F: RepoFile>(
        &self,
        list: Vec<(F::Id, u32)>,
        p: &Progress,
    ) -> StreamResult<F::Id, F> {
        p.set_length(list.len() as u64);
        // we use a zero-capacity channel; the loading is typically the bottleneck, not the processing.
        let (tx, rx) = bounded(0);
        let be = self.clone();
        let p = p.clone();

        spawn(move || {
            _ = list.into_par_iter().try_for_each(|(id, limit)| {
                let file = be.get_file_at_most::<F>(&id, limit).map(|file| (id, file));
                p.inc(1);
                tx.send(file).ok() // abort as soon as possible if sending fails, i.e. if the receiver is dropped
            });
        });
        Ok(rx)
    }

    /// Streams a list of files.
    ///
    /// Note: The result comes in arbitrary order!
    ///
    /// # Arguments
    ///
    /// * `list` - The list of files to stream.
    /// * `p` - The progress bar.
    ///
    /// # Errors
    ///
    /// If the files could not be read.
    fn stream_list<F: RepoFile>(&self, list: Vec<F::Id>, p: &Progress) -> StreamResult<F::Id, F> {
        self.stream_sized(list.into_iter().map(|id| (id, u32::MAX)).collect(), p)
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

    /// Writes the given data to the backend without compression and returns the id of the data.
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
    fn hash_write_full_uncompressed(&self, tpe: FileType, data: &[u8]) -> RusticResult<Id> {
        let data = self.key().encrypt_data(data)?;
        let id = hash(&data);
        self.write_bytes(tpe, &id, false, data.into())?;
        Ok(id)
    }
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

            self.write_bytes(F::TYPE, &id, false, data.into())?;
            Ok(id)
        }
    }

    /// Saves the given file uncompressed.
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
    fn save_file_uncompressed<F: RepoFile>(&self, file: &F) -> RusticResult<Id> {
        let data = serde_json::to_vec(file).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to serialize file to JSON.",
                err,
            )
            .ask_report()
        })?;

        self.hash_write_full_uncompressed(F::TYPE, &data)
    }

    /// Sets the compression level to use for zstd.
    ///
    /// # Arguments
    ///
    /// * `zstd` - The compression level to use for zstd. TODO: What happens if this is None? What are defaults?
    fn set_zstd(&mut self, zstd: Option<i32>);
    fn set_extra_verify(&mut self, extra_check: bool);
}

/// A backend that can decrypt data.
///
/// # Type Parameters
///
/// * `C` - The type of the key to decrypt the backend with.
#[derive(Debug, Clone)]
pub struct DecryptBackend<C: CryptoKey> {
    /// The backend to decrypt.
    be: Arc<dyn WriteBackend>,
    /// The key to decrypt the backend with.
    key: C,
    /// The compression level to use for zstd.
    zstd: Option<i32>,
    /// Whether to do an extra verification by decompressing and decrypting the data
    extra_verify: bool,
}

impl<C: CryptoKey> DecryptBackend<C> {
    /// Creates a new decrypt backend.
    ///
    /// # Type Parameters
    ///
    /// * `C` - The type of the key to decrypt the backend with.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to decrypt.
    /// * `key` - The key to decrypt the backend with.
    ///
    /// # Returns
    ///
    /// The new decrypt backend.
    pub fn new(be: Arc<dyn WriteBackend>, key: C) -> Self {
        Self {
            be,
            key,
            // zstd and extra_verify are directly set, where needed.
            zstd: None,
            extra_verify: false,
        }
    }

    /// Decrypt and potentially decompress an already read repository file. A compressed
    /// file decodes to at most [`MAX_DECODED_FILE`] bytes; an uncompressed one is as large
    /// as what was read.
    pub(crate) fn decrypt_file(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        let decrypted = self.decrypt(data)?;
        Ok(match decrypted.first() {
            Some(b'{' | b'[') => decrypted, // not compressed
            Some(2) => decode_at_most(&decrypted[1..], MAX_DECODED_FILE)?, // 2 indicates compressed data following
            _ => {
                return Err(RusticError::new(
                    ErrorKind::Unsupported,
                    "Decryption not supported. The data is not in a supported format.",
                ))?;
            }
        })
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
                copy_encode(data, &mut out, level).map_err(|err| {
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
            let check_data = self.decrypt_file(data_encrypted)?;
            if data != check_data {
                return Err(
                    RusticError::new(
                        ErrorKind::Verification,
                        "Verification failed: After decrypting and decompressing the data changed! The data may be corrupted.\nPlease check the backend for corruption and try again. You can also run `restic check --read-data` to check for corruption. This may take a long time.",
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
            Some(level) => (
                self.key
                    .encrypt_data(&encode_all(data, level).map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::Internal,
                            "Failed to encode zstd compressed data. The data may be corrupted.",
                            err,
                        )
                        .attach_context("compression_level", level.to_string())
                    })?)?,
                NonZeroU32::new(data_len),
            ),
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
            let data_check =
                self.read_encrypted_from_partial(data_encrypted, uncompressed_length)?;

            if data != data_check {
                return Err(
                    RusticError::new(
                        ErrorKind::Verification,
                        "Verification failed: After decrypting and decompressing the data changed! The data may be corrupted.\nPlease check the backend for corruption and try again. You can also run `restic check --read-data` to check for corruption. This may take a long time.",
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

        self.very_file(&data_encrypted, data)?;

        let id = hash(&data_encrypted);

        self.write_bytes(tpe, &id, false, data_encrypted.into())?;
        Ok(id)
    }

    fn process_data(&self, data: &[u8]) -> RusticResult<(Vec<u8>, u32, Option<NonZeroU32>)> {
        let (data_encrypted, data_len, uncompressed_length) = self.encrypt_data(data)?;

        self.very_data(&data_encrypted, uncompressed_length, data)?;

        Ok((data_encrypted, data_len, uncompressed_length))
    }

    /// Sets the compression level to use for zstd.
    ///
    /// # Arguments
    ///
    /// * `zstd` - The compression level to use for zstd.
    fn set_zstd(&mut self, zstd: Option<i32>) {
        self.zstd = zstd;
    }

    /// Sets `extra_check`, i.e. whether to do an extra check after compressing/encrypting
    ///
    /// # Arguments
    ///
    /// * `extra_echeck` - The compression level to use for zstd.
    fn set_extra_verify(&mut self, extra_verify: bool) {
        self.extra_verify = extra_verify;
    }
}

impl<C: CryptoKey> DecryptReadBackend for DecryptBackend<C> {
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
        self.decrypt_file(&self.be.read_full_verified_at_most(tpe, id, limit)?)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Cryptography,
                    "error processing {tpe}:{id}",
                    err,
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_error_code(FILE_UNDECODABLE)
            })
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

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.be.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.be.read_partial(tpe, id, cacheable, offset, length)
    }

    fn read_full_verified(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.be.read_full_verified(tpe, id)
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
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
        check: &dyn Fn(Bytes) -> RusticResult<Bytes>,
    ) -> RusticResult<Bytes> {
        self.be
            .read_partial_checked(tpe, id, cacheable, offset, length, check)
    }
}

impl<C: CryptoKey> WriteBackend for DecryptBackend<C> {
    fn create(&self) -> RusticResult<()> {
        self.be.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        self.be.write_bytes(tpe, id, cacheable, content)
    }

    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.be.write_new(tpe, id, content)
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        self.be.remove(tpe, id, cacheable)
    }
}

#[cfg(test)]
mod tests {
    use crate::{backend::MockBackend, crypto::aespoly1305::Key};
    use anyhow::Result;

    use super::*;

    fn init() -> (DecryptBackend<Key>, &'static [u8]) {
        let be = Arc::new(MockBackend::new());
        let key = Key::new();
        let mut be = DecryptBackend::new(be, key);
        be.set_zstd(Some(0));
        let data = b"{test}"; // Note we use braces as this should be detected as valid json
        (be, data)
    }

    /// A decrypt backend whose store serves `stored` for every full and partial read.
    fn serving(stored: &[u8]) -> DecryptBackend<Key> {
        let mut mock = MockBackend::new();
        let full = Bytes::copy_from_slice(stored);
        let partial = full.clone();
        _ = mock
            .expect_read_full()
            .returning(move |_, _| Ok(full.clone()));
        _ = mock
            .expect_read_partial()
            .returning(move |_, _, _, offset, length| {
                Ok(partial.slice(offset as usize..(offset + length) as usize))
            });
        let mut be = DecryptBackend::new(Arc::new(mock), Key::new());
        be.set_zstd(Some(0));
        be
    }

    #[test]
    fn decode_at_most_stops_at_the_given_length() -> Result<()> {
        let plain = vec![7_u8; 100_000];
        let frame = encode_all(&*plain, 0)?;

        assert_eq!(decode_at_most(&frame, 100_000)?, plain);
        // concatenated frames decode as one stream
        let mut two = frame.clone();
        two.extend_from_slice(&encode_all(&b"tail"[..], 0)?);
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
    fn decrypt_file_decodes_a_compressed_file() -> Result<()> {
        let (be, _) = init();
        let plain = vec![b'['; 100_000];
        let stored = be.encrypt_file(&plain)?;
        assert_eq!(be.key().decrypt_data(&stored)?[0], 2);
        assert_eq!(be.decrypt_file(&stored)?, plain);
        Ok(())
    }

    #[test]
    fn read_encrypted_full_checks_the_file_id() -> Result<()> {
        let (be, data) = init();
        let stored = be.encrypt_file(data)?;
        let be = DecryptBackend {
            key: be.key,
            ..serving(&stored)
        };
        let id = hash(&stored);

        assert_eq!(
            &*be.read_encrypted_full(FileType::Snapshot, &id, u32::MAX)?,
            data
        );
        let other = Id::random();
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
        let (be, data) = init();
        let (stored, _, uncompressed_length) = be.encrypt_data(data)?;
        let be = DecryptBackend {
            key: be.key,
            ..serving(&stored)
        };
        let location = BlobLocation {
            offset: 0,
            length: stored.len().try_into()?,
            uncompressed_length,
        };
        let pack = Id::random();

        let blob =
            be.read_encrypted_partial(FileType::Pack, &pack, false, location, &hash(data))?;
        assert_eq!(&*blob, data);

        let err = be
            .read_encrypted_partial(FileType::Pack, &pack, false, location, &Id::random())
            .unwrap_err();
        assert!(err.is_code(BLOB_ID_MISMATCH), "{err}");

        let short = BlobLocation {
            length: 31,
            ..location
        };
        assert!(
            be.read_encrypted_partial(FileType::Pack, &pack, false, short, &hash(data))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_ok() -> Result<()> {
        let (mut be, data) = init();
        be.set_extra_verify(true);
        let data_encrypted = be.encrypt_file(data)?;
        be.very_file(&data_encrypted, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_no_test() -> Result<()> {
        let (be, data) = init();
        let mut data_encrypted = be.encrypt_file(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // won't be detected
        be.very_file(&data_encrypted, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_file_nok() -> Result<()> {
        let (mut be, data) = init();
        be.set_extra_verify(true);
        let mut data_encrypted = be.encrypt_file(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // will be detected
        assert!(be.very_file(&data_encrypted, data).is_err());
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_ok() -> Result<()> {
        let (mut be, data) = init();
        be.set_extra_verify(true);
        let (data_encrypted, _, ul) = be.encrypt_data(data)?;
        be.very_data(&data_encrypted, ul, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_no_test() -> Result<()> {
        let (be, data) = init();
        let (mut data_encrypted, _, ul) = be.encrypt_data(data)?;
        // modify some data
        data_encrypted[0] = !data_encrypted[0];
        // won't be detected
        be.very_data(&data_encrypted, ul, data)?;
        Ok(())
    }

    #[test]
    fn verify_encrypt_data_nok() -> Result<()> {
        let (mut be, data) = init();
        be.set_extra_verify(true);
        let (mut data_encrypted, _, ul) = be.encrypt_data(data)?;
        // modify some data
        data_encrypted[5] = !data_encrypted[5];
        // will be detected
        assert!(be.very_data(&data_encrypted, ul, data).is_err());
        Ok(())
    }
}
