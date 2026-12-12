//! Reparse point classification and `REPARSE_DATA_BUFFER` parsing (docs/design.md §2
//! "Reparse points"). Pure code, tested on Linux.

use hodd_vss::path::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK, parse_reparse_link};

/// `IO_REPARSE_TAG_CLOUD` .. `IO_REPARSE_TAG_CLOUD_F`: `0x9000_x01A`.
const CLOUD_MASK: u32 = 0xFFFF_0FFF;
const CLOUD_BASE: u32 = 0x9000_001A;

/// Data Deduplication: the filter serves the file's logical bytes on a normal open.
pub const IO_REPARSE_TAG_DEDUP: u32 = 0x8000_0013;
/// Windows Overlay Filter (CompactOS, WIM backing): logical bytes on a normal open.
pub const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
/// Windows documents it as reported by directory enumeration only. On a handle query the
/// same bit is `FILE_ATTRIBUTE_EA` (the entry has extended attributes), so it is never read
/// from a handle: the enumeration hint carries it ([`classify`]'s `recall_on_open`).
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
pub const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

const RECALL: u32 = FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// Attributes that describe the source's reparse or storage-provider state rather than the
/// object hodd records. Dropped from the recorded attributes of an entry recorded as a plain
/// file or directory, because stock restic hands the recorded mask to `SetFileAttributes`
/// on restore, where the restored object has no reparse payload and no provider.
pub const PROVIDER_STATE: u32 = FILE_ATTRIBUTE_REPARSE_POINT
    | FILE_ATTRIBUTE_OFFLINE
    | RECALL
    | FILE_ATTRIBUTE_PINNED
    | FILE_ATTRIBUTE_UNPINNED;

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Storage::FileSystem as fs;
    use windows_sys::Win32::System::SystemServices as sys;

    assert!(IO_REPARSE_TAG_MOUNT_POINT == sys::IO_REPARSE_TAG_MOUNT_POINT);
    assert!(IO_REPARSE_TAG_SYMLINK == sys::IO_REPARSE_TAG_SYMLINK);
    assert!(IO_REPARSE_TAG_DEDUP == sys::IO_REPARSE_TAG_DEDUP);
    assert!(IO_REPARSE_TAG_WOF == sys::IO_REPARSE_TAG_WOF);
    assert!(CLOUD_MASK == !sys::IO_REPARSE_TAG_CLOUD_MASK);
    assert!(CLOUD_BASE == sys::IO_REPARSE_TAG_CLOUD);
    assert!(FILE_ATTRIBUTE_DIRECTORY == fs::FILE_ATTRIBUTE_DIRECTORY);
    assert!(FILE_ATTRIBUTE_REPARSE_POINT == fs::FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(FILE_ATTRIBUTE_OFFLINE == fs::FILE_ATTRIBUTE_OFFLINE);
    assert!(FILE_ATTRIBUTE_RECALL_ON_OPEN == fs::FILE_ATTRIBUTE_RECALL_ON_OPEN);
    assert!(FILE_ATTRIBUTE_PINNED == fs::FILE_ATTRIBUTE_PINNED);
    assert!(FILE_ATTRIBUTE_UNPINNED == fs::FILE_ATTRIBUTE_UNPINNED);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
};

/// How the walker treats an entry, from the attributes and reparse tag of its handle
/// (docs/design.md §2 "Reparse points"). The caller reads link targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryClass {
    /// No reparse point, no recall attribute: content read as is.
    File,
    /// A file under a data-transparent filter (Data Deduplication, WOF): its content is
    /// read through the filter, from a handle opened without `FILE_OPEN_REPARSE_POINT`,
    /// and the tag must still be this one on the handle that is read.
    FilterFile(u32),
    Dir,
    /// `IO_REPARSE_TAG_SYMLINK`: record as a symlink.
    Symlink,
    /// `IO_REPARSE_TAG_MOUNT_POINT`: junction or mount folder; the resolver decides, unless
    /// `recall` is set: a recall attribute vetoes crossing it, so it is recorded as a link.
    MountPoint {
        recall: bool,
    },
    /// A file recorded with empty content, never opened. The string says why.
    MetadataOnly(String),
    /// A directory recorded with no children, never listed: a cloud placeholder directory
    /// (listing it can make the provider populate the namespace) or a directory under an
    /// unknown tag. The string says why.
    OpaqueDir(String),
}

