use std::io::{self, Read};

use super::rolling::{Polynom, Polynom64, Rabin64, RabinTables};
use crate::error::{ErrorKind, RusticError, RusticResult};

pub(super) mod constants {
    use crate::units::KIB_USIZE;

    /// Buffer size used for reading - TODO: Find out optimal size for best performance!
    pub(super) const BUF_SIZE: usize = 4 * KIB_USIZE;
    /// Size of the rolling hash window, which the data of a chunk has to fill.
    pub(super) const WINDOW_SIZE: usize = crate::chunker::rolling::WINDOW_SIZE;
    /// Random polynomial maximum tries.
    pub(super) const RAND_POLY_MAX_TRIES: i32 = 1_000_000;
}

/// Checked Rabin sizes and their derived split mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RabinParams {
    split_mask: u64,
    min_size: usize,
    max_size: usize,
}

impl RabinParams {
    /// The largest chunk this chunker emits.
    pub(super) fn max_size(&self) -> usize {
        self.max_size
    }

    /// The shortest chunk this chunker cuts, the end of input aside.
    pub(super) fn min_size(&self) -> usize {
        self.min_size
    }

    pub(super) fn new(
        chunk_size: usize,
        chunk_min_size: usize,
        chunk_max_size: usize,
    ) -> RusticResult<Self> {
        if !chunk_size.is_power_of_two() {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Chunk size must be a power of 2 for the rabin chunker. chunk size = {chunk_size}.",
            )
            .attach_context("chunk_size", chunk_size.to_string()));
        }
        if chunk_min_size < constants::WINDOW_SIZE {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Chunk min size must be at least the rolling hash window. window size = {window_size}.",
            )
            .attach_context("window_size", constants::WINDOW_SIZE.to_string()));
        }
        if chunk_min_size > chunk_size {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Chunk min size must be smaller or equal than the chunk size.",
            ));
        }
        if chunk_max_size < chunk_size {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Chunk max size must be larger or equal than the chunk size.",
            ));
        }
        Ok(Self {
            split_mask: chunk_size as u64 - 1,
            min_size: chunk_min_size,
            max_size: chunk_max_size,
        })
    }
}

/// Checks a repository's chunker polynomial.
///
/// Every config must hold a polynomial stock restic's `LoadConfig` accepts: one
/// `Irreducible` reports true for. That predicate (ported exactly below) also passes the
/// degenerate polynomials of degree below 2, `0` included. When the repository chunks with
/// Rabin, the degree must also be one `Rabin64` computes correctly with: at least 8 (it
/// shifts by `degree - 8`) and at most 56 (above that the byte shifted in overflows `u64`).
/// restic's own chunker only takes degree 53, the degree every init draws.
pub(crate) fn check_polynomial(poly: u64, rabin: bool) -> RusticResult<()> {
    if !poly.irreducible() {
        return Err(RusticError::new(
            ErrorKind::Unsupported,
            "The chunker polynomial `{polynomial}` is reducible. Stock restic refuses such a repository.",
        )
        .attach_context("polynomial", format!("{poly:x}")));
    }
    if rabin && !(8..=56).contains(&poly.degree()) {
        return Err(RusticError::new(
            ErrorKind::Unsupported,
            "The chunker polynomial `{polynomial}` has degree {degree}; the Rabin chunker needs 8 to 56.",
        )
        .attach_context("polynomial", format!("{poly:x}"))
        .attach_context("degree", poly.degree().to_string()));
    }
    Ok(())
}

/// `ChunkIter` is an iterator that chunks data.
pub(super) struct ChunkIter<'t, R: Read + Send> {
    /// The buffer used for reading.
    buf: Vec<u8>,

    /// The position in the buffer.
    pos: usize,

    /// The number of bytes currently filled in the buffer.
    filled: usize,

    /// The reader.
    reader: R,

    /// The split mask used to determine if a chunk is a chunk boundary.
    split_mask: u64,

    /// The tables of the rolling hash, which starts anew for each chunk.
    tables: &'t RabinTables,

    /// The size hint is used to optimize memory allocation; this should be an upper bound on the size.
    size_hint: usize,

    /// The minimum size of a chunk.
    min_size: usize,

    /// The maximum size of a chunk.
    max_size: usize,

    /// If the iterator is finished.
    finished: bool,
}

impl<'t, R: Read + Send> ChunkIter<'t, R> {
    /// Creates a new `ChunkIter`.
    ///
    /// # Arguments
    ///
    /// * `reader` - The reader to read from.
    /// * `size_hint` - The size hint is used to optimize memory allocation; this should be an upper bound on the size.
    /// * `tables` - The rolling hash's tables for the repository polynomial.
    pub(super) fn new(
        tables: &'t RabinTables,
        params: RabinParams,
        reader: R,
        size_hint: usize,
    ) -> Self {
        Self {
            buf: vec![0; constants::BUF_SIZE],
            pos: constants::BUF_SIZE,
            filled: constants::BUF_SIZE,
            reader,
            split_mask: params.split_mask,
            tables,
            size_hint, // size hint is used to optimize memory allocation; this should be an upper bound on the size
            min_size: params.min_size,
            max_size: params.max_size,
            finished: false,
        }
    }

