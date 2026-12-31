use std::{io::Read, num::NonZeroUsize};

mod fixed_size;
pub(crate) mod rabin;
mod rolling;

use fixed_size::ChunkIter as FixedSizeChunkIter;
use rabin::{ChunkIter as RabinChunkIter, RabinParams};
use rolling::RabinTables;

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

/// Checked settings for the selected chunker. `RepoConfig::parse` checks the polynomial.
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
    /// The chunker with these parameters, refusing chunk sizes above [`MAX_BACKUP_CHUNK`].
    /// Only writing new data needs the ceiling: opening and reading such a repository stay
    /// possible, so the repository config's parse does not apply it.
    pub(crate) fn for_backup(self) -> RusticResult<DataChunker> {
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
        Ok(DataChunker(match self {
            Self::Rabin { poly, sizes } => Kind::Rabin {
                tables: Box::new(RabinTables::new(poly)),
                sizes,
            },
            Self::FixedSize(size) => Kind::FixedSize(size),
        }))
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

/// Cuts file content into chunks no longer than [`MAX_BACKUP_CHUNK`]. Only
/// [`ChunkerParams::for_backup`] makes one. A backup makes one for all its files: the Rabin
/// tables depend on the repository alone and take longer to build than a small file to chunk.
#[derive(Debug)]
pub(crate) struct DataChunker(Kind);

#[derive(Debug)]
enum Kind {
    Rabin {
        tables: Box<RabinTables>,
        sizes: RabinParams,
    },
    FixedSize(NonZeroUsize),
}

impl DataChunker {
    /// The chunks of the bytes `reader` gives. `size_hint` should be an upper bound on
    /// their number.
    pub(crate) fn chunks<R: Read + Send>(&self, reader: R, size_hint: usize) -> ChunkIter<'_, R> {
        match &self.0 {
            Kind::Rabin { tables, sizes } => {
                ChunkIter::Rabin(RabinChunkIter::new(tables, *sizes, reader, size_hint))
            }
            Kind::FixedSize(size) => {
                ChunkIter::FixedSize(FixedSizeChunkIter::new(*size, reader, size_hint))
            }
        }
    }

    /// The length the chunker cuts a run of zero bytes at.
    pub(crate) fn zero_chunk_len(&self) -> usize {
        match &self.0 {
            // The Rabin hash of a window of zeros is 0, so runs of zeros are cut at the
            // minimum size.
            Kind::Rabin { sizes, .. } => sizes.min_size(),
            Kind::FixedSize(size) => size.get(),
        }
    }
}

/// The chunks of one file.
#[expect(
    private_interfaces,
    reason = "only `DataChunker` builds and reads the variants"
)]
pub(crate) enum ChunkIter<'c, R: Read + Send> {
    Rabin(RabinChunkIter<'c, R>),
    FixedSize(FixedSizeChunkIter<R>),
}

impl<R: Read + Send> Iterator for ChunkIter<'_, R> {
    type Item = RusticResult<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Rabin(rabin) => rabin.next(),
            Self::FixedSize(fixed_size) => fixed_size.next(),
        }
    }
}
