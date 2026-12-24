//! Reparse point classification and `REPARSE_DATA_BUFFER` parsing. Pure code, tested on Linux.

use hodd_vss::path::{
    IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK, is_cloud_tag, is_nt_volume_root,
    parse_reparse_link, win32_link_target,
};

use crate::attributes::Unread;

/// `SYMLINK_FLAG_RELATIVE` ([MS-FSCC] 2.1.2.4): the substitute name is relative to the link.
const SYMLINK_FLAG_RELATIVE: u32 = 1;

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
/// object hodd records. Dropped where hodd records an ordinary file or directory in place of
/// something else ([`recorded_attributes`], and a crossed mount), because stock restic hands
/// the recorded mask to `SetFileAttributes` on restore, where the restored object has no
/// reparse payload and no provider.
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
    assert!(FILE_ATTRIBUTE_DIRECTORY == fs::FILE_ATTRIBUTE_DIRECTORY);
    assert!(FILE_ATTRIBUTE_REPARSE_POINT == fs::FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(FILE_ATTRIBUTE_OFFLINE == fs::FILE_ATTRIBUTE_OFFLINE);
    assert!(FILE_ATTRIBUTE_RECALL_ON_OPEN == fs::FILE_ATTRIBUTE_RECALL_ON_OPEN);
    assert!(FILE_ATTRIBUTE_PINNED == fs::FILE_ATTRIBUTE_PINNED);
    assert!(FILE_ATTRIBUTE_UNPINNED == fs::FILE_ATTRIBUTE_UNPINNED);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
};

/// How the walker treats an entry, from the reparse tag and attributes. The caller
/// combines handle attributes with enumeration's recall-on-open bit and reads link targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryClass {
    /// Content read as is, from a handle opened without following a reparse point: a file
    /// with no reparse point, or a cloud file whose data is all local. No recall attribute.
    File,
    /// A file under a data-transparent filter (Data Deduplication, WOF): its content is
    /// read through the filter, from a handle opened without `FILE_OPEN_REPARSE_POINT`,
    /// and the tag must still be this one on the handle that is read.
    FilterFile(u32),
    /// Listed and descended: no reparse point, or a cloud directory whose entries are all
    /// local. No recall attribute.
    Dir,
    /// `IO_REPARSE_TAG_SYMLINK`: record as a symlink.
    Symlink,
    /// `IO_REPARSE_TAG_MOUNT_POINT`: junction or mount folder. A mounted volume can be crossed,
    /// unless `recall` is set: a recall attribute vetoes that, so it is recorded as a link.
    MountPoint { recall: bool },
    /// A file recorded with empty content, never opened, and why.
    MetadataOnly(Unread),
    /// A directory recorded with no children, never listed: one with a recall attribute
    /// (listing it can make the provider populate the namespace) or a directory under an
    /// unknown tag, and why. Local entries below it are missed too.
    OpaqueDir(Unread),
}

impl std::fmt::Display for EntryClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File => f.write_str("file"),
            Self::FilterFile(tag) => write!(f, "filter-backed file (tag {tag:#010x})"),
            Self::Dir => f.write_str("directory"),
            Self::Symlink => f.write_str("symlink"),
            Self::MountPoint { recall: false } => f.write_str("junction or volume mount"),
            Self::MountPoint { recall: true } => {
                f.write_str("junction or volume mount with a recall attribute")
            }
            Self::MetadataOnly(reason) => write!(f, "metadata-only file ({reason})"),
            Self::OpaqueDir(reason) => write!(f, "opaque directory ({reason})"),
        }
    }
}