    fn refill(&mut self) -> io::Result<usize> {
        loop {
            match self.reader.read(&mut self.buf[..]) {
                Ok(size) => {
                    self.pos = 0;
                    self.filled = size;
                    return Ok(size);
                }
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl<R: Read + Send> Iterator for ChunkIter<'_, R> {
    type Item = RusticResult<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }

        let mut min_size = self.min_size;
        let mut vec = Vec::with_capacity(self.size_hint.min(min_size));

        // check if some bytes exist in the buffer and if yes, use them
        let from_buf_len = (self.filled - self.pos).min(min_size);
        vec.extend_from_slice(&self.buf[self.pos..self.pos + from_buf_len]);
        self.pos += from_buf_len;
        min_size -= from_buf_len;

        let size = match (&mut self.reader)
            .take(min_size as u64)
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
        // Note that the read data is of size size + from_buf_len and self.min_size = minsize + from_buf_len
        if size < min_size {
            self.finished = true;
            vec.truncate(size + from_buf_len);
            return if vec.is_empty() { None } else { Some(Ok(vec)) };
        }

        let mut rabin = Rabin64::new(self.tables);
        _ = rabin.reset_and_prefill_window(
            &mut vec[vec.len() - constants::WINDOW_SIZE..].iter().copied(),
        );
        rabin.slide(vec[vec.len() - 1]);

        loop {
            if vec.len() >= self.max_size {
                break;
            }

            if (rabin.hash & self.split_mask) == 0 {
                break;
            }

            if self.pos == self.filled {
                match self.refill() {
                    Ok(0) => {
                        self.finished = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        return Some(Err(RusticError::with_source(
                            ErrorKind::InputOutput,
                            "Failed to read from reader in iterator",
                            err,
                        )));
                    }
                }
            }

            let byte = self.buf[self.pos];
            vec.push(byte);
            self.pos += 1;
            rabin.slide(byte);
        }
        self.size_hint = self.size_hint.saturating_sub(vec.len()); // size_hint can be too small!
        Some(Ok(vec))
    }
}

/// [`random_poly`] returns an random irreducible polynomial of degree 53
/// (largest prime number below 64-8)
/// There are (2^53-2/53) irreducible polynomials of degree 53 in
/// `F_2[X]`, c.f. Michael O. Rabin (1981): "Fingerprinting by Random
/// Polynomials", page 4.
///
/// # Errors
///
/// * If no polynomial could be found in one million tries.
pub(crate) fn random_poly() -> RusticResult<u64> {
    for _ in 0..constants::RAND_POLY_MAX_TRIES {
        let mut bytes = [0; 8];
        crate::randomness::fill(&mut bytes)?;
        let mut poly = u64::from_le_bytes(bytes);

        // mask away bits above bit 53
        poly &= (1 << 54) - 1;

        // set highest and lowest bit so that the degree is 53 and the
        // polynomial is not trivially reducible
        poly |= (1 << 53) | 1;

        if poly.irreducible() {
            return Ok(poly);
        }
    }

    Err(RusticError::new(
        ErrorKind::Internal,
        "No suitable polynomial found, this should essentially never happen. Please try again.",
    )
    .ask_report())
}

/// A trait for extending polynomials.
pub(crate) trait PolynomExtend {
    /// Returns true IFF x is irreducible over `F_2`.
    fn irreducible(&self) -> bool;

    /// Returns the degree of the polynomial.
    fn gcd(self, other: Self) -> Self;

    /// Adds two polynomials.
    fn add(self, other: Self) -> Self;

    /// Multiplies two polynomials modulo another polynomial.
    fn mulmod(self, other: Self, modulo: Self) -> Self;
}

// implementation goes along the lines of
// https://github.com/restic/chunker/blob/master/polynomials.go
impl PolynomExtend for Polynom64 {
    // Irreducible returns true IFF x is irreducible over F_2. This function
    // uses Ben Or's reducibility test.
    //
    // For details see "Tests and Constructions of Irreducible Polynomials over
    // Finite Fields".
    fn irreducible(&self) -> bool {
        for i in 1..=self.degree() / 2 {
            if self.gcd(qp(i, *self)) != 1 {
                return false;
            }
        }
        true
    }

    fn gcd(self, other: Self) -> Self {
        if other == 0 {
            return self;
        }

        if self == 0 {
            return other;
        }

        if self.degree() < other.degree() {
            self.gcd(other.modulo(&self))
        } else {
            other.gcd(self.modulo(&other))
        }
    }

