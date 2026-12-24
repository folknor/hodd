//! Per-OS file system calls used by the walker: enumerate, stat (no follow), open (no
//! follow, identity-checked). The supervisor also uses this layer to read root casing
//! and check root identities on the live filesystem before resolving shadow paths.
//!
//! Traversal is handle-relative where the OS allows it: a [`Dir`] is an opened directory, and children are stat'ed and opened relative
//! to it (`*_at`), never through a path that could have been swapped for a junction since
//! the parent was validated. Path-based calls are used for roots and where the resolver
//! moves to another volume (a crossed mount in a shadow copy); a path-opened directory is
//! still checked against the file id its stat saw, where there was a stat.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

#[cfg(not(windows))]
use hodd_repo::repofile::NodeType;

use crate::attributes::{ExtendedAttributes, MetadataNote, Unread};
use crate::winattrs::WindowsAttributes;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::{
    Dir, entry_name, identity_chain, open, open_at, open_dir, open_dir_at, path_identity, read_dir,
    stat, stat_at, stream_notes,
};

#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
pub use self::unix::{
    Dir, identity_chain, open, open_at, open_dir, open_dir_at, read_dir, stat, stat_at,
    stream_notes,
};

/// Per-walk state of the security-descriptor privilege fallback (restic's
/// `lowerPrivileges`). Shared by every stat of one walk and of no other, so one walk's
/// privilege failure does not lower another's reads.
#[derive(Debug, Default)]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used only by the Windows stat")
)]
pub struct SdPolicy {
    /// SACL access failed with a privilege error: SDs are read without the SACL from
    /// then on.
    low: AtomicBool,
    /// The walk switched to SACL-less reads and the caller has not taken that yet. Kept
    /// here rather than on the stat result, so a stat that fails after the switch, or an
    /// entry dropped after it, cannot lose the one warning.
    unreported: AtomicBool,
}

impl SdPolicy {
    /// Whether the walk switched to SACL-less reads since the last call. True at most
    /// once per walk.
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "used only by the Windows walk")
    )]
    pub fn take_sacl_dropped(&self) -> bool {
        self.unreported.swap(false, Ordering::Relaxed)
    }
}

/// Identity of a file: volume serial / device and file id / inode.
///
/// On Windows the id is the 128-bit `FILE_ID_INFO` one: ReFS ids do not fit the 64-bit
/// `nFileIndex` (it returns the same all-ones value for every id it cannot map), so that
/// index is no identity there. Only filesystems with no 128-bit id (FAT, exFAT) give a
/// [`IdScheme::Legacy`] index, which Microsoft documents as best effort. Ids of different
/// schemes never compare equal, so a mixed comparison fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub volume: u64,
    pub index: u128,
    pub scheme: IdScheme,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdScheme {
    /// Unix `st_dev`/`st_ino`, or Windows `FILE_ID_INFO`.
    Full,
    /// Windows `BY_HANDLE_FILE_INFORMATION` serial and index, on FAT and exFAT only.
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "built only by the Windows stat")
    )]
    Legacy,
}

impl FileId {
    /// The 64-bit `inode` recorded in the node, which hodd-repo's parent matching compares
    /// (zero there is a wildcard). An id that fits 64 bits (every NTFS id, Unix inodes) is
    /// recorded as is; a wider one (ReFS, whose low half is the parent directory's index and
    /// so shared by siblings) is folded over both halves and kept nonzero.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the two halves of a u128 are taken on purpose"
    )]
    pub fn inode(&self) -> u64 {
        let (hi, lo) = ((self.index >> 64) as u64, self.index as u64);
        if hi == 0 {
            return lo;
        }
        // splitmix64's finaliser over the halves: deterministic across runs and hosts.
        let mut x = hi.rotate_left(32) ^ lo;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x.max(1)
    }
}

