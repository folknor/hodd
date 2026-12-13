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

use hodd_repo::repofile::NodeType;

use super::{
    Entry, FileId, IdScheme, IdentityChanged, Kind, SdPolicy, Stat, append_resolved_ancestors,
    verify,
};
use crate::mode::{
    MODE_CHAR_DEVICE, MODE_DEVICE, MODE_DIR, MODE_NAMED_PIPE, MODE_SOCKET, MODE_SYMLINK,
    unix_permissions,
};
use crate::winattrs::WinMeta;

/// An opened directory (here: its path).
#[derive(Debug, Clone)]
pub struct Dir(Arc<PathBuf>);

/// Opens a directory by path. With `expect` (the directory was stat'ed) it must still be
/// that directory, as in [`open_dir_at`].
pub fn open_dir(path: &Path, expect: Option<FileId>) -> io::Result<Dir> {
    let st = lstat(path)?;
    match expect {
        Some(expect) => verify(
            expect,
            st.id,
            st.kind == Kind::Dir,
            IdentityChanged::Directory,
        )?,
        None if st.kind != Kind::Dir => return Err(io::Error::other("not a directory")),
        None => {}
    }
    Ok(Dir(Arc::new(path.to_path_buf())))
}

/// Opens the child directory `name` of `parent`, which must still be the directory that
/// was stat'ed (`expect`), not a link.
pub fn open_dir_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<Dir> {
    open_dir(&parent.0.join(name), Some(expect))
}

pub fn read_dir(dir: &Dir) -> io::Result<Vec<Entry>> {
    // std::fs::ReadDir omits the current and parent directory entries.
    fs::read_dir(&*dir.0)?
        .map(|e| {
            e.map(|e| Entry {
                name: e.file_name(),
                recall_on_open: false,
            })
        })
        .collect()
}

pub fn stat_at(
    parent: &Dir,
    name: &OsStr,
    _recall_on_open: bool,
    _policy: &SdPolicy,
) -> io::Result<Stat> {
    lstat(&parent.0.join(name))
}

pub fn open_at(
    parent: &Dir,
    name: &OsStr,
    expect: FileId,
    filter: Option<u32>,
) -> io::Result<File> {
    open(&parent.0.join(name), expect, filter)
}

/// Appends the root identity, then identities along the lexical and resolved paths.
pub fn identity_chain(path: &Path, chain: &mut Vec<FileId>) -> io::Result<()> {
    fn identity(path: &Path) -> io::Result<FileId> {
        fs::metadata(path).map(|m| file_id(&m))
    }

    chain.push(identity(path)?);
    let lexical = path.ancestors().skip(1).try_for_each(|p| {
        chain.push(identity(p)?);
        Ok(())
    });
    let resolved = fs::canonicalize(path)
        .and_then(|resolved| append_resolved_ancestors(chain, &resolved, identity));
    lexical.and(resolved)
}

fn time(secs: i64, nsecs: i64) -> Option<SystemTime> {
    let nsecs = u32::try_from(nsecs).ok()?;
    if nsecs >= 1_000_000_000 {
        return None;
    }
    if secs < 0 {
        let secs = secs.unsigned_abs();
        let duration = if nsecs == 0 {
            Duration::from_secs(secs)
        } else {
            Duration::new(secs.checked_sub(1)?, 1_000_000_000 - nsecs)
        };
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(Duration::new(u64::try_from(secs).ok()?, nsecs))
    }
}

pub fn stat(path: &Path, _policy: &SdPolicy) -> io::Result<Stat> {
    lstat(path)
}

fn lstat(path: &Path) -> io::Result<Stat> {
    let m = fs::symlink_metadata(path)?;
    let ft = m.file_type();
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
        // Preserve metadata for types outside the recognized Unix file kinds.
        (Kind::MetadataOnly("unknown file type".into()), 0)
    };
    Ok(Stat {
        size: if kind == Kind::File { m.size() } else { 0 },
        kind,
        mtime: time(m.mtime(), m.mtime_nsec()),
        ctime: time(m.ctime(), m.ctime_nsec()),
        id: file_id(&m),
        mode: go_type | unix_permissions(m.mode()),
        uid: Some(m.uid()),
        gid: Some(m.gid()),
        links: m.nlink(),
        // Unix nodes carry no generic attributes; xattrs are not collected.
        win: WinMeta::default(),
    })
}

/// Opens for reading and checks the opened file is the one that was enumerated. The Unix
/// stat never reports a filter tag, so there is nothing to reopen.
pub fn open(path: &Path, expect: FileId, _filter: Option<u32>) -> io::Result<File> {
    let f = File::open(path)?;
    let m = f.metadata()?;
    verify(expect, file_id(&m), m.is_file(), IdentityChanged::File)?;
    Ok(f)
}

fn file_id(m: &fs::Metadata) -> FileId {
    FileId {
        volume: m.dev(),
        index: u128::from(m.ino()),
        scheme: IdScheme::Full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lstat_encodes_unix_special_permissions_as_go_file_mode() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let executable = fixture.path().join("executable");
        let shared = fixture.path().join("shared");
        File::create(&executable)?;
        fs::create_dir(&shared)?;

        fs::set_permissions(&executable, fs::Permissions::from_mode(0o4755))?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o3770))?;

        assert_eq!(lstat(&executable)?.mode, 0x0080_01ed);
        assert_eq!(lstat(&shared)?.mode, 0x8050_01f8);
        Ok(())
    }

    #[test]
    fn timestamps_before_unix_epoch_keep_fractional_seconds() {
        assert_eq!(time(-1, 0), UNIX_EPOCH.checked_sub(Duration::from_secs(1)));
        assert_eq!(
            time(-1, 500_000_000),
            UNIX_EPOCH.checked_sub(Duration::from_millis(500))
        );
        assert_eq!(
            time(-2, 500_000_000),
            UNIX_EPOCH.checked_sub(Duration::new(1, 500_000_000))
        );
    }
}
