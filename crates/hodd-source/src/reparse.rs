//! Reparse point classification and `REPARSE_DATA_BUFFER` parsing (docs/design.md §2
//! "Reparse points"). Pure code, tested on Linux.

pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `IO_REPARSE_TAG_CLOUD` .. `IO_REPARSE_TAG_CLOUD_F`: `0x9000_x01A`.
const CLOUD_MASK: u32 = 0xFFFF_0FFF;
const CLOUD_BASE: u32 = 0x9000_001A;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// `SYMLINK_FLAG_RELATIVE`.
const SYMLINK_FLAG_RELATIVE: u32 = 1;

#[cfg(windows)]
const _: () = {
    use windows_sys::Wdk::Storage::FileSystem as wdk;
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
    assert!(SYMLINK_FLAG_RELATIVE == wdk::SYMLINK_FLAG_RELATIVE);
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

/// A parsed link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget {
    pub tag: u32,
    /// UTF-16 target: the print name if present, else the substitute name with a leading
    /// `\??\` removed.
    pub target: Vec<u16>,
    pub relative: bool,
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn wide(b: &[u8], start: usize, off: usize, len: usize) -> Option<Vec<u16>> {
    let s = b.get(start + off..start + off + len)?;
    if len % 2 != 0 {
        return None;
    }
    let (pairs, _) = s.as_chunks::<2>();
    Some(pairs.iter().map(|c| u16::from_le_bytes(*c)).collect())
}

/// Parses the output of `FSCTL_GET_REPARSE_POINT` for symlinks and mount points.
#[must_use]
pub fn parse_link(buf: &[u8]) -> Option<LinkTarget> {
    let tag = u32_at(buf, 0)?;
    // ReparseTag u32, ReparseDataLength u16, Reserved u16, then the tag-specific header.
    let sub_off = usize::from(u16_at(buf, 8)?);
    let sub_len = usize::from(u16_at(buf, 10)?);
    let print_off = usize::from(u16_at(buf, 12)?);
    let print_len = usize::from(u16_at(buf, 14)?);
    let (path_start, relative) = match tag {
        IO_REPARSE_TAG_SYMLINK => (20, u32_at(buf, 16)? & SYMLINK_FLAG_RELATIVE != 0),
        IO_REPARSE_TAG_MOUNT_POINT => (16, false),
        _ => return None,
    };
    let print = wide(buf, path_start, print_off, print_len)?;
    let target = if print.is_empty() {
        let sub = wide(buf, path_start, sub_off, sub_len)?;
        let prefix: Vec<u16> = r"\??\".encode_utf16().collect();
        sub.strip_prefix(prefix.as_slice())
            .map_or(sub.clone(), <[u16]>::to_vec)
    } else {
        print
    };
    Some(LinkTarget {
        tag,
        target,
        relative,
    })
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
        b.extend_from_slice(&0u16.to_le_bytes());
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
        assert_eq!(s(&t.target), r"C:\target");
        assert!(!t.relative);
    }

    #[test]
    fn relative_symlink() {
        let b = buf(IO_REPARSE_TAG_SYMLINK, r"..\x", r"..\x", Some(1));
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t.target), r"..\x");
        assert!(t.relative);
    }

    #[test]
    fn junction_without_print_name() {
        let b = buf(IO_REPARSE_TAG_MOUNT_POINT, r"\??\D:\data", "", None);
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t.target), r"D:\data");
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
