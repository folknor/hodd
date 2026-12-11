//! Parsing of `FILE_FULL_DIR_INFO` buffers, as returned by
//! `GetFileInformationByHandleEx(FileFullDirectoryInfo)` when a directory is enumerated
//! through its handle (handle-relative traversal, design §2). Portable so it is tested on
//! Linux; the Windows side checks the offsets against windows-sys's struct at compile time.

/// Offset of `NextEntryOffset` (u32).
pub const NEXT_ENTRY_OFFSET: usize = 0;
/// Offset of `FileAttributes` (u32).
pub const FILE_ATTRIBUTES: usize = 56;
/// Offset of `FileNameLength` (u32, bytes).
pub const FILE_NAME_LENGTH: usize = 60;
/// Offset of `EaSize` (u32; the reparse tag when the entry is a reparse point).
pub const EA_SIZE: usize = 64;
/// Offset of `FileName` (UTF-16, not NUL-terminated).
pub const FILE_NAME: usize = 68;

fn u32_at(buf: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(o..o + 4)?.try_into().ok()?))
}

/// The names in one buffer of `FILE_FULL_DIR_INFO` records, without `.` and `..`.
/// `None` if the buffer is malformed (an entry or name runs past the end, or an offset
/// does not advance). `NextEntryOffset = 0` ends the chain.
#[must_use]
pub fn parse_names(buf: &[u8]) -> Option<Vec<Vec<u16>>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        let entry = buf.get(at..)?;
        let next = usize::try_from(u32_at(entry, NEXT_ENTRY_OFFSET)?).ok()?;
        let len = usize::try_from(u32_at(entry, FILE_NAME_LENGTH)?).ok()?;
        let bytes = entry.get(FILE_NAME..FILE_NAME.checked_add(len)?)?;
        if len % 2 != 0 || (next != 0 && next < FILE_NAME + len) {
            return None;
        }
        let (pairs, _) = bytes.as_chunks::<2>();
        let name: Vec<u16> = pairs.iter().map(|&c| u16::from_le_bytes(c)).collect();
        let dot = u16::from(b'.');
        if name != [dot] && name != [dot, dot] {
            out.push(name);
        }
        if next == 0 {
            return Some(out);
        }
        at = at.checked_add(next)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, last: bool) -> Vec<u8> {
        let name: Vec<u16> = name.encode_utf16().collect();
        let len = name.len() * 2;
        // Entries are 8-byte aligned in real buffers.
        let size = (FILE_NAME + len).div_ceil(8) * 8;
        let mut e = vec![0u8; size];
        let next = if last { 0 } else { size as u32 };
        e[NEXT_ENTRY_OFFSET..4].copy_from_slice(&next.to_le_bytes());
        e[FILE_NAME_LENGTH..FILE_NAME_LENGTH + 4].copy_from_slice(&(len as u32).to_le_bytes());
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