/// Recall attributes never admit anything: they only veto reads, descent and mount
/// crossing. A directory is never read through a filter tag.
///
/// A cloud tag says that a provider manages the entry, not that its data is elsewhere: a
/// downloaded or pinned file keeps the tag. Microsoft requires a placeholder filter to set
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, and lets it clear the bit only once all of the
/// data is local. So a cloud entry without a recall attribute is an ordinary file or
/// directory whose bytes are in its own stream, read from the no-follow handle. An open that
/// follows the tag would fail on a volume where the cloud filter is not attached. The pinned
/// and unpinned attributes state what the user wants kept, not what is there, and are not
/// consulted. Unproven until run on Windows.
///
/// `attributes` come from the entry's handle, where `0x40000` means `FILE_ATTRIBUTE_EA` and
/// is ignored. `recall_on_open` is the enumeration's `FILE_ATTRIBUTE_RECALL_ON_OPEN` for the
/// entry, where it has one (a child of a listed directory, or a path's parent entry).
///
/// `FILE_ATTRIBUTE_OFFLINE` alone vetoes nothing. Any program can set it on a file whose data
/// is local, and recording that file empty would leave its data out of the backup. Cloud
/// Files and tiering filters mark data that is elsewhere with a reparse point or a recall
/// attribute as well. If one marks it with this bit only, the backup reads the file through
/// that provider, which can fetch the data, use the network and push other data out of local
/// storage. Stock restic reads such files too.
#[must_use]
pub fn classify(attributes: u32, tag: Option<u32>, recall_on_open: bool) -> EntryClass {
    let attributes = attributes & !FILE_ATTRIBUTE_RECALL_ON_OPEN;
    let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let recall = recall_on_open || attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0;
    let unread = |why: Unread| {
        if is_dir {
            EntryClass::OpaqueDir(why)
        } else {
            EntryClass::MetadataOnly(why)
        }
    };
    let placeholder = || unread(Unread::CloudPlaceholder);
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
        _ if recall => placeholder(),
        Some(t) if is_cloud_tag(t) => {
            if is_dir {
                EntryClass::Dir
            } else {
                EntryClass::File
            }
        }
        Some(t @ (IO_REPARSE_TAG_DEDUP | IO_REPARSE_TAG_WOF)) if !is_dir => {
            EntryClass::FilterFile(t)
        }
        tag => unread(Unread::UnsupportedReparseTag { tag }),
    }
}

