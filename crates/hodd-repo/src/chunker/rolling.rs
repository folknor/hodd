//! Rabin rolling hash over `F_2[X]`, as used for content-defined chunking.
//!
//! Ported from `rustic_cdc` 0.3.1 (<https://crates.io/crates/rustic_cdc>), Copyright (c) 2016
//! Vincent Cantin, MIT licence; the licence text is in `LICENSE-rustic_cdc` at the crate root.
//! Only the parts hodd uses are kept. The arithmetic is unchanged, so chunk boundaries stay
//! identical to restic's for the same polynomial. Changes: the window size is the constant
//! [`WINDOW_SIZE`] instead of a runtime parameter, the `RollingHash64` trait is gone (the
//! methods are inherent), unused methods and tables are dropped, and the tables are a value of
//! their own, [`RabinTables`], that every hash over the same polynomial borrows.

/// Size of the rolling hash window in bytes. Part of the chunk boundaries of existing backups.
pub(crate) const WINDOW_SIZE: usize = 64;

/// Mask turning a running window index into a valid one (the size is a power of two).
const WINDOW_SIZE_MASK: usize = WINDOW_SIZE - 1;

/// A polynomial over `F_2[X]`.
pub(crate) trait Polynom {
    /// The degree of the polynomial; `-1` for zero.
    fn degree(&self) -> i32;

    /// Returns the remainder of the polynomial divided by `m`.
    #[must_use]
    fn modulo(&self, m: &Self) -> Self;
}

/// A 64 bit polynomial.
pub(crate) type Polynom64 = u64;

impl Polynom for Polynom64 {
    #[expect(
        clippy::cast_possible_wrap,
        reason = "leading_zeros is at most 64, which fits an i32"
    )]
    fn degree(&self) -> i32 {
        63 - self.leading_zeros() as i32
    }

    fn modulo(&self, m: &Self) -> Self {
        let mut p = *self;
        while p.degree() >= m.degree() {
            p ^= m << (p.degree() - m.degree());
        }

        p
    }
}

/// Index into a 256-entry table from the low byte of a shifted hash.
fn table_index(value: Polynom64) -> usize {
    usize::from(value.to_le_bytes()[0])
}

/// What the rolling hash needs to know about its polynomial.
///
/// Building this takes longer than hashing a small file, so it is built once and shared.
#[derive(Debug)]
pub(crate) struct RabinTables {
    /// The number of bits to shift the hash right to get the byte that overflows the degree.
    polynom_shift: i32,

    /// Precalculated out table: `out[b]` is the hash of `b` followed by `WINDOW_SIZE - 1`
    /// zero bytes.
    out_table: [Polynom64; 256],
    /// Precalculated mod table: `mod[b]` is `(b << k) mod pol | (b << k)`.
    mod_table: [Polynom64; 256],
}

/// A rolling hash for 64 bit polynomials from Rabin, over a window of [`WINDOW_SIZE`] bytes.
#[derive(Debug, Clone)]
pub(crate) struct Rabin64<'t> {
    tables: &'t RabinTables,
    /// The data window.
    window_data: [u8; WINDOW_SIZE],
    /// The current window index.
    window_index: usize,
    /// The current hash.
    pub(crate) hash: Polynom64,
}

impl RabinTables {
    /// Calculates the out table, which removes the byte sliding out of the window.
    fn calculate_out_table(mod_polynom: Polynom64) -> [Polynom64; 256] {
        let mut out_table = [0; 256];
        for (b, elem) in (0..=u8::MAX).zip(out_table.iter_mut()) {
            let mut hash = Polynom64::from(b).modulo(&mod_polynom);
            for _ in 0..WINDOW_SIZE - 1 {
                hash <<= 8;
                hash = hash.modulo(&mod_polynom);
            }
            *elem = hash;
        }

        out_table
    }

    /// Calculates the mod table, which reduces the byte overflowing the degree.
    fn calculate_mod_table(mod_polynom: Polynom64) -> [Polynom64; 256] {
        let mut mod_table = [0; 256];
        let k = mod_polynom.degree();
        for (b, elem) in (0..=u8::MAX).zip(mod_table.iter_mut()) {
            let p: Polynom64 = Polynom64::from(b) << k;
            *elem = p.modulo(&mod_polynom) | p;
        }

        mod_table
    }

    /// Creates the tables for the modulo polynomial `mod_polynom`, whose degree has to be
    /// between 8 and 56.
    #[must_use]
    pub(crate) fn new(mod_polynom: Polynom64) -> Self {
        Self {
            polynom_shift: mod_polynom.degree() - 8,
            out_table: Self::calculate_out_table(mod_polynom),
            mod_table: Self::calculate_mod_table(mod_polynom),
        }
    }
}

impl<'t> Rabin64<'t> {
    /// Creates a rolling hash over an empty window.
    #[must_use]
    pub(crate) fn new(tables: &'t RabinTables) -> Self {
        Self {
            tables,
            window_data: [0; WINDOW_SIZE],
            window_index: 0,
            hash: 0,
        }
    }

