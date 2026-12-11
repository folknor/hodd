//! Reparse point classification and `REPARSE_DATA_BUFFER` parsing (docs/design.md §2
//! "Reparse points"). Pure code, tested on Linux.

use crate::le_cursor::LeCursor;

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `IO_REPARSE_TAG_CLOUD` .. `IO_REPARSE_TAG_CLOUD_F`: `0x9000_x01A`.
const CLOUD_MASK: u32 = 0xFFFF_0FFF;
const CLOUD_BASE: u32 = 0x9000_001A;

#[cfg(windows)]
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Storage::FileSystem as fs;
    use windows_sys::Win32::System::SystemServices as sys;

    assert!(IO_REPARSE_TAG_MOUNT_POINT == sys::IO_REPARSE_TAG_MOUNT_POINT);
    assert!(IO_REPARSE_TAG_SYMLINK == sys::IO_REPARSE_TAG_SYMLINK);
    assert!(CLOUD_MASK == !sys::IO_REPARSE_TAG_CLOUD_MASK);
    assert!(CLOUD_BASE == sys::IO_REPARSE_TAG_CLOUD);
    assert!(FILE_ATTRIBUTE_DIRECTORY == fs::FILE_ATTRIBUTE_DIRECTORY);
    assert!(FILE_ATTRIBUTE_REPARSE_POINT == fs::FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(FILE_ATTRIBUTE_RECALL_ON_OPEN == fs::FILE_ATTRIBUTE_RECALL_ON_OPEN);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
};

/// How the walker treats an entry, from its attributes and reparse tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseClass {
    /// No reparse point (and no cloud recall attribute).
    None,
    /// `IO_REPARSE_TAG_SYMLINK`: record as a symlink.
    Symlink,
    /// `IO_REPARSE_TAG_MOUNT_POINT`: junction or mount folder. M1 (live) records every one as
    /// a symlink to its target; M2 lets hodd-vss's resolver cross verified mount folders.
    MountPoint,
    /// Cloud placeholder: metadata only, content never opened (no hydration).
    Placeholder,
    /// Any other tag: metadata only, with a warning.
    Other(u32),
}

#[must_use]
pub fn classify(attributes: u32, tag: Option<u32>) -> ReparseClass {
    let recall =
        attributes & (FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return if recall != 0 {
            ReparseClass::Placeholder
        } else {
            ReparseClass::None
        };
    }
    match tag {
        Some(IO_REPARSE_TAG_SYMLINK) => ReparseClass::Symlink,
        Some(IO_REPARSE_TAG_MOUNT_POINT) => ReparseClass::MountPoint,
        Some(t) if t & CLOUD_MASK == CLOUD_BASE => ReparseClass::Placeholder,
        _ if recall != 0 => ReparseClass::Placeholder,
        Some(t) => ReparseClass::Other(t),
        None => ReparseClass::Other(0),
    }
}

/// Parses the target from a symlink or mount point returned by `FSCTL_GET_REPARSE_POINT`.
/// Uses the print name if present, otherwise the substitute name with a leading
/// `\??\` removed.
#[must_use]
pub fn parse_link(buf: &[u8]) -> Option<Vec<u16>> {
    let mut header = LeCursor::new(buf);
    let tag = header.u32()?;
    let len = usize::from(header.u16()?);
    header.take(2)?; // Reserved.
    let payload = header.take(len)?;
    let mut link = LeCursor::new(payload);
    let sub_off = usize::from(link.u16()?);
    let sub_len = usize::from(link.u16()?);
    let print_off = usize::from(link.u16()?);
    let print_len = usize::from(link.u16()?);
    let path = match tag {
        IO_REPARSE_TAG_SYMLINK => payload.get(12..)?,
        IO_REPARSE_TAG_MOUNT_POINT => payload.get(8..)?,
        _ => return None,
    };
    let print = LeCursor::new(path.get(print_off..)?).wide(print_len)?;
    if !print.is_empty() {
        return Some(print);
    }
    let sub = LeCursor::new(path.get(sub_off..)?).wide(sub_len)?;
    let prefix = [
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ];
    match sub.strip_prefix(&prefix) {
        Some(target) => Some(target.to_vec()),
        None => Some(sub),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(tag: u32, sub: &str, print: &str, flags: Option<u32>) -> Vec<u8> {
        let sub: Vec<u16> = sub.encode_utf16().collect();
        let print: Vec<u16> = print.encode_utf16().collect();
        let mut path = Vec::new();
        for c in sub.iter().chain(print.iter()) {
            path.extend_from_slice(&c.to_le_bytes());
        }
        let mut b = Vec::new();
        b.extend_from_slice(&tag.to_le_bytes());
        let header_len = if flags.is_some() { 12 } else { 8 };
        let data_len = u16::try_from(header_len + path.len()).unwrap();
        b.extend_from_slice(&data_len.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        let sl = u16::try_from(sub.len() * 2).unwrap();
        let pl = u16::try_from(print.len() * 2).unwrap();
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&sl.to_le_bytes());
        b.extend_from_slice(&sl.to_le_bytes());
        b.extend_from_slice(&pl.to_le_bytes());
        if let Some(f) = flags {
            b.extend_from_slice(&f.to_le_bytes());
        }
        b.extend_from_slice(&path);
        b
    }

    fn s(w: &[u16]) -> String {
        String::from_utf16(w).unwrap()
    }

    #[test]
    fn symlink_print_name() {
        let b = buf(
            IO_REPARSE_TAG_SYMLINK,
            r"\??\C:\target",
            r"C:\target",
            Some(0),
        );
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t), r"C:\target");
    }

    #[test]
    fn relative_symlink() {
        let b = buf(IO_REPARSE_TAG_SYMLINK, r"..\x", r"..\x", Some(1));
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t), r"..\x");
    }

    #[test]
    fn junction_without_print_name() {
        let b = buf(IO_REPARSE_TAG_MOUNT_POINT, r"\??\D:\data", "", None);
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t), r"D:\data");
    }

    #[test]
    fn truncated_is_none() {
        let b = buf(
            IO_REPARSE_TAG_SYMLINK,
            r"\??\C:\target",
            r"C:\target",
            Some(0),
        );
        assert!(parse_link(&b[..b.len() - 3]).is_none());
        assert!(parse_link(&[1, 2]).is_none());
    }

    #[test]
    fn classes() {
        assert_eq!(classify(0x20, None), ReparseClass::None);
        assert_eq!(
            classify(0x400, Some(IO_REPARSE_TAG_SYMLINK)),
            ReparseClass::Symlink
        );
        assert_eq!(
            classify(0x410, Some(IO_REPARSE_TAG_MOUNT_POINT)),
            ReparseClass::MountPoint
        );
        assert_eq!(
            classify(0x400, Some(0x9000_601A)),
            ReparseClass::Placeholder
        );
        assert_eq!(classify(0x0040_0000, None), ReparseClass::Placeholder);
        assert_eq!(
            classify(0x400, Some(0x8000_0013)),
            ReparseClass::Other(0x8000_0013)
        );
    }
}