    fn add(self, other: Self) -> Self {
        self ^ other
    }

    fn mulmod(self, other: Self, modulo: Self) -> Self {
        if self == 0 || other == 0 {
            return 0;
        }

        let mut res: Self = 0;
        let mut a = self;
        let mut b = other;

        if b & 1 > 0 {
            res = res.add(a).modulo(&modulo);
        }

        while b != 0 {
            a = (a << 1).modulo(&modulo);
            b >>= 1;
            if b & 1 > 0 {
                res = res.add(a).modulo(&modulo);
            }
        }

        res
    }
}

// qp computes the polynomial (x^(2^p)-x) mod g. This is needed for the
// reducibility test.
fn qp(p: i32, g: Polynom64) -> Polynom64 {
    // start with x
    let mut res: Polynom64 = 2;

    for _ in 0..p {
        // repeatedly square res
        res = res.mulmod(res, g);
    }

    // add x
    res.add(2).modulo(&g)
}

#[cfg(test)]
/// The polynomial used in the restic chunker test vectors.
pub(crate) const TEST_POLY: u64 = 0x003D_A335_8B4D_C173;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::randomness::fill_seeded;
    use crate::{
        crypto::hasher::hash,
        units::{KIB_USIZE, MIB_USIZE},
    };
    use std::fmt::Write as _;
    use std::io::{Cursor, repeat};
    use std::sync::LazyLock;

    /// The Splitmask is used to determine if a chunk is a chunk boundary.
    const SIZE: usize = MIB_USIZE;
    /// The minimum size of a chunk.
    const MIN_SIZE: usize = 512 * KIB_USIZE;
    /// The maximum size of a chunk.
    const MAX_SIZE: usize = 8 * MIB_USIZE;

    static TABLES: LazyLock<RabinTables> = LazyLock::new(|| RabinTables::new(TEST_POLY));

