pub(crate) mod packer;
pub(crate) mod tree;

use std::{cmp::Ordering, num::NonZeroU32};

use enum_map::{Enum, EnumMap};
use serde_derive::{Deserialize, Serialize};

use crate::define_new_id_struct;

/// All [`BlobType`]s which are supported by the repository
pub const ALL_BLOB_TYPES: [BlobType; 2] = [BlobType::Tree, BlobType::Data];

#[derive(
    Serialize,
    Deserialize,
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Enum,
    derive_more::Display,
)]
/// The type a `blob` or a `packfile` can have
pub enum BlobType {
    #[serde(rename = "tree")]
    /// This is a tree blob
    Tree,
    #[serde(rename = "data")]
    /// This is a data blob
    Data,
}

impl BlobType {
    /// Defines the cacheability of a [`BlobType`]
    ///
    /// # Returns
    ///
    /// `true` if the [`BlobType`] is cacheable, `false` otherwise
    #[must_use]
    pub(crate) const fn is_cacheable(self) -> bool {
        match self {
            Self::Tree => true,
            Self::Data => false,
        }
    }
}

pub type BlobTypeMap<T> = EnumMap<BlobType, T>;

define_new_id_struct!(BlobId, "blob");

/// A marker trait for Ids which identify Blobs in pack files
pub trait PackedId: Copy + Into<BlobId> + From<BlobId> {
    /// The `BlobType` of the blob identified by the Id
    const TYPE: BlobType;
}

#[macro_export]
/// Generate newtypes for `Id`s identifying packed blobs
macro_rules! impl_blobid {
    ($a:ident, $b: expr) => {
        $crate::define_new_id_struct!($a, concat!("blob of type", stringify!($b)));
        impl From<$crate::blob::BlobId> for $a {
            fn from(id: $crate::blob::BlobId) -> Self {
                (*id).into()
            }
        }
        impl From<$a> for $crate::blob::BlobId {
            fn from(id: $a) -> Self {
                (*id).into()
            }
        }
        impl $crate::blob::PackedId for $a {
            const TYPE: $crate::blob::BlobType = $b;
        }
    };
}

impl_blobid!(DataId, BlobType::Data);

/// `BlobLocation` contains information about a blob within a pack
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobLocation {
    /// The offset of the blob within the pack
    pub offset: u32,
    /// The length of the blob
    pub length: u32,
    /// The uncompressed length of the blob
    pub uncompressed_length: Option<NonZeroU32>,
}

impl PartialOrd<Self> for BlobLocation {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BlobLocation {
    fn cmp(&self, other: &Self) -> Ordering {
        self.offset.cmp(&other.offset)
    }
}

impl BlobLocation {
    /// Get the length of the data contained in this blob
    ///
    /// The `length` originates from repository metadata and may be corrupt. A blob that is
    /// shorter than the encryption overhead of 32 bytes is reported as empty instead of
    /// underflowing; reading such a blob fails later when decrypting.
    pub const fn data_length(&self) -> u32 {
        match self.uncompressed_length {
            None => self.length.saturating_sub(32),
            Some(length) => NonZeroU32::get(length),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(0, None, 0)] // corrupt: shorter than the encryption overhead
    #[case(31, None, 0)] // corrupt: one byte short of the encryption overhead
    #[case(32, None, 0)] // empty blob
    #[case(33, None, 1)]
    #[case(1000, None, 968)]
    #[case(0, NonZeroU32::new(7), 7)] // compressed blobs report their uncompressed length
    #[case(1000, NonZeroU32::new(7), 7)]
    fn test_data_length(
        #[case] length: u32,
        #[case] uncompressed_length: Option<NonZeroU32>,
        #[case] expected: u32,
    ) {
        let location = BlobLocation {
            offset: 0,
            length,
            uncompressed_length,
        };
        assert_eq!(location.data_length(), expected);
    }

    #[test]
    fn test_data_length_from_untrusted_index() {
        // `length` comes straight from the (untrusted) index file
        let location: BlobLocation =
            serde_json::from_str(r#"{"offset":0,"length":5}"#).expect("valid json");
        assert_eq!(location.uncompressed_length, None);
        assert_eq!(location.data_length(), 0);
    }
}