/// Recall attributes never admit anything: they only veto reads, descent and mount
/// crossing. A directory is never read through a filter tag.
///
/// `attributes` come from the entry's handle, where `0x40000` means `FILE_ATTRIBUTE_EA` and
/// is ignored. `recall_on_open` is the enumeration's `FILE_ATTRIBUTE_RECALL_ON_OPEN` for the
/// entry, where it has one (a child of a listed directory, or a path's parent entry).
#[must_use]
pub fn classify(attributes: u32, tag: Option<u32>, recall_on_open: bool) -> EntryClass {
    let attributes = attributes & !FILE_ATTRIBUTE_RECALL_ON_OPEN;
    let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let recall = recall_on_open || attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0;
    let unread = |why: String| {
        if is_dir {
            EntryClass::OpaqueDir(why)
        } else {
            EntryClass::MetadataOnly(why)
        }
    };
    let placeholder = || unread("cloud placeholder (not hydrated)".into());
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return match (recall, is_dir) {
            (true, _) => placeholder(),
            (false, true) => EntryClass::Dir,
            (false, false) => EntryClass::File,
        };
    }
    match tag {
        Some(IO_REPARSE_TAG_SYMLINK) => EntryClass::Symlink,
        Some(IO_REPARSE_TAG_MOUNT_POINT) => EntryClass::MountPoint { recall },
        Some(t) if t & CLOUD_MASK == CLOUD_BASE => placeholder(),
        _ if recall => placeholder(),
        Some(t @ (IO_REPARSE_TAG_DEDUP | IO_REPARSE_TAG_WOF)) if !is_dir => {
            EntryClass::FilterFile(t)
        }
        Some(t) => unread(format!("unsupported reparse tag {t:#010x}")),
        None => unread("unsupported reparse tag (none reported)".into()),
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
        let data_len = u16::try_from(header_len + path.len()).expect("test buffer fits u16");
        b.extend_from_slice(&data_len.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        let sl = u16::try_from(sub.len() * 2).expect("test name fits u16");
        let pl = u16::try_from(print.len() * 2).expect("test name fits u16");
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
        String::from_utf16(w).expect("valid UTF-16")
    }

    #[test]
    fn symlink_print_name() {
        let b = buf(
            IO_REPARSE_TAG_SYMLINK,
            r"\??\C:\target",
            r"C:\target",
            Some(0),
        );
        let t = parse_link(&b).expect("link parses");
        assert_eq!(s(&t.target), r"C:\target");
        assert!(!t.is_volume_mount);
    }

    #[test]
    fn relative_symlink() {
        let b = buf(IO_REPARSE_TAG_SYMLINK, r"..\x", r"..\x", Some(1));
        assert_eq!(
            parse_reparse_link(&b).expect("link parses").symlink_flags,
            Some(1)
        );
        let t = parse_link(&b).expect("link parses");
        assert_eq!(s(&t.target), r"..\x");
    }

    #[test]
    fn junction_without_print_name() {
        let b = buf(IO_REPARSE_TAG_MOUNT_POINT, r"\??\D:\data", "", None);
        let t = parse_link(&b).expect("link parses");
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
            let link =
                parse_link(&buf(tag, &substitute, r"D:\display", flags)).expect("link parses");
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
        const R: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        const D: u32 = FILE_ATTRIBUTE_DIRECTORY;
        const ROD: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        const ROO: u32 = FILE_ATTRIBUTE_RECALL_ON_OPEN;
        const CLOUD: u32 = 0x9000_601A;
        const HSM: u32 = 0xC000_0004;
        let file = || EntryClass::File;
        let meta = |why: &str| EntryClass::MetadataOnly(why.into());
        let opaque = |why: &str| EntryClass::OpaqueDir(why.into());
        let cloud = "cloud placeholder (not hydrated)";
        for (attributes, tag, expected) in [
            (0x20, None, file()),
            (D, None, EntryClass::Dir),
            (R, Some(IO_REPARSE_TAG_SYMLINK), EntryClass::Symlink),
            (R | D, Some(IO_REPARSE_TAG_SYMLINK), EntryClass::Symlink),
            (
                R | D,
                Some(IO_REPARSE_TAG_MOUNT_POINT),
                EntryClass::MountPoint { recall: false },
            ),
            (
                R | D | ROD,
                Some(IO_REPARSE_TAG_MOUNT_POINT),
                EntryClass::MountPoint { recall: true },
            ),
            // On a handle 0x40000 is FILE_ATTRIBUTE_EA, never a recall attribute.
            (ROO, None, file()),
            (D | ROO, None, EntryClass::Dir),
            (
                R | ROO,
                Some(IO_REPARSE_TAG_WOF),
                EntryClass::FilterFile(IO_REPARSE_TAG_WOF),
            ),
            // Data-transparent filters: read through the filter.
            (
                R,
                Some(IO_REPARSE_TAG_DEDUP),
                EntryClass::FilterFile(IO_REPARSE_TAG_DEDUP),
            ),
            (
                R | 0x200,
                Some(IO_REPARSE_TAG_WOF),
                EntryClass::FilterFile(IO_REPARSE_TAG_WOF),
            ),
            // ...but never with a recall attribute, and never a directory.
            (R | ROD, Some(IO_REPARSE_TAG_DEDUP), meta(cloud)),
            (
                R | D,
                Some(IO_REPARSE_TAG_DEDUP),
                opaque("unsupported reparse tag 0x80000013"),
            ),
            // Cloud placeholders: files and directories alike are not read.
            (R, Some(CLOUD), meta(cloud)),
            (R | D, Some(CLOUD), opaque(cloud)),
            (R | D | ROO, Some(CLOUD), opaque(cloud)),
            (ROD, None, meta(cloud)),
            (D | ROD, None, opaque(cloud)),
            // Unknown tags, recall or not.
            (R, Some(HSM), meta("unsupported reparse tag 0xc0000004")),
            (
                R | D,
                Some(HSM),
                opaque("unsupported reparse tag 0xc0000004"),
            ),
            (R | D | ROD, Some(HSM), opaque(cloud)),
            (R, None, meta("unsupported reparse tag (none reported)")),
        ] {
            assert_eq!(
                classify(attributes, tag, false),
                expected,
                "{attributes:#x} {tag:x?}"
            );
        }
        // The enumeration's RECALL_ON_OPEN vetoes whatever the handle says, and only vetoes.
        for (attributes, tag, expected) in [
            (0x20 | ROO, None, meta(cloud)),
            (D, None, opaque(cloud)),
            (R, Some(IO_REPARSE_TAG_DEDUP), meta(cloud)),
            (
                R | D,
                Some(IO_REPARSE_TAG_MOUNT_POINT),
                EntryClass::MountPoint { recall: true },
            ),
            (R, Some(IO_REPARSE_TAG_SYMLINK), EntryClass::Symlink),
            (R, Some(HSM), meta(cloud)),
        ] {
            assert_eq!(
                classify(attributes, tag, true),
                expected,
                "hint {attributes:#x} {tag:x?}"
            );
        }
    }

    #[test]
    fn provider_state_keeps_ordinary_attributes() {
        // Read-only, hidden, system, directory, archive, sparse, compressed, encrypted.
        let ordinary = 0x1 | 0x2 | 0x4 | 0x10 | 0x20 | 0x200 | 0x800 | 0x4000;
        assert_eq!(PROVIDER_STATE & ordinary, 0);
        assert_eq!(PROVIDER_STATE, 0x005C_1400);
    }
}
