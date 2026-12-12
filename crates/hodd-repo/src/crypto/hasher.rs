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

    #[test]
    fn hashing_a_bytes_list_matches_contiguous_hash() -> anyhow::Result<()> {
        crate::randomness::check_byte_cases(|bytes| {
            check_segments(bytes, 4096)?;
            if bytes.len() == 4097 {
                for chunk_size in [1, 63, 64, 65, 4095, 4097, 4098] {
                    check_segments(bytes, chunk_size)?;
                }
            }
            Ok(())
        })
    }

    fn check_segments(bytes: &[u8], chunk_size: usize) -> anyhow::Result<()> {
        let mut list = BytesList::default();
        for chunk in bytes.chunks(chunk_size) {
            list.add(bytes::Bytes::copy_from_slice(chunk));
        }
        anyhow::ensure!(
            list.hash() == hash(bytes),
            "hash differed with segment size {chunk_size}"
        );
        Ok(())
    }
}
