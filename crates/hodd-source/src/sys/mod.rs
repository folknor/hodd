//! Per-OS file system calls used by the walker: enumerate, stat (no follow), open (no
//! follow, identity-checked). All paths here are **read** paths (resolver output).

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::SystemTime;

use rustic_core::repofile::NodeType;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::{open, read_dir, stat};

#[cfg(not(windows))]
mod unix;
#[cfg(not(windows))]
pub use self::unix::{open, read_dir, stat};

/// Identity of a file: volume serial / device and file id / inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub volume: u64,
    pub index: u64,
}

/// What the walker does with an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// Symlink, or (M1, live) a junction / mount folder recorded as a symlink.
    Symlink(PathBuf),
    /// Metadata only, content never opened. The string says why (for warnings).
    MetadataOnly(String),
    /// Unix special files (only seen in Linux runs).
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
}

/// Names in a directory, without `.` and `..`, unsorted.
pub type Names = Vec<OsString>;
