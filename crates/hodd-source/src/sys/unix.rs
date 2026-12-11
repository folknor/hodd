//! Unix implementation (Linux tests and runs). Uses std only, so it is path-based: a
//! [`Dir`] is the directory's path, and the `*_at` calls join the name onto it. The
//! Windows side opens relative to a directory handle instead.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustic_core::repofile::NodeType;

use super::{FileId, Kind, Names, Stat};
use crate::mode::{
    MODE_CHAR_DEVICE, MODE_DEVICE, MODE_DIR, MODE_NAMED_PIPE, MODE_SOCKET, MODE_SYMLINK,
};
use crate::winattrs::WinMeta;

/// An opened directory (here: its path).
#[derive(Debug, Clone)]
pub struct Dir(Arc<PathBuf>);

pub fn open_dir(path: &Path) -> io::Result<Dir> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    Ok(Dir(Arc::new(path.to_path_buf())))
}

/// Opens the child directory `name` of `parent`, which must still be the directory that
/// was stat'ed (`expect`), not a link.
pub fn open_dir_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<Dir> {
    let path = parent.0.join(name);
    let st = stat(&path)?;
    if st.kind != Kind::Dir || st.id != expect {
        return Err(io::Error::other(
            "directory changed identity between stat and open",
        ));
    }
    Ok(Dir(Arc::new(path)))
}

pub fn read_dir(dir: &Dir) -> io::Result<Names> {
    fs::read_dir(&*dir.0)?
        .map(|e| e.map(|e| e.file_name()))
        .collect()
}

pub fn stat_at(parent: &Dir, name: &OsStr) -> io::Result<Stat> {
    stat(&parent.0.join(name))
}

pub fn open_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<File> {
    open(&parent.0.join(name), expect)
}

/// Identity of `path` and of each ancestor, following links (as the OS resolves the path).
pub fn identity_chain(path: &Path) -> io::Result<Vec<FileId>> {
    path.ancestors()
        .map(|p| {
            fs::metadata(p).map(|m| FileId {
                volume: m.dev(),
                index: m.ino(),
            })
        })
        .collect()
}

fn time(secs: i64, nsecs: i64) -> Option<SystemTime> {
    let secs = u64::try_from(secs).ok()?;
    let nsecs = u32::try_from(nsecs).ok()?;
    UNIX_EPOCH.checked_add(Duration::new(secs, nsecs))
}

pub fn stat(path: &Path) -> io::Result<Stat> {
    let m = fs::symlink_metadata(path)?;
    let ft = m.file_type();
    let perm = m.mode() & 0o7777;
    let (kind, go_type) = if ft.is_dir() {
        (Kind::Dir, MODE_DIR)
    } else if ft.is_symlink() {
        (Kind::Symlink(fs::read_link(path)?), MODE_SYMLINK)
    } else if ft.is_file() {
        (Kind::File, 0)
    } else if ft.is_fifo() {
        (Kind::Special(NodeType::Fifo), MODE_NAMED_PIPE)
    } else if ft.is_socket() {
        (Kind::Special(NodeType::Socket), MODE_SOCKET)
    } else if ft.is_block_device() {
        (
            Kind::Special(NodeType::Dev { device: m.rdev() }),
            MODE_DEVICE,
        )
    } else if ft.is_char_device() {
        (
            Kind::Special(NodeType::Chardev { device: m.rdev() }),
            MODE_DEVICE | MODE_CHAR_DEVICE,
        )
    } else {
        (Kind::MetadataOnly("unknown file type".into()), 0)
    };
    Ok(Stat {
        size: if kind == Kind::File { m.size() } else { 0 },
        kind,
        mtime: time(m.mtime(), m.mtime_nsec()),
        atime: time(m.atime(), m.atime_nsec()),
        ctime: time(m.ctime(), m.ctime_nsec()),
        id: FileId {
            volume: m.dev(),
            index: m.ino(),
        },
        mode: go_type | perm,
        uid: Some(m.uid()),
        gid: Some(m.gid()),
        links: m.nlink(),
        // Unix nodes carry no generic attributes; xattrs are not collected.
        win: WinMeta::default(),
    })
}

/// Opens for reading and checks the opened file is the one that was enumerated.
pub fn open(path: &Path, expect: FileId) -> io::Result<File> {
    let f = File::open(path)?;
    let m = f.metadata()?;
    let got = FileId {
        volume: m.dev(),
        index: m.ino(),
    };
    if got != expect || !m.is_file() {
        return Err(io::Error::other(
            "file changed identity between enumeration and open",
        ));
    }
    Ok(f)
}
