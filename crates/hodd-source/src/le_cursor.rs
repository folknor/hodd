//! Bounded reads from little-endian Windows metadata buffers.

use std::mem::size_of;

pub(super) struct LeCursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> LeCursor<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(super) fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.position.checked_add(len)?;
        let bytes = self.bytes.get(self.position..end)?;
        self.position = end;
        Some(bytes)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub(super) fn u8(&mut self) -> Option<u8> {
        Some(u8::from_le_bytes(self.array()?))
    }

    pub(super) fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.array()?))
    }

    pub(super) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.array()?))
    }

    pub(super) fn wide(&mut self, len: usize) -> Option<Vec<u16>> {
        let (pairs, remainder) = self.take(len)?.as_chunks::<{ size_of::<u16>() }>();
        remainder
            .is_empty()
            .then(|| pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect())
    }

    /// An offset is relative to the record start. Require space for the next record
    /// and keep it beyond the bytes already consumed by the current one.
    pub(super) fn next_record(&self, offset: usize) -> Option<&'a [u8]> {
        if offset < self.position || offset >= self.bytes.len() {
            return None;
        }
        self.bytes.get(offset..)
    }
}

#[cfg(test)]
mod tests {
    use crate::{dirinfo, reparse, winattrs};

    #[test]
    fn record_bounds_hold_across_payload_lengths() -> anyhow::Result<()> {
        for len in 1usize..=128 {
            let wide_bytes = u16::try_from(len * 2)?;
            let name = vec![u16::from(b'x'); len];

            let mut dir = vec![0; dirinfo::FILE_NAME];
            dir[dirinfo::FILE_NAME_LENGTH..][..4]
                .copy_from_slice(&u32::from(wide_bytes).to_le_bytes());
            dir.extend(name.iter().flat_map(|c| c.to_le_bytes()));
            assert_eq!(dirinfo::tests::parse_names(&dir), Some(vec![name.clone()]));
            for end in 0..dir.len() {
                assert!(dirinfo::tests::parse_names(&dir[..end]).is_none());
            }

            let mut link = Vec::new();
            link.extend_from_slice(&0xA000_0003u32.to_le_bytes());
            link.extend_from_slice(&(8 + wide_bytes).to_le_bytes());
            link.extend_from_slice(&0u16.to_le_bytes()); // Reserved.
            link.extend_from_slice(&0u16.to_le_bytes()); // Substitute name offset.
            link.extend_from_slice(&wide_bytes.to_le_bytes());
            link.extend_from_slice(&wide_bytes.to_le_bytes()); // Empty print name at end.
            link.extend_from_slice(&0u16.to_le_bytes());
            link.extend(name.iter().flat_map(|c| c.to_le_bytes()));
            let parsed =
                reparse::parse_link(&link).ok_or_else(|| anyhow::anyhow!("link must parse"))?;
            assert_eq!(parsed.target, name);
            assert!(!parsed.is_volume_mount);
            for end in 0..link.len() {
                assert!(reparse::parse_link(&link[..end]).is_none());
            }

            let mut ea = vec![0; 5]; // Last record, flags unset.
            ea.push(1); // One-byte name.
            ea.extend_from_slice(&u16::try_from(len)?.to_le_bytes());
            ea.extend_from_slice(b"X\0");
            ea.resize(ea.len() + len, 0x55);
            assert_eq!(
                winattrs::parse_full_ea(&ea),
                Some(vec![("X".into(), vec![0x55; len])])
            );
            for end in 1..ea.len() {
                assert!(winattrs::parse_full_ea(&ea[..end]).is_none());
            }

            let dir_last = dir.clone();
            let ea_last = ea.clone();
            let dir_end = dir.len();
            let ea_end = ea.len();
            dir.extend_from_slice(&dir_last);
            ea.extend_from_slice(&ea_last);

            dir[..4].copy_from_slice(&u32::try_from(dir_end)?.to_le_bytes());
            ea[..4].copy_from_slice(&u32::try_from(ea_end)?.to_le_bytes());
            assert_eq!(
                dirinfo::tests::parse_names(&dir),
                Some(vec![name.clone(), name])
            );
            assert_eq!(
                winattrs::parse_full_ea(&ea)
                    .ok_or_else(|| anyhow::anyhow!("ea must parse"))?
                    .len(),
                2
            );

            // The next record can be valid in isolation and still overlap its predecessor.
            dir.remove(dir_end - 1);
            ea.remove(ea_end - 1);
            dir[..4].copy_from_slice(&u32::try_from(dir_end - 1)?.to_le_bytes());
            ea[..4].copy_from_slice(&u32::try_from(ea_end - 1)?.to_le_bytes());
            assert!(dirinfo::tests::parse_names(&dir).is_none());
            assert!(winattrs::parse_full_ea(&ea).is_none());
        }
        Ok(())
    }
}
