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

    pub(super) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.array()?))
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
    use super::LeCursor;

    #[test]
    fn record_offset_must_skip_consumed_bytes_and_leave_input() {
        let bytes = [0x34, 0x12, 0xcc, 0x78, 0x56];
        let mut cursor = LeCursor::new(&bytes);
        assert_eq!(cursor.u16(), Some(0x1234));
        assert_eq!(cursor.take(usize::MAX), None);
        assert_eq!(cursor.next_record(1), None);
        assert_eq!(cursor.next_record(2), Some(&bytes[2..]));
        assert_eq!(cursor.next_record(3), Some(&bytes[3..]));
        assert_eq!(cursor.next_record(bytes.len()), None);
    }
}