    fn chunker<R: Read + Send>(reader: R, size_hint: usize) -> ChunkIter<'static, R> {
        let params = RabinParams::new(SIZE, MIN_SIZE, MAX_SIZE).unwrap();
        ChunkIter::new(&TABLES, params, reader, size_hint)
    }

    /// One set of tables serves every file, also several at once, without one file's
    /// window or buffer reaching another.
    #[test]
    fn iterators_sharing_tables_are_independent() {
        const MAX: usize = 4 * KIB_USIZE;
        let params = RabinParams::new(KIB_USIZE, constants::WINDOW_SIZE, MAX).unwrap();
        // Whole read buffers, a short last chunk, less than a minimum chunk, nothing.
        let files = [64 * KIB_USIZE, 20_001, 10, 0].map(|len| {
            let mut data = vec![0; len];
            fill_seeded(len as u64, &mut data);
            data
        });
        let alone = files.each_ref().map(|data| {
            let tables = RabinTables::new(TEST_POLY);
            ChunkIter::new(&tables, params, Cursor::new(data), data.len())
                .collect::<RusticResult<Vec<_>>>()
                .unwrap()
        });
        let mut iters = files
            .each_ref()
            .map(|data| ChunkIter::new(&TABLES, params, Cursor::new(data), data.len()));
        let mut together = files.each_ref().map(|_| Vec::new());
        loop {
            let mut done = true;
            for (iter, chunks) in iters.iter_mut().zip(&mut together) {
                if let Some(chunk) = iter.next() {
                    chunks.push(chunk.unwrap());
                    done = false;
                }
            }
            if done {
                break;
            }
        }
        assert!(alone[0].iter().any(|chunk| chunk.len() < MAX));
        assert_eq!(together, alone);
        assert_eq!(together.map(|chunks| chunks.concat()), files);
    }

    #[test]
    fn boundaries_match_stock_restic() -> anyhow::Result<()> {
        // Stock restic 0.20.0: back up this SplitMix64 stream with --stdin.
        // Use the repository config polynomial and take blob IDs in tree content
        // order, with plaintext lengths from the index.
        const RANDOM_DATA_SIZE: usize = 4 * MIB_USIZE;
        const SEED: u64 = 23;
        let mut data = vec![0u8; RANDOM_DATA_SIZE];
        fill_seeded(SEED, &mut data);
        let params = RabinParams::new(SIZE, MIN_SIZE, MAX_SIZE)?;
        let tables = RabinTables::new(0x003B_F6B7_6256_1873);
        let chunker = ChunkIter::new(&tables, params, Cursor::new(data), 0);
        let mut actual = String::new();
        for chunk in chunker {
            let chunk = chunk?;
            writeln!(actual, "{} {}", chunk.len(), hash(&chunk).to_hex().as_str())?;
        }
        assert_eq!(actual, include_str!("snapshots/rabin-chunks.txt"));
        Ok(())
    }

    #[test]
    fn min_size_below_the_read_buffer_keeps_chunks_within_max_size() {
        const SMALL_SIZE: usize = 8 * KIB_USIZE;
        const SMALL_MIN_SIZE: usize = 2 * KIB_USIZE;
        const SMALL_MAX_SIZE: usize = 32 * KIB_USIZE;
        let mut data = vec![0u8; 64 * KIB_USIZE];
        fill_seeded(23, &mut data);

        let params = RabinParams::new(SMALL_SIZE, SMALL_MIN_SIZE, SMALL_MAX_SIZE).unwrap();
        let chunks = ChunkIter::new(&TABLES, params, Cursor::new(&data), 0)
            .collect::<RusticResult<Vec<_>>>()
            .unwrap();

        assert!(chunks.iter().all(|chunk| chunk.len() <= SMALL_MAX_SIZE));
        assert_eq!(chunks.concat(), data);
    }

    #[test]
    fn short_reads_do_not_shrink_later_buffer_requests() {
        const MIN: usize = constants::WINDOW_SIZE;

        struct ShortThenFullReader {
            data: Vec<u8>,
            pos: usize,
            min_size: usize,
            buffer_requests: Vec<usize>,
        }

        impl Read for ShortThenFullReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos == self.data.len() {
                    return Ok(0);
                }
                if self.pos >= self.min_size {
                    self.buffer_requests.push(out.len());
                }
                let remaining = self.data.len() - self.pos;
                let size = if self.pos == self.min_size {
                    1
                } else {
                    out.len().min(remaining)
                };
                out[..size].copy_from_slice(&self.data[self.pos..self.pos + size]);
                self.pos += size;
                Ok(size)
            }
        }

        let mut data = vec![0u8; MIN + 2];
        fill_seeded(23, &mut data);
        let mut rabin = Rabin64::new(&TABLES);
        let mut window = data[MIN - constants::WINDOW_SIZE..MIN].iter().copied();
        _ = rabin.reset_and_prefill_window(&mut window);
        rabin.slide(data[MIN - 1]);
        let hash_at_min = rabin.hash;
        assert_ne!(hash_at_min, 0);
        rabin.slide(data[MIN]);
        assert_ne!(rabin.hash, 0);
        let split_mask = hash_at_min | rabin.hash;

        let mut params = RabinParams::new(MIN, MIN, MIN + 2).unwrap();
        params.split_mask = split_mask;
        let expected = ChunkIter::new(&TABLES, params, Cursor::new(data.clone()), 0)
            .next()
            .unwrap()
            .unwrap();
        let reader = ShortThenFullReader {
            data,
            pos: 0,
            min_size: MIN,
            buffer_requests: Vec::new(),
        };
        let mut chunker = ChunkIter::new(&TABLES, params, reader, 0);

        let chunk = chunker.next().unwrap().unwrap();
        assert_eq!(chunk.len(), MIN + 2);
        assert_eq!(chunk, expected);
        assert_eq!(chunker.reader.buffer_requests, [constants::BUF_SIZE; 2]);
    }

    #[test]
    fn min_size_has_to_fill_the_rolling_hash_window() {
        let window = constants::WINDOW_SIZE;

        assert!(RabinParams::new(SIZE, window - 1, MAX_SIZE).is_err());
        assert!(RabinParams::new(SIZE, window, MAX_SIZE).is_ok());
    }

    #[test]
    fn zeros_filling_the_window_right_after_min_size_cut_there() {
        const ZEROS_START: usize = MIN_SIZE - 50;
        let mut data = vec![0u8; MIN_SIZE + 1000];
        fill_seeded(23, &mut data);
        data.iter_mut()
            .filter(|byte| **byte == 0)
            .for_each(|byte| *byte = 1);
        data[ZEROS_START..ZEROS_START + 400].fill(0);

        let first_chunk = chunker(Cursor::new(data), 0).next().unwrap().unwrap();

        // Pin the existing chunk boundary independently of the window constant.
        assert_eq!(first_chunk.len(), ZEROS_START + 64);
    }

    #[test]
    fn chunk_empty() {
        let empty: Vec<u8> = vec![];
        let mut reader = Cursor::new(empty);
        let chunker = chunker(&mut reader, 0);

        assert_eq!(0, chunker.into_iter().count());
    }

    #[test]
    fn chunk_empty_wrong_hint() {
        let empty: Vec<u8> = vec![];
        let mut reader = Cursor::new(empty);
        let chunker = chunker(&mut reader, 100);

        assert_eq!(0, chunker.into_iter().count());
    }

    #[test]
    fn chunk_zeros() {
        let mut reader = repeat(0u8);
        let mut chunker = chunker(&mut reader, usize::MAX);

        let chunk = chunker.next().unwrap().unwrap();
        assert_eq!(MIN_SIZE, chunk.len());
    }
}
