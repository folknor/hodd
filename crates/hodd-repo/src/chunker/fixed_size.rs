use std::{io::Read, num::NonZeroUsize};

use crate::error::{ErrorKind, RusticError, RusticResult};

/// `ChunkIter` is an iterator that chunks data.
pub(crate) struct ChunkIter<R: Read + Send> {
    /// The reader.
    reader: R,

    /// The size hint is used to optimize memory allocation; this should be an upper bound on the size.
    size_hint: usize,

    /// The size of a chunk.
    size: NonZeroUsize,

    /// If the iterator is finished.
    finished: bool,
}

impl<R: Read + Send> ChunkIter<R> {
    /// Creates a new `ChunkIter`.
    ///
    /// # Arguments
    ///
    /// * `reader` - The reader to read from.
    /// * `size_hint` - The size hint is used to optimize memory allocation; this should be an upper bound on the size.
    /// * `size` - The nonzero chunk size.
    pub(crate) fn new(size: NonZeroUsize, reader: R, size_hint: usize) -> Self {
        Self {
            reader,
            size_hint, // size hint is used to optimize memory allocation; this should be an upper bound on the size
            size,
            finished: false,
        }
    }
}

impl<R: Read + Send> Iterator for ChunkIter<R> {
    type Item = RusticResult<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }

        let chunk_size = self.size.get();
        let mut vec = Vec::with_capacity(self.size_hint.min(chunk_size));

        let size = match (&mut self.reader)
            .take(chunk_size as u64)
            .read_to_end(&mut vec)
        {
            Ok(size) => size,
            Err(err) => {
                return Some(Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read from reader in iterator",
                    err,
                )));
            }
        };

        // If self.min_size is not reached, we are done.
        // Note that the read data is of size size + open_buf_len and self.min_size = minsize + open_buf_len
        if size < chunk_size {
            self.finished = true;
            vec.truncate(size);
        }
        self.size_hint = self.size_hint.saturating_sub(vec.len()); // size_hint can be too small!
        if vec.is_empty() { None } else { Some(Ok(vec)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::hasher::hash,
        units::{KIB_USIZE, MIB_USIZE},
    };
    use anyhow::Context as _;
    use rand::prelude::*;
    use std::fmt::Write as _;
    use std::io::Cursor;

    #[test]
    fn chunk_random() -> anyhow::Result<()> {
        let cases = [
            (MIB_USIZE, include_str!("snapshots/chunk-size1048576.txt")),
            (
                1021 * KIB_USIZE,
                include_str!("snapshots/chunk-size1045504.txt"),
            ),
        ];
        for (chunk_size, expected) in cases {
            check_random_chunks(chunk_size, expected)
                .with_context(|| format!("fixed chunk size {chunk_size}"))?;
        }
        Ok(())
    }

    fn check_random_chunks(chunk_size: usize, expected: &str) -> anyhow::Result<()> {
        const RANDOM_DATA_SIZE: usize = 32 * MIB_USIZE;
        const SEED: u64 = 23;
        let mut rng = StdRng::seed_from_u64(SEED);
        let mut data = vec![0u8; RANDOM_DATA_SIZE];
        rng.fill_bytes(&mut data);
        let mut reader = Cursor::new(data);

        let chunker = ChunkIter::new(
            NonZeroUsize::new(chunk_size).ok_or_else(|| anyhow::anyhow!("zero chunk size"))?,
            &mut reader,
            0,
        );
        let mut actual = String::new();
        for chunk in chunker {
            let chunk = chunk?;
            writeln!(actual, "{} {}", chunk.len(), hash(&chunk).to_hex().as_str())?;
        }
        assert_eq!(actual, expected, "fixed chunk size {chunk_size}");
        Ok(())
    }
}