    /// Resets the window and the hash, then fills the window with up to `WINDOW_SIZE - 1` bytes
    /// from `iter`. Returns the number of bytes read.
    pub(crate) fn reset_and_prefill_window<I>(&mut self, iter: &mut I) -> usize
    where
        I: Iterator<Item = u8>,
    {
        self.hash = 0;
        self.window_index = 0;
        let mut nb_bytes_read = 0;
        for _ in 0..WINDOW_SIZE - 1 {
            let Some(b) = iter.next() else {
                break;
            };
            // The window is taken to hold zeroes, so there is nothing to take out of the hash.
            self.window_data[self.window_index] = b;
            let mod_index = table_index(self.hash >> self.tables.polynom_shift);
            self.hash <<= 8;
            self.hash |= Polynom64::from(b);
            self.hash ^= self.tables.mod_table[mod_index];

            self.window_index = (self.window_index + 1) & WINDOW_SIZE_MASK;

            nb_bytes_read += 1;
        }

        // The loop above did not overwrite that element.
        self.window_data[self.window_index] = 0;

        nb_bytes_read
    }

    /// Slides the window by one byte.
    #[inline]
    pub(crate) fn slide(&mut self, byte: u8) {
        // Take the old value out of the window and the hash.
        let out_value = self.window_data[self.window_index];
        self.hash ^= self.tables.out_table[usize::from(out_value)];

        // Put the new value in the window and in the hash.
        self.window_data[self.window_index] = byte;
        let mod_index = table_index(self.hash >> self.tables.polynom_shift);
        self.hash <<= 8;
        self.hash |= Polynom64::from(byte);
        self.hash ^= self.tables.mod_table[mod_index];

        self.window_index = (self.window_index + 1) & WINDOW_SIZE_MASK;
    }

    /// Resets the window and the hash to the empty state.
    #[cfg(test)]
    fn reset(&mut self) {
        self.window_data = [0; WINDOW_SIZE];
        self.window_index = 0;
        self.hash = 0;
    }

    /// Hashes `bytes` with the raw modulo formula, without the tables.
    #[cfg(test)]
    fn hash_block(&mut self, bytes: &[u8], mod_polynom: Polynom64) {
        for v in bytes {
            self.hash <<= 8;
            self.hash |= Polynom64::from(*v);
            self.hash = self.hash.modulo(&mod_polynom);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chunker::rabin::TEST_POLY;

    #[test]
    fn polynom_degree() {
        assert_eq!(0u64.degree(), -1);
        assert_eq!(1u64.degree(), 0);

        assert_eq!(((1u64 << 7) - 1).degree(), 6);
        assert_eq!((1u64 << 7).degree(), 7);
        assert_eq!(((1u64 << 7) + 1).degree(), 7);
    }

    #[test]
    fn polynom_modulo() {
        assert_eq!(7u64.modulo(&3), 1);
        assert_eq!(7u64.modulo(&4), 3);
        assert_eq!(7u64.modulo(&2), 1);

        assert_eq!(16u64.modulo(&8), 0);
        assert_eq!(19u64.modulo(&8), 3);

        assert_eq!(16u64.modulo(&4), 0);
        assert_eq!(19u64.modulo(&4), 3);
    }

    #[test]
    fn rabin_hash() {
        // Random meaningless data.
        let data = [
            17u8, 28, 53, 64, 175, 216, 27, 208, 109, 130, 143, 35, 93, 244, 45, 18, 64, 193, 204,
            59, 169, 139, 53, 59, 55, 65, 242, 73, 60, 198, 45, 22, 56, 90, 81, 181,
        ];

        let tables = RabinTables::new(TEST_POLY);
        let mut rabin1 = Rabin64::new(&tables);
        let mut rabin2 = Rabin64::new(&tables);

        // Block by block, no optimization, used raw modulo formula.
        for i in 0..data.len() {
            let block = &data[i.saturating_sub(WINDOW_SIZE - 1)..=i];
            rabin1.reset();
            rabin1.hash_block(block, TEST_POLY);

            rabin2.slide(data[i]);

            assert_eq!(rabin1.hash, rabin2.hash);
        }
    }

    #[test]
    fn prefill_matches_sliding() {
        let data: Vec<u8> = (0..=u8::MAX).cycle().take(200).collect();

        let tables = RabinTables::new(TEST_POLY);
        let mut slid = Rabin64::new(&tables);
        let mut prefilled = Rabin64::new(&tables);
        slid.reset();
        for &b in &data[..WINDOW_SIZE - 1] {
            slid.slide(b);
        }

        let read = prefilled.reset_and_prefill_window(&mut data.iter().copied());
        assert_eq!(read, WINDOW_SIZE - 1);
        assert_eq!(slid.hash, prefilled.hash);

        for &b in &data[WINDOW_SIZE - 1..] {
            slid.slide(b);
            prefilled.slide(b);
            assert_eq!(slid.hash, prefilled.hash);
        }
    }
}
