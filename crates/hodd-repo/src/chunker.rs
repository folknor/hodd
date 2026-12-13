use std::{io::Read, num::NonZeroUsize};

mod fixed_size;
pub(crate) mod rabin;
mod rolling;

use fixed_size::ChunkIter as FixedSizeChunkIter;
use rabin::{ChunkIter as RabinChunkIter, RabinParams};

use crate::{
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{
        ConfigFile,
        configfile::{
            Chunker,
            constants::{DEFAULT_CHUNK_MAX_SIZE, DEFAULT_CHUNK_MIN_SIZE, DEFAULT_CHUNK_SIZE},
        },
    },
};

/// Checked sizes for the selected chunker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkerParams {
    Rabin { poly: u64, sizes: RabinParams },
    FixedSize(NonZeroUsize),
}

/// Largest data chunk a backup will produce. Restic's chunker stops at 8 MiB; rustic lets a
/// repository config choose its own sizes, and every file reader and compressor holds a
/// chunk in flight (`parallelism.rs`), so an unchecked value set by mistake can exhaust
/// memory. The payload equation in `parallelism::budget` uses this emitted length.
pub(crate) const MAX_BACKUP_CHUNK: usize = 64 * crate::units::MIB_USIZE;

impl ChunkerParams {
    /// These parameters, refusing chunk sizes above [`MAX_BACKUP_CHUNK`]. Only writing
    /// new data needs the ceiling: opening and reading such a repository stay possible,
    /// so the repository config's parse does not apply it.
    pub(crate) fn for_backup(self) -> RusticResult<Self> {
        let max = match &self {
            Self::Rabin { sizes, .. } => sizes.max_size(),
            Self::FixedSize(size) => size.get(),
        };
        if max > MAX_BACKUP_CHUNK {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "The repository's maximum chunk size {max} exceeds the {limit} bytes hodd backs up with.",
            )
            .attach_context("max", max.to_string())
            .attach_context("limit", MAX_BACKUP_CHUNK.to_string()));
        }
        Ok(self)
    }

    /// The length the chunker cuts a run of zero bytes at.
    pub(crate) fn zero_chunk_len(&self) -> usize {
        match self {
            // The Rabin hash of a window of zeros is 0, so runs of zeros are cut at the
            // minimum size.
            Self::Rabin { sizes, .. } => sizes.min_size(),
            Self::FixedSize(size) => size.get(),
        }
    }

    /// The stored chunker settings, defaults resolved, checked as the chunker needs.
    pub(crate) fn from_config(config: &ConfigFile) -> RusticResult<Self> {
        let size = config.chunk_size.unwrap_or(DEFAULT_CHUNK_SIZE);
        match config.chunker.unwrap_or_default() {
            Chunker::Rabin => RabinParams::new(
                size,
                config.chunk_min_size.unwrap_or(DEFAULT_CHUNK_MIN_SIZE),
                config.chunk_max_size.unwrap_or(DEFAULT_CHUNK_MAX_SIZE),
            )
            .map(|sizes| Self::Rabin {
                poly: config.chunker_polynomial,
                sizes,
            }),
            Chunker::FixedSize => NonZeroUsize::new(size).map(Self::FixedSize).ok_or_else(|| {
                RusticError::new(
                    ErrorKind::Unsupported,
                    "The fixed-size chunker needs a chunk size above zero.",
                )
            }),
        }
    }
}

/// `ChunkIter` is an iterator that chunks data.
pub(crate) enum ChunkIter<R: Read + Send> {
    Rabin(Box<RabinChunkIter<R>>),
    FixedSize(FixedSizeChunkIter<R>),
}

impl<R: Read + Send> ChunkIter<R> {
    pub(crate) fn new(params: ChunkerParams, reader: R, size_hint: usize) -> Self {
        match params {
            ChunkerParams::Rabin { poly, sizes } => Self::Rabin(Box::new(RabinChunkIter::new(
                poly, sizes, reader, size_hint,
            ))),
            ChunkerParams::FixedSize(size) => {
                Self::FixedSize(FixedSizeChunkIter::new(size, reader, size_hint))
            }
        }
    }
}

impl<R: Read + Send> Iterator for ChunkIter<R> {
    type Item = RusticResult<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Rabin(rabin) => rabin.next(),
            Self::FixedSize(fixed_size) => fixed_size.next(),
        }
    }
}
