//! Binary byte units in the integer types used for chunk and pack sizes.

pub(crate) const KIB_USIZE: usize = 1 << 10;
pub(crate) const MIB_USIZE: usize = KIB_USIZE * KIB_USIZE;
pub(crate) const MIB_U32: u32 = 1 << 20;
pub(crate) const MIB_U64: u64 = 1 << 20;