/// Whether a root in a shadow copy may be reached by name through this ancestor, given its
/// handle's attributes and tag. An untagged directory always passes. A tagged one passes only
/// where the walk itself would list it: a cloud directory without a recall attribute. Links
/// would lead out of the shadow.
///
/// Refusing a partly present cloud directory also keeps the root's stat from querying it for
/// the root's name, which can make the provider fetch entries. An untagged directory with a
/// recall attribute does pass, and is queried: Windows can hide the cloud tag from a process,
/// and refusing there would lose roots that can be read. An enumeration-only
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN` on the ancestor is not seen.
#[cfg_attr(
    not(any(windows, test)),
    allow(dead_code, reason = "called only by the Windows stat")
)]
#[must_use]
pub fn passable_ancestor(attributes: u32, tag: Option<u32>) -> bool {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    } else {
        classify(attributes, tag, false) == EntryClass::Dir
    }
}

/// The attributes to record for an entry of class `class` whose handle reports
/// `attributes`. What is recorded as an ordinary file or directory but is something else at
/// the source (filter-backed, not read, under a cloud tag) loses its [`PROVIDER_STATE`]. An
/// entry without a reparse point that is read keeps its bits, so restic tries to set such a
/// file's [`FILE_ATTRIBUTE_OFFLINE`] again. Links keep theirs.
#[cfg_attr(
    not(any(windows, test)),
    allow(dead_code, reason = "called only by the Windows stat")
)]
#[must_use]
pub fn recorded_attributes(attributes: u32, class: &EntryClass) -> u32 {
    let replaced = match class {
        EntryClass::FilterFile(_) | EntryClass::MetadataOnly(_) | EntryClass::OpaqueDir(_) => true,
        EntryClass::File | EntryClass::Dir => attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        EntryClass::Symlink | EntryClass::MountPoint { .. } => false,
    };
    if replaced {
        attributes & !PROVIDER_STATE
    } else {
        attributes
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Link {
    pub target: Vec<u16>,
    pub is_volume_mount: bool,
}

/// Parses the target from a symlink or mount point returned by `FSCTL_GET_REPARSE_POINT`.
///
/// The target is the substitute name, which Windows follows. The print name is display text
/// that can differ from it, so it is never used, not even where the substitute is empty.
/// An empty substitute, or one with a NUL (which no Win32 call can recreate), is `None`.
///
/// Restic's node has one target and no link kind, so a junction and a directory symlink to
/// the same place are recorded alike, and so are some malformed absolute and relative
/// symlinks. Extra generic attributes could tell them apart, but stock restic would then ask
/// for an upgrade on every restore, and it recreates both kinds as symlinks in any case.
#[must_use]
pub fn parse_link(buf: &[u8]) -> Option<Link> {
    let link = parse_reparse_link(buf)?;
    let sub = link.substitute_name;
    if sub.is_empty() || sub.contains(&0) {
        return None;
    }
    let is_volume_mount = link.symlink_flags.is_none() && is_nt_volume_root(&sub);
    let is_relative = link
        .symlink_flags
        .is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);
    let target = if is_relative {
        sub
    } else {
        win32_link_target(&sub)
    };
    Some(Link {
        target,
        is_volume_mount,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(tag: u32, sub: &str, print: &str, flags: Option<u32>) -> Vec<u8> {
        let sub: Vec<u16> = sub.encode_utf16().collect();
        let print: Vec<u16> = print.encode_utf16().collect();
        let mut path = Vec::new();
        for c in print.iter().chain(&[0]).chain(sub.iter()).chain(&[0]) {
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
        b.extend_from_slice(&(pl + 2).to_le_bytes());
        b.extend_from_slice(&sl.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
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
    fn documented_link_layouts() {
        // Hand-built REPARSE_DATA_BUFFER bytes using the documented Windows layout.
        // Names are NUL-terminated, with the print name first when it is nonempty.
        type Case = (
            &'static [u8],
            &'static str,
            &'static str,
            Option<u32>,
            &'static str,
            bool,
        );
        let cases: [Case; 4] = [
            (
                include_bytes!("../tests/fixtures/reparse_junction.bin"),
                r"\??\C:\Target",
                r"C:\Target",
                None,
                r"C:\Target",
                false,
            ),
            (
                include_bytes!("../tests/fixtures/reparse_absolute_symlink.bin"),
                r"\??\C:\Target\file",
                r"C:\Target\file",
                Some(0),
                r"C:\Target\file",
                false,
            ),
            (
                include_bytes!("../tests/fixtures/reparse_relative_symlink.bin"),
                r"..\file",
                r"..\file",
                Some(1),
                r"..\file",
                false,
            ),
            (
                include_bytes!("../tests/fixtures/reparse_volume_mount.bin"),
                r"\??\Volume{01234567-89ab-cdef-0123-456789abcdef}\",
                "",
                None,
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\",
                true,
            ),
        ];
        for (bytes, substitute, print, flags, target, is_volume_mount) in cases {
            let raw = parse_reparse_link(bytes).expect("link payload parses");
            assert_eq!(s(&raw.substitute_name), substitute);
            assert_eq!(s(&raw.print_name), print);
            assert_eq!(raw.symlink_flags, flags);
            let link = parse_link(bytes).expect("walker link parses");
            assert_eq!(s(&link.target), target);
            assert_eq!(link.is_volume_mount, is_volume_mount);
            for end in 0..bytes.len() {
                assert!(parse_link(&bytes[..end]).is_none(), "{substitute}: {end}");
            }
        }
    }

    #[test]
    fn link_bounds_hold_across_name_lengths() {
        for len in 1..=128 {
            let name = "x".repeat(len);
            let bytes = buf(IO_REPARSE_TAG_MOUNT_POINT, &name, "", None);
            let link = parse_link(&bytes).expect("link parses");
            assert_eq!(s(&link.target), name);
            assert!(!link.is_volume_mount);
            for end in 0..bytes.len() {
                assert!(parse_link(&bytes[..end]).is_none());
            }
        }
    }

    #[test]
    fn print_name_is_never_the_target() {
        for (tag, flags) in [
            (IO_REPARSE_TAG_SYMLINK, Some(0)),
            (IO_REPARSE_TAG_MOUNT_POINT, None),
        ] {
            let b = buf(tag, r"\??\C:\target", r"D:\display", flags);
            let t = parse_link(&b).expect("link parses");
            assert_eq!(s(&t.target), r"C:\target");
            assert!(!t.is_volume_mount);
            for unusable in ["", "C:\\a\0b"] {
                assert_eq!(parse_link(&buf(tag, unusable, r"D:\display", flags)), None);
            }
        }
        let relative = buf(IO_REPARSE_TAG_SYMLINK, r"..\x", r"D:\display", Some(1));
        let t = parse_link(&relative).expect("link parses");
        assert_eq!(s(&t.target), r"..\x");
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
            // Only the prefix changes, from the NT to the verbatim one.
            assert_eq!(s(&link.target), substitute.replacen("??", r"\?", 1));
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
        const OFF: u32 = FILE_ATTRIBUTE_OFFLINE;
        const ROO: u32 = FILE_ATTRIBUTE_RECALL_ON_OPEN;
        const PIN: u32 = FILE_ATTRIBUTE_PINNED;
        const UNPIN: u32 = FILE_ATTRIBUTE_UNPINNED;
        const CLOUD: u32 = 0x9000_601A;
        const HSM: u32 = 0xC000_0004;
        let file = || EntryClass::File;
        let meta = EntryClass::MetadataOnly;
        let opaque = EntryClass::OpaqueDir;
        let cloud = Unread::CloudPlaceholder;
        let unsupported = |tag| Unread::UnsupportedReparseTag { tag };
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
                opaque(unsupported(Some(IO_REPARSE_TAG_DEDUP))),
            ),
            // Cloud files and directories: the recall attribute decides, not the tag, the
            // pinned state or the offline attribute.
            (R, Some(CLOUD), file()),
            (R, Some(0x9000_001A), file()),
            (R | PIN, Some(CLOUD), file()),
            (R | UNPIN, Some(CLOUD), file()),
            (R | OFF, Some(CLOUD), file()),
            (R | D, Some(CLOUD), EntryClass::Dir),
            (R | D | PIN | ROO, Some(CLOUD), EntryClass::Dir),
            (R | ROD, Some(CLOUD), meta(cloud)),
            (R | OFF | UNPIN | ROD | 0x200, Some(CLOUD), meta(cloud)),
            (R | PIN | ROD, Some(CLOUD), meta(cloud)),
            (R | D | ROD, Some(CLOUD), opaque(cloud)),
            (ROD, None, meta(cloud)),
            (D | ROD, None, opaque(cloud)),
            // The offline attribute alone changes no class, and hides no veto.
            (OFF, None, file()),
            (D | OFF, None, EntryClass::Dir),
            (
                R | OFF,
                Some(IO_REPARSE_TAG_DEDUP),
                EntryClass::FilterFile(IO_REPARSE_TAG_DEDUP),
            ),
            (R | OFF | ROD, Some(IO_REPARSE_TAG_WOF), meta(cloud)),
            (OFF | ROD, None, meta(cloud)),
            (R | OFF, Some(HSM), meta(unsupported(Some(HSM)))),
            // Unknown tags, recall or not.
            (R, Some(HSM), meta(unsupported(Some(HSM)))),
            (R | D, Some(HSM), opaque(unsupported(Some(HSM)))),
            (R | D | ROD, Some(HSM), opaque(cloud)),
            (R, None, meta(unsupported(None))),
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
            (OFF, None, meta(cloud)),
            (R, Some(CLOUD), meta(cloud)),
            (R | D, Some(CLOUD), opaque(cloud)),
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
    fn shadow_ancestors_pass_unless_they_redirect_or_are_partly_present() {
        const R: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        const D: u32 = FILE_ATTRIBUTE_DIRECTORY;
        const ROD: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        const CLOUD: u32 = 0x9000_601A;
        for (attributes, tag, expected) in [
            (D, None, true),
            (D | ROD, None, true),
            (0x20, None, false),
            (R | D, Some(CLOUD), true),
            (R | D | FILE_ATTRIBUTE_PINNED, Some(CLOUD), true),
            (R | D | ROD, Some(CLOUD), false),
            (R, Some(CLOUD), false),
            (R | D, Some(IO_REPARSE_TAG_MOUNT_POINT), false),
            (R | D, Some(IO_REPARSE_TAG_SYMLINK), false),
            (R | D, Some(0x9000_001C), false),
            (R | D, None, false),
        ] {
            assert_eq!(
                passable_ancestor(attributes, tag),
                expected,
                "{attributes:#x} {tag:x?}"
            );
        }
    }

    #[test]
    fn provider_state_is_recorded_only_for_what_the_entry_is() {
        const D: u32 = FILE_ATTRIBUTE_DIRECTORY;
        const PLAIN: u32 = 0x21 | PROVIDER_STATE & !FILE_ATTRIBUTE_REPARSE_POINT;
        const TAGGED: u32 = 0x21 | PROVIDER_STATE;
        let cloud = Unread::CloudPlaceholder;
        for (attributes, class, expected) in [
            (PLAIN, EntryClass::File, PLAIN),
            (PLAIN | D, EntryClass::Dir, PLAIN | D),
            (TAGGED, EntryClass::File, 0x21),
            (TAGGED | D, EntryClass::Dir, 0x21 | D),
            (TAGGED, EntryClass::FilterFile(IO_REPARSE_TAG_WOF), 0x21),
            // A recall attribute alone makes an entry unread, with no reparse point.
            (PLAIN, EntryClass::MetadataOnly(cloud), 0x21),
            (PLAIN | D, EntryClass::OpaqueDir(cloud), 0x21 | D),
            (TAGGED, EntryClass::Symlink, TAGGED),
            (TAGGED, EntryClass::MountPoint { recall: false }, TAGGED),
        ] {
            assert_eq!(
                recorded_attributes(attributes, &class),
                expected,
                "{attributes:#x} {class}"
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
