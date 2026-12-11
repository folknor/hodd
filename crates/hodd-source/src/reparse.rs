//! Reparse point classification and `REPARSE_DATA_BUFFER` parsing (docs/design.md §2
//! "Reparse points"). Pure code, tested on Linux.

use hodd_vss::path::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK, parse_reparse_link};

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

#[derive(Debug, PartialEq, Eq)]
pub struct Link {
    pub target: Vec<u16>,
    pub is_volume_mount: bool,
}

/// Parses the target from a symlink or mount point returned by `FSCTL_GET_REPARSE_POINT`.
/// Uses the print name if present, otherwise the substitute name with a leading
/// `\??\` removed.
#[must_use]
pub fn parse_link(buf: &[u8]) -> Option<Link> {
    let link = parse_reparse_link(buf)?;
    let is_volume_mount = link.symlink_flags.is_none() && is_volume_root(&link.substitute_name);
    let sub = link.substitute_name;
    let prefix = [
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ];
    let target = if link.print_name.is_empty() {
        match sub.strip_prefix(&prefix) {
            Some(target) => target.to_vec(),
            None => sub,
        }
    } else {
        link.print_name
    };
    Some(Link {
        target,
        is_volume_mount,
    })
}

fn is_volume_root(substitute: &[u16]) -> bool {
    const PREFIX: &str = r"\??\Volume{";
    let Ok(name) = String::from_utf16(substitute) else {
        return false;
    };
    let Some((prefix, rest)) = name.split_at_checked(PREFIX.len()) else {
        return false;
    };
    let Some((guid, suffix)) = rest.as_bytes().split_at_checked(36) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(PREFIX)
        && matches!(suffix, b"}" | b"}\\")
        && guid.iter().enumerate().all(|(i, &c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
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
        assert_eq!(s(&t.target), r"C:\target");
        assert!(!t.is_volume_mount);
    }

    #[test]
    fn relative_symlink() {
        let b = buf(IO_REPARSE_TAG_SYMLINK, r"..\x", r"..\x", Some(1));
        assert_eq!(parse_reparse_link(&b).unwrap().symlink_flags, Some(1));
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t.target), r"..\x");
    }

    #[test]
    fn junction_without_print_name() {
        let b = buf(IO_REPARSE_TAG_MOUNT_POINT, r"\??\D:\data", "", None);
        let t = parse_link(&b).unwrap();
        assert_eq!(s(&t.target), r"D:\data");
        assert!(!t.is_volume_mount);
    }

    #[test]
    fn volume_mount_uses_the_substitute_name() {
        let root = r"\??\vOlUmE{01234567-89ab-CDEF-0123-456789abcdef}";
        for (tag, substitute, flags, expected) in [
            (IO_REPARSE_TAG_MOUNT_POINT, format!(r"{root}\"), None, true),
            (IO_REPARSE_TAG_MOUNT_POINT, root.to_owned(), None, true),
            (
                IO_REPARSE_TAG_MOUNT_POINT,
                format!(r"{root}\data"),
                None,
                false,
            ),
            (
                IO_REPARSE_TAG_MOUNT_POINT,
                root.replace("89ab", "89az"),
                None,
                false,
            ),
            (IO_REPARSE_TAG_SYMLINK, format!(r"{root}\"), Some(0), false),
        ] {
            let link = parse_link(&buf(tag, &substitute, r"D:\display", flags)).unwrap();
            assert_eq!(link.is_volume_mount, expected, "{substitute}");
            assert_eq!(s(&link.target), r"D:\display");
        }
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
