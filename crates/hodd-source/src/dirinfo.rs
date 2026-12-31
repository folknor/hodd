//! Parsing of `FILE_FULL_DIR_INFO` buffers, as returned by
//! `GetFileInformationByHandleEx(FileFullDirectoryInfo)` when a directory is enumerated
//! through its handle (see the Windows implementation in `sys::windows`). Tested on
//! Linux; the Windows side checks the offsets against windows-sys's struct at compile time.

use std::mem::size_of;

use hodd_vss::path::{ShadowPath, classify_shadow_path, is_drive};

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

/// Splits a read path into the directory that lists it and its name there. `None` for the root
/// of a volume, live or shadow, which no directory lists.
///
/// The directory keeps its trailing separator: without it, a shadow device's path names the
/// device and not its root directory, and `C:` is no absolute path. [`std::path::Path::parent`]
/// drops it, and also gives a parent to a shadow device's root.
#[must_use]
pub fn listed_in(path: &[u16]) -> Option<(&[u16], &[u16])> {
    const BACKSLASH: u16 = b'\\' as u16;
    match classify_shadow_path(path) {
        ShadowPath::Malformed => return None,
        ShadowPath::Shadow { device_len } if device_len == path.len() => return None,
        ShadowPath::Shadow { .. } | ShadowPath::Live => {}
    }
    let path = path.strip_suffix(&[BACKSLASH]).unwrap_or(path);
    let name_start = path.iter().rposition(|&c| c == BACKSLASH)? + 1;
    let (dir, name) = path.split_at(name_start);
    (!name.is_empty() && !is_drive(name)).then_some((dir, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names alone, for the tests about the chain.
    fn parse_names(buf: &[u8]) -> Option<Vec<Vec<u16>>> {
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
    fn a_path_is_split_into_its_directory_and_its_name() {
        use hodd_vss::path::{SHADOW_DEVICE_NAMESPACE, verbatim_disk_path};

        fn split(path: &[u16]) -> Option<(Vec<u16>, Vec<u16>)> {
            listed_in(path).map(|(dir, name)| (dir.to_vec(), name.to_vec()))
        }
        for (path, expected) in [
            (r"C:\Shares", Some((r"C:\", "Shares"))),
            (r"C:\a\b", Some((r"C:\a\", "b"))),
            (r"C:\a\b\", Some((r"C:\a\", "b"))),
            (r"C:\", None),
        ] {
            let plain = expected.map(|(dir, name)| (w(dir), w(name)));
            assert_eq!(split(&w(path)), plain, "{path}");
            let verbatim = |path| verbatim_disk_path(&w(path)).expect("a disk path");
            let expected = expected.map(|(dir, name)| (verbatim(dir), w(name)));
            assert_eq!(split(&verbatim(path)), expected, "verbatim {path}");
        }
        assert_eq!(split(&w("C:")), None);

        // The root of a shadow device has no name, with or without its separator.
        let device = format!("{SHADOW_DEVICE_NAMESPACE}HarddiskVolumeShadowCopy7");
        assert_eq!(split(&w(&device)), None);
        assert_eq!(split(&w(&format!(r"{device}\"))), None);
        for (rel, dir, name) in [("Shares", "", "Shares"), (r"a\b", r"a\", "b")] {
            assert_eq!(
                split(&w(&format!(r"{device}\{rel}"))),
                Some((w(&format!(r"{device}\{dir}")), w(name)))
            );
        }
        assert_eq!(split(&w(SHADOW_DEVICE_NAMESPACE)), None, "malformed");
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
    fn documented_directory_layout() {
        // FILE_FULL_DIR_INFO uses a 68-byte header, a counted UTF-16 name,
        // and 8-byte alignment between records.
        let mut bytes = [0; 146];
        bytes[0] = 0x48;
        bytes[56..62].copy_from_slice(&[0x10, 0, 4, 0, 2, 0]);
        bytes[68..72].copy_from_slice(&[b'A', 0, 0xcc, 0xcc]);
        bytes[128..134].copy_from_slice(&[0x20, 0, 0, 0, 6, 0]);
        bytes[140..].copy_from_slice(&[b'B', 0, 0x3d, 0xd8, 0x00, 0xde]);
        assert_eq!(
            parse_entries(&bytes),
            Some(vec![(w("A"), 0x0004_0010), (w("B\u{1f600}"), 0x20)])
        );
    }

    #[test]
    fn directory_bounds_hold_across_name_lengths() {
        for len in 1..=128 {
            let name = "x".repeat(len);
            let end = FILE_NAME + len * 2;
            let last = entry(&name, true);
            assert_eq!(parse_names(&last), Some(vec![w(&name)]));
            for prefix in 0..end {
                assert!(parse_names(&last[..prefix]).is_none());
            }

            let mut chain = entry(&name, false);
            chain.extend(last);
            assert_eq!(parse_names(&chain), Some(vec![w(&name), w(&name)]));
            let overlap = u32::try_from(end - 1).expect("test record fits u32");
            chain[..4].copy_from_slice(&overlap.to_le_bytes());
            assert!(parse_names(&chain).is_none());
        }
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
