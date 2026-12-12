use crate::{
    backend::FileType,
    blob::BlobType,
    id::Id,
    impl_repoid,
    repofile::indexfile::{IndexBlob, IndexPack},
};

impl_repoid!(PackId, FileType::Pack);

pub(super) mod constants {
    /// The overhead of compression and encryption
    pub(super) const COMP_OVERHEAD: u32 = crate::crypto::OVERHEAD;
    /// The length of the length field within the pack header
    pub(super) const LENGTH_LEN: u32 = 4;
}

/// The length field within the pack header (which is the total length of the pack header)
#[derive(Debug, Clone, Copy)]
pub struct PackHeaderLength(pub u32);

impl PackHeaderLength {
    /// Create a new [`PackHeaderLength`] from a [`u32`]
    ///
    /// # Arguments
    ///
    /// * `len` - The length of the pack header
    #[must_use]
    pub(crate) const fn from_u32(len: u32) -> Self {
        Self(len)
    }

    /// Generate the binary representation of the pack header length.
    pub(crate) const fn to_binary(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }
}

/// An entry in the pack header
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderEntry {
    /// Entry for an uncompressed data blob
    Data {
        /// Lengths within a packfile
        len: u32,
        /// Id of data blob
        id: Id,
    },

    /// Entry for an uncompressed tree blob
    Tree {
        /// Lengths within a packfile
        len: u32,
        /// Id of tree blob
        id: Id,
    },

    /// Entry for a compressed data blob
    CompData {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed data blob
        id: Id,
    },

    /// Entry for a compressed tree blob
    CompTree {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed tree blob
        id: Id,
    },
}

impl HeaderEntry {
    /// The length of an uncompressed header entry
    const ENTRY_LEN: u32 = 37;

    /// The length of a compressed header entry
    pub(crate) const ENTRY_LEN_COMPRESSED: u32 = 41;

    /// Append restic's encoding of this entry: type byte, little-endian lengths, raw ID.
    fn write_to(self, output: &mut Vec<u8>) {
        let (tag, len, len_data, id) = match self {
            Self::Data { len, id } => (0, len, None, id),
            Self::Tree { len, id } => (1, len, None, id),
            Self::CompData { len, len_data, id } => (2, len, Some(len_data), id),
            Self::CompTree { len, len_data, id } => (3, len, Some(len_data), id),
        };

        output.push(tag);
        output.extend_from_slice(&len.to_le_bytes());
        if let Some(len_data) = len_data {
            output.extend_from_slice(&len_data.to_le_bytes());
        }
        output.extend_from_slice(id.as_bytes());
    }

    /// Read a [`HeaderEntry`] from an [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `blob` - The [`IndexBlob`] to read from
    fn from_blob(blob: &IndexBlob) -> Self {
        let len = blob.location.length;
        let id = *blob.id;
        match (blob.location.uncompressed_length, blob.tpe) {
            (None, BlobType::Data) => Self::Data { len, id },
            (None, BlobType::Tree) => Self::Tree { len, id },
            (Some(len_data), BlobType::Data) => Self::CompData {
                len,
                len_data: len_data.get(),
                id,
            },
            (Some(len_data), BlobType::Tree) => Self::CompTree {
                len,
                len_data: len_data.get(),
                id,
            },
        }
    }

    /// The length of this header entry
    const fn length(&self) -> u32 {
        match &self {
            Self::Data { .. } | Self::Tree { .. } => Self::ENTRY_LEN,
            Self::CompData { .. } | Self::CompTree { .. } => Self::ENTRY_LEN_COMPRESSED,
        }
    }
}

/// Bytes of a pack file that belong to no blob: the header's encryption
/// overhead and the trailing header length field.
pub(crate) const PACK_FIXED_OVERHEAD: u32 =
    constants::COMP_OVERHEAD.saturating_add(constants::LENGTH_LEN);

/// Bytes `blob` takes in its pack file: its stored length plus its header entry.
#[must_use]
pub(crate) fn blob_pack_bytes(blob: &IndexBlob) -> u64 {
    u64::from(blob.location.length).saturating_add(u64::from(
        match blob.location.uncompressed_length {
            None => HeaderEntry::ENTRY_LEN,
            Some(_) => HeaderEntry::ENTRY_LEN_COMPRESSED,
        },
    ))
}

/// Pack header entries borrowed from an index pack.
#[derive(Debug, Clone)]
pub struct PackHeaderRef<'a>(pub &'a [IndexBlob]);

impl<'a> PackHeaderRef<'a> {
    /// Create a new [`PackHeaderRef`] from a [`IndexPack`]
    ///
    /// # Arguments
    ///
    /// * `pack` - The [`IndexPack`] to create the [`PackHeaderRef`] from
    #[must_use]
    pub(crate) fn from_index_pack(pack: &'a IndexPack) -> Self {
        Self(&pack.blobs)
    }

    /// Calculate the pack header size from the contained blobs
    #[must_use]
    pub(crate) fn size(&self) -> usize {
        self.0
            .iter()
            .fold(constants::COMP_OVERHEAD as usize, |acc, blob| {
                acc.saturating_add(HeaderEntry::from_blob(blob).length() as usize)
            })
    }

    /// Calculate the pack size from the contained blobs
    #[must_use]
    pub(crate) fn pack_size(&self) -> u64 {
        self.0
            .iter()
            .fold(u64::from(PACK_FIXED_OVERHEAD), |acc, blob| {
                acc.saturating_add(blob_pack_bytes(blob))
            })
    }

    /// Generate the binary representation of the pack header.
    pub(crate) fn to_binary(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(self.size());
        for blob in self.0 {
            HeaderEntry::from_blob(blob).write_to(&mut output);
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_header_entries_match_restic_layout() -> anyhow::Result<()> {
        let hash = std::array::from_fn(|i| u8::try_from(i).unwrap_or_default());
        let id = Id::new(hash);
        let len = 0x0102_0304;
        let len_data = 0x0506_0708;
        let entries = [
            HeaderEntry::Data { len, id },
            HeaderEntry::Tree { len, id },
            HeaderEntry::CompData { len, len_data, id },
            HeaderEntry::CompTree { len, len_data, id },
        ];

        for (tag, entry) in (0_u8..).zip(entries) {
            let mut expected = vec![tag, 4, 3, 2, 1];
            if tag >= 2 {
                expected.extend_from_slice(&[8, 7, 6, 5]);
            }
            expected.extend_from_slice(&hash);

            let mut encoded = Vec::new();
            entry.write_to(&mut encoded);
            assert_eq!(encoded, expected);
            assert_eq!(encoded.len(), usize::try_from(entry.length())?);
        }
        Ok(())
    }

    #[test]
    fn pack_header_length_is_little_endian() {
        assert_eq!(
            PackHeaderLength::from_u32(0x0102_0304).to_binary(),
            [4, 3, 2, 1]
        );
    }
}
