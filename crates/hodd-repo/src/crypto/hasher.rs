use sha2::{Digest, Sha256};

use crate::id::Id;

/// Hashes the given data.
///
/// # Arguments
///
/// * `data` - The data to hash.
///
/// # Returns
///
/// The hash Id of the data.
#[must_use]
pub fn hash(data: &[u8]) -> Id {
    Id::new(Sha256::digest(data).into())
}

pub struct Hasher(Sha256);

impl Hasher {
    pub fn new() -> Self {
        Self(Sha256::default())
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finalize(self) -> Id {
        Id::new(self.0.finalize().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BytesList;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn hashing_a_bytes_list_matches_contiguous_hash(bytes in prop::collection::vec(prop::num::u8::ANY, 0..65536))  {
            let mut list = BytesList::default();
            for chunk in bytes.chunks(4096) {
                list.add(bytes::Bytes::copy_from_slice(chunk));
            }
            prop_assert_eq!(list.hash(), hash(&bytes));
        }
    }
}