fn append_resolved_ancestors(
    chain: &mut Vec<FileId>,
    resolved: &Path,
    identity: impl Fn(&Path) -> io::Result<FileId>,
) -> io::Result<()> {
    if chain.first() != Some(&identity(resolved)?) {
        return Err(io::Error::other("root changed identity during alias check"));
    }
    for parent in resolved.ancestors().skip(1).take_while(|p| p.has_root()) {
        chain.push(identity(parent)?);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum IdentityChanged {
    #[error("file changed identity between enumeration and open")]
    File,
    #[error("directory changed identity between stat and open")]
    Directory,
}

fn verify(
    expect: FileId,
    got: FileId,
    kind_matches: bool,
    mismatch: IdentityChanged,
) -> io::Result<()> {
    if expect == got && kind_matches {
        Ok(())
    } else {
        Err(io::Error::other(mismatch))
    }
}

/// What the walker does with an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    /// A file whose content is read through a data-transparent filter (Data
    /// Deduplication, WOF). The tag must still be on the handle that is read.
    #[cfg(any(windows, test))]
    FilterFile(u32),
    Dir,
    /// A directory recorded with no children and never listed, and why.
    #[cfg(any(windows, test))]
    OpaqueDir(Unread),
    /// A symbolic link.
    Symlink(PathBuf),
    /// A Windows junction or mount folder. The resolver decides whether to cross it, unless
    /// `recall` is set: a recall attribute vetoes crossing, and it is recorded as a link.
    #[cfg(any(windows, test))]
    MountPoint {
        target: PathBuf,
        is_volume_mount: bool,
        recall: bool,
    },
    /// A file recorded with empty content, never opened, and why.
    MetadataOnly(Unread),
    /// Unix special files (only seen in Linux runs).
    #[cfg(not(windows))]
    Special(NodeType),
}

#[derive(Debug, Clone)]
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub id: FileId,
    /// Go `os.FileMode` encoding (see [`crate::mode`]).
    pub mode: u32,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub links: u64,
    /// Restic's Windows generic attributes (empty on Unix). Like the two fields below, empty
    /// where an entry is opened only to check its identity.
    pub win: WindowsAttributes,
    /// Linux extended attributes or Windows EAs.
    pub xattrs: ExtendedAttributes,
    /// Problems met while collecting the metadata.
    pub notes: Vec<MetadataNote>,
}

#[cfg(any(windows, test))]
impl Stat {
    /// Metadata for a mount recorded as an empty directory.
    pub fn blocked_mount(mut self) -> Self {
        self.kind = Kind::Dir;
        self.mode = crate::mode::windows_mode(crate::mode::ModeKind::Dir, 0);
        if let Some(attrs) = &mut self.win.file_attributes {
            *attrs &= !crate::reparse::PROVIDER_STATE;
        }
        self
    }
}

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub name: OsString,
    /// The enumeration reported `FILE_ATTRIBUTE_RECALL_ON_OPEN` (always false on Unix). A
    /// veto hint for the entry's stat: it can stop a read, never allow one.
    pub recall_on_open: bool,
}

#[cfg(test)]
mod tests {
    use super::{FileId, IdScheme};

    fn id(index: u128, scheme: IdScheme) -> FileId {
        FileId {
            volume: 7,
            index,
            scheme,
        }
    }

    #[test]
    fn ids_of_different_schemes_never_match() {
        assert_ne!(id(5, IdScheme::Full), id(5, IdScheme::Legacy));
    }

    #[test]
    fn inode_keeps_ids_that_fit_and_folds_wide_ones() {
        assert_eq!(id(0x1234, IdScheme::Full).inode(), 0x1234);
        // ReFS siblings share the low half (the parent's index); their inodes must differ.
        let a = id((1u128 << 64) | 9, IdScheme::Full).inode();
        let b = id((2u128 << 64) | 9, IdScheme::Full).inode();
        assert_ne!(a, b);
        assert_ne!(a, 9);
        assert_ne!(a, 0);
        assert_eq!(a, id((1u128 << 64) | 9, IdScheme::Full).inode());
    }
}
