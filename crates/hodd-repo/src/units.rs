//! Binary byte units in the integer types used for chunk and pack sizes.

pub(crate) const KIB_USIZE: usize = 1 << 10;
pub(crate) const MIB_USIZE: usize = KIB_USIZE * KIB_USIZE;
pub(crate) const KIB_U32: u32 = 1 << 10;
pub(crate) const MIB_U32: u32 = KIB_U32 * KIB_U32;
pub(crate) const MIB_U64: u64 = 1 << 20;

/// A byte count used by repository configuration options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ByteSize(pub(crate) u64);

impl ByteSize {
    /// Construct a byte count from kibibytes.
    ///
    /// # Panics
    ///
    /// Panics if the byte count exceeds `u64::MAX`.
    #[must_use]
    #[cfg(any(test, feature = "verify-pipelines"))]
    pub(crate) const fn kib(size: u64) -> Self {
        Self(size.checked_mul(1024).expect("kibibyte count exceeds u64"))
    }

    /// Construct a byte count from mebibytes.
    ///
    /// # Panics
    ///
    /// Panics if the byte count exceeds `u64::MAX`.
    #[must_use]
    pub const fn mib(size: u64) -> Self {
        Self(
            size.checked_mul(MIB_U64)
                .expect("mebibyte count exceeds u64"),
        )
    }

    /// Return the byte count.
    #[must_use]
    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ByteSize {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        let exponent = self.0.ilog2() / 10;
        let unit = match exponent {
            1 => "KiB",
            2 => "MiB",
            3 => "GiB",
            4 => "TiB",
            5 => "PiB",
            6 => "EiB",
            _ => unreachable!("u64 counts above 1023 use exponents 1 through 6"),
        };
        let value = self.0 as f64 / (1_u64 << (10 * exponent)) as f64;
        let precision = f.precision().unwrap_or(1);
        write!(f, "{value:.precision$} {unit}")
    }
}
