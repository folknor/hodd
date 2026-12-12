//! Parsing of `FILE_FULL_DIR_INFO` buffers, as returned by
//! `GetFileInformationByHandleEx(FileFullDirectoryInfo)` when a directory is enumerated
//! through its handle (handle-relative traversal, design §2). Portable so it is tested on
//! Linux; the Windows side checks the offsets against windows-sys's struct at compile time.

use std::mem::size_of;

use crate::le_cursor::LeCursor;

/// Offset of `NextEntryOffset` (u32).
pub const NEXT_ENTRY_OFFSET: usize = 0;
/// Offset of `FileAttributes` (u32). Read only for `FILE_ATTRIBUTE_RECALL_ON_OPEN`, which
/// Windows reports through enumeration and not on a handle.
pub const FILE_ATTRIBUTES: usize = 56;
/// Offset of `FileNameLength` (u32, bytes).
pub const FILE_NAME_LENGTH: usize = 60;
/// Offset of `FileName` (UTF-16, not NUL-terminated).
pub const FILE_NAME: usize = 68;

/// The names and attributes in one buffer of `FILE_FULL_DIR_INFO` records, without `.`
/// and `..`. `None` if the buffer is malformed (an entry or name runs past the end, or an offset
/// does not advance). `NextEntryOffset = 0` ends the chain.
#[must_use]
pub fn parse_entries(buf: &[u8]) -> Option<Vec<(Vec<u16>, u32)>> {
    let mut out = Vec::new();
    let mut entry = buf;
    loop {
        let mut cursor = LeCursor::new(entry);
        let next = usize::try_from(cursor.u32()?).ok()?;
        cursor.take(FILE_ATTRIBUTES - size_of::<u32>())?;
        let attributes = cursor.u32()?;
        let len = usize::try_from(cursor.u32()?).ok()?;
        cursor.take(FILE_NAME - FILE_NAME_LENGTH - size_of::<u32>())?;
        let name = cursor.wide(len)?;
        let dot = u16::from(b'.');
        if name != [dot] && name != [dot, dot] {
            out.push((name, attributes));
        }
        if next == 0 {
            return Some(out);
        }
        entry = cursor.next_record(next)?;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The names alone, for the tests about the chain.
    pub(crate) fn parse_names(buf: &[u8]) -> Option<Vec<Vec<u16>>> {
        parse_entries(buf).map(|v| v.into_iter().map(|(n, _)| n).collect())
    }

    fn entry(name: &str, last: bool) -> Vec<u8> {
        let name: Vec<u16> = name.encode_utf16().collect();
        let len = name.len() * 2;
        // Entries are 8-byte aligned in real buffers.
        let size = (FILE_NAME + len).div_ceil(8) * 8;
        let mut e = vec![0u8; size];
        let next = if last {
            0
        } else {
            u32::try_from(size).expect("test entry fits u32")
        };
        e[NEXT_ENTRY_OFFSET..4].copy_from_slice(&next.to_le_bytes());
        let len = u32::try_from(len).expect("test name fits u32");
        e[FILE_NAME_LENGTH..FILE_NAME_LENGTH + 4].copy_from_slice(&len.to_le_bytes());
        for (i, c) in name.iter().enumerate() {
            e[FILE_NAME + 2 * i..FILE_NAME + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        e
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn chain_without_dots() {
        let mut buf = entry(".", false);
        buf.extend(entry("..", false));
        buf.extend(entry("a.txt", false));
        buf.extend(entry("Ünïcode name", true));
        assert_eq!(parse_names(&buf), Some(vec![w("a.txt"), w("Ünïcode name")]));
    }

    #[test]
    fn attributes() {
        let mut buf = entry("a", false);
        buf[FILE_ATTRIBUTES..FILE_ATTRIBUTES + 4].copy_from_slice(&0x0004_0010u32.to_le_bytes());
        buf.extend(entry("b", true));
        assert_eq!(
            parse_entries(&buf),
            Some(vec![(w("a"), 0x0004_0010), (w("b"), 0)])
        );
    }

    #[test]
    fn malformed() {
        let mut e = entry("abc", true);
        e.truncate(FILE_NAME + 2);
        assert_eq!(parse_names(&e), None, "name past the end");
        let mut e = entry("abc", false);
        e[0..4].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(parse_names(&e), None, "next inside the entry");
        assert_eq!(parse_names(&[0u8; 10]), None);
        let e = entry("abc", false);
        assert_eq!(parse_names(&e), None, "chain runs past the end");
    }
}
