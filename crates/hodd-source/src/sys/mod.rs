//! Per-OS file system calls used by the walker: enumerate, stat (no follow), open (no
//! follow, identity-checked). The supervisor also uses this layer to read root casing
//! and check root identities on the live filesystem before resolving shadow paths.
//!
//! Traversal is handle-relative where the OS allows it: a [`Dir`] is an opened directory, and children are stat'ed and opened relative
//! to it (`*_at`), never through a path that could have been swapped for a junction since
//! the parent was validated. Path-based calls are used for roots and where the resolver
//! moves to another volume (a crossed mount in a shadow copy); a path-opened directory is
//! still checked against the file id its stat saw, where there was a stat.
//!
//! The directories above a root are not walked, only recorded. Each is opened once, as a
//! [`Pinned`] handle from which its metadata is read and the next one is opened, so a
//! directory replaced meanwhile cannot lend its metadata to another. That handle needs no
//! right to list the directory: many can be passed through and not listed.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(not(windows))]
use hodd_repo::repofile::NodeType;

use crate::attributes::{ExtendedAttributes, MetadataNote, Unread};
use crate::winattrs::WindowsAttributes;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::{
    Dir, Pinned, WalkState, entry_name, identity_chain, open, open_at, open_dir, open_dir_at,
    path_identity, pin_at, pin_top, read_dir, stat, stat_at, stream_notes,
};

#[cfg(not(windows))]
mod owners;
#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
pub use self::unix::{
    Dir, Pinned, WalkState, identity_chain, open, open_at, open_dir, open_dir_at, pin_at, pin_top,
    read_dir, stat, stat_at, stream_notes,
};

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
    ///
    /// Two wide ids whose halves all fit 32 bits never fold to the same value. Beyond that a
    /// collision is possible, also between a wide id and one that fits. How ReFS picks the
    /// halves has not been observed. Stock restic links files with the same `inode`, device
    /// and a link count above one, so for those a collision would restore wrong content.
    ///
    /// The full id is not recorded. Restore cannot set it, and restic has no place for it: a
    /// node field it does not know makes `restic rewrite` refuse the tree, and a generic
    /// attribute would raise its upgrade warning on every restore from a ReFS volume. What is
    /// lost is the means to look into a suspected collision afterwards.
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
    /// A Windows junction or mount folder. A volume mount is crossed when the resolver has its
    /// volume, unless `recall` is set. Everything else is recorded as a link.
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
    /// The owner's names on this host, never instead of the ids. `None` on Windows, for an
    /// id without a recordable name, and where an entry is opened only to check its identity.
    pub user: Option<String>,
    pub group: Option<String>,
    /// The hard link count, for every kind. The walker decides which nodes record it.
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
    /// Metadata for a crossed mount, recorded as a directory.
    pub fn crossed_mount(mut self) -> Self {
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

    #[test]
    fn wide_ids_with_32_bit_halves_fold_apart() {
        let wide =
            |hi: u64, lo: u64| id((u128::from(hi) << 64) | u128::from(lo), IdScheme::Full).inode();
        let max = u64::from(u32::MAX);
        let halves = [0, 1, 2, 0x701, 1 << 16, 1 << 31, max - 1, max];
        let mut seen = std::collections::HashSet::new();
        for hi in &halves[1..] {
            for lo in halves {
                assert!(seen.insert(wide(*hi, lo)), "{hi:#x} {lo:#x}");
            }
        }
        // Outside that range distinct ids can meet: two wide ones, and a wide one with one
        // that fits 64 bits and is recorded as is.
        assert_eq!(wide(1, 0), wide(2, 3 << 32));
        assert_eq!(
            wide(1, 0),
            id(u128::from(wide(1, 0)), IdScheme::Full).inode()
        );
    }
}
