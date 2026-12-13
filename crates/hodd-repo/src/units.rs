//! Binary byte units in the integer types used for chunk and pack sizes.

pub(crate) const KIB_USIZE: usize = 1 << 10;
pub(crate) const MIB_USIZE: usize = KIB_USIZE * KIB_USIZE;
pub(crate) const KIB_U32: u32 = 1 << 10;
pub(crate) const MIB_U32: u32 = KIB_U32 * KIB_U32;
pub(crate) const MIB_U64: u64 = 1 << 20;

/// A byte count used by repository configuration options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl ByteSize {
    /// Construct a byte count from kibibytes.
    #[must_use]
    pub const fn kib(size: u64) -> Self {
        Self(size * 1024)
    }

    /// Construct a byte count from mebibytes.
    #[must_use]
    pub const fn mib(size: u64) -> Self {
        Self(size * MIB_U64)
    }

    /// Return the byte count.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ByteSize {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        let units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
        let exponent = self.0.ilog2() / 10;
        let value = self.0 as f64 / (1_u64 << (10 * exponent)) as f64;
        let precision = f.precision().unwrap_or(1);
        write!(f, "{value:.precision$} {}", units[exponent as usize - 1])
    }
}
