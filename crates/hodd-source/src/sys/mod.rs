//! Per-OS file system calls used by the walker: enumerate, stat (no follow), open (no
//! follow, identity-checked). The supervisor also uses this layer to read root casing
//! and check root identities on the live filesystem before resolving shadow paths.
//!
//! Traversal is handle-relative where the OS allows it (design §2, "Live reads and
//! races"): a [`Dir`] is an opened directory, and children are stat'ed and opened relative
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

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::{
    Dir, entry_name, identity_chain, open, open_at, open_dir, open_dir_at, read_dir, stat, stat_at,
};

#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
pub use self::unix::{
    Dir, identity_chain, open, open_at, open_dir, open_dir_at, read_dir, stat, stat_at,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub volume: u64,
    pub index: u64,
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
    /// A directory recorded with no children and never listed. The string says why.
    #[cfg(any(windows, test))]
    OpaqueDir(String),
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
    /// A file recorded with empty content, never opened. The string says why.
    MetadataOnly(String),
    /// Unix special files (only seen in Linux runs).
    #[cfg(not(windows))]
    Special(NodeType),
}

#[derive(Debug, Clone)]
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    pub atime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub id: FileId,
    /// Go `os.FileMode` encoding (see [`crate::mode`]).
    pub mode: u32,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub links: u64,
    /// Windows generic attributes, EAs and collection warnings (empty on Unix and for
    /// handles opened only to check a directory's identity).
    pub win: crate::winattrs::WinMeta,
}

#[cfg(any(windows, test))]
impl Stat {
    /// Metadata for a mount recorded as an empty directory.
    pub fn blocked_mount(mut self) -> Self {
        self.kind = Kind::Dir;
        self.mode = crate::mode::windows_mode(crate::mode::ModeKind::Dir, 0);
        if let Some(attrs) = &mut self.win.attrs.file_attributes {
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

/// Entries in a directory, without `.` and `..`, unsorted.
pub type Names = Vec<Entry>;
