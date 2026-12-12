use std::{io::Read, num::NonZeroUsize};

mod fixed_size;
pub(crate) mod rabin;
mod rolling;

use fixed_size::ChunkIter as FixedSizeChunkIter;
use rabin::{ChunkIter as RabinChunkIter, RabinParams};

use crate::{
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{ConfigFile, configfile::Chunker},
};

/// Checked sizes for the selected chunker.
#[derive(Clone, Copy)]
pub(crate) enum ChunkerParams {
    Rabin { poly: u64, sizes: RabinParams },
    FixedSize(NonZeroUsize),
}

/// Largest data chunk a backup will produce. Restic's chunker stops at 8 MiB; rustic lets a
/// repository config choose its own sizes, and every file reader and compressor holds a
/// chunk in flight (`parallelism.rs`), so an unchecked value set by mistake can exhaust
/// memory. This bounds the length of one emitted chunk, not total backup memory.
pub(crate) const MAX_BACKUP_CHUNK: usize = 64 * crate::units::MIB_USIZE;

impl ChunkerParams {
    /// [`ChunkerParams::from_config`], refusing chunk sizes above [`MAX_BACKUP_CHUNK`].
    /// Only writing new data needs the ceiling: listing and reading such a repository
    /// stay possible.
    pub(crate) fn for_backup(config: &ConfigFile) -> RusticResult<Self> {
        let params = Self::from_config(config)?;
        let max = match &params {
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
        Ok(params)
    }

    pub(crate) fn from_config(config: &ConfigFile) -> RusticResult<Self> {
        match config.chunker() {
            Chunker::Rabin => RabinParams::new(
                config.chunk_size(),
                config.chunk_min_size(),
                config.chunk_max_size(),
            )
            .map(|sizes| Self::Rabin {
                poly: config.poly(),
                sizes,
            }),
            Chunker::FixedSize => NonZeroUsize::new(config.chunk_size())
                .map(Self::FixedSize)
                .ok_or_else(|| {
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

/// The chunk size for a sequence of zero bytes
pub(crate) fn chunk_len_zeroes(config: &ConfigFile) -> usize {
    match config.chunker() {
        // The Rabin hash of a window of zeros is 0, so runs of zeros are cut at the minimum size.
        Chunker::Rabin => config.chunk_min_size(),
        Chunker::FixedSize => config.chunk_size(),
    }
}
