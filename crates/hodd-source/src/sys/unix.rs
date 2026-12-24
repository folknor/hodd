//! Unix implementation (Linux tests and runs). It is path-based: a
//! [`Dir`] is the directory's path, and the `*_at` calls join the name onto it. The
//! Windows side opens relative to a directory handle instead. Extended attributes are read
//! on Linux only.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hodd_repo::repofile::NodeType;

use super::{
    Entry, FileId, IdScheme, IdentityChanged, Kind, Stat, append_resolved_ancestors,
    owners::OwnerNames, verify,
};
use crate::attributes::{ExtendedAttributes, MetadataNote, Unread};
use crate::mode::{
    MODE_CHAR_DEVICE, MODE_DEVICE, MODE_DIR, MODE_NAMED_PIPE, MODE_SOCKET, MODE_SYMLINK,
    unix_permissions,
};
use crate::winattrs::WindowsAttributes;

/// What one walk's stats share: the owner names already looked up.
#[derive(Debug, Default)]
pub struct WalkState {
    pub names: OwnerNames,
}

impl WalkState {
    /// Problems that belong to the walk and not to one entry, each returned once.
    pub fn take_notes(&self) -> Vec<MetadataNote> {
        self.names.take_notes()
    }
}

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
    walk: &WalkState,
) -> io::Result<Stat> {
    stat_recorded(&parent.0.join(name), walk)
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

pub fn stat(path: &Path, walk: &WalkState) -> io::Result<Stat> {
    stat_recorded(path, walk)
}

/// Alternate data streams are a Windows feature.
pub fn stream_notes(_dir: &Dir, _object: &str) -> Vec<MetadataNote> {
    Vec::new()
}

/// The stat of an entry to be recorded. [`lstat`] alone serves the identity checks.
fn stat_recorded(path: &Path, walk: &WalkState) -> io::Result<Stat> {
    let mut st = lstat(path)?;
    if let (Some(uid), Some(gid)) = (st.uid, st.gid) {
        (st.user, st.group) = walk.names.of(uid, gid);
    }
    (st.xattrs, st.notes) = xattrs::collect(path);
    Ok(st)
}

#[cfg(not(target_os = "linux"))]
mod xattrs {
    use super::{ExtendedAttributes, MetadataNote, Path};

    pub fn collect(_path: &Path) -> (ExtendedAttributes, Vec<MetadataNote>) {
        (ExtendedAttributes::default(), Vec::new())
    }
}

/// Linux extended attributes, read without following a final symlink. POSIX ACLs, file
/// capabilities and security labels are ordinary attributes here. Every name the kernel
/// lists is recorded: on restore, stock restic removes each attribute the node does not list.
#[cfg(target_os = "linux")]
mod xattrs {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{ExtendedAttributes, MetadataNote};
    use crate::attributes::RawAttribute;

    /// Attempts at reading a list or value that keeps growing between the size query and
    /// the read.
    const ATTEMPTS: usize = 8;

    pub fn collect(path: &Path) -> (ExtendedAttributes, Vec<MetadataNote>) {
        // A path from the walk holds no NUL.
        match CString::new(path.as_os_str().as_bytes()) {
            Ok(path) => collect_with(|| list(&path), |name| get(&path, name)),
            Err(e) => failed(&e.into()),
        }
    }

    fn failed(e: &io::Error) -> (ExtendedAttributes, Vec<MetadataNote>) {
        let xattrs = ExtendedAttributes {
            list: Vec::new(),
            incomplete: true,
        };
        (
            xattrs,
            vec![MetadataNote::ExtendedAttributes(e.to_string())],
        )
    }

    fn collect_with(
        list: impl Fn() -> io::Result<Vec<u8>>,
        get: impl Fn(&CStr) -> io::Result<Vec<u8>>,
    ) -> (ExtendedAttributes, Vec<MetadataNote>) {
        let names = match list() {
            Ok(names) => names,
            // The filesystem has no extended attributes.
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                return (ExtendedAttributes::default(), Vec::new());
            }
            Err(e) => return failed(&e),
        };
        let mut xattrs = ExtendedAttributes::default();
        let mut notes = Vec::new();
        for name in split(&names) {
            let error = match get(name) {
                Ok(value) => {
                    xattrs.list.push(RawAttribute {
                        name: name.to_bytes().to_vec(),
                        flags: 0,
                        value,
                    });
                    continue;
                }
                // Either the attribute was removed after it was listed, or it may not be
                // read. Only an attribute that is no longer listed is really gone.
                Err(e) if e.raw_os_error() == Some(libc::ENODATA) => match list() {
                    Ok(now) if split(&now).all(|listed| listed != name) => continue,
                    _ => e,
                },
                Err(e) => e,
            };
            xattrs.incomplete = true;
            notes.push(MetadataNote::ExtendedAttributes(format!(
                "`{}`: {error}",
                name.to_bytes().escape_ascii()
            )));
        }
        // The kernel promises no order. Sorted, an unchanged entry gives an unchanged node.
        xattrs
            .list
            .sort_by(|a, b| (rank(&a.name), &a.name).cmp(&(rank(&b.name), &b.name)));
        (xattrs, notes)
    }

    /// Attributes only a privileged user may set go last. Restic 0.20.0 sets them in the
    /// node's order and, for an ordinary user, skips the rest of the entry's attributes at the
    /// first one the system refuses, without a word: an ACL after a file capability is lost.
    fn rank(name: &[u8]) -> u8 {
        if name.starts_with(b"user.") {
            0
        } else if name.starts_with(b"security.") || name.starts_with(b"trusted.") {
            2
        } else {
            1
        }
    }

    fn split(names: &[u8]) -> impl Iterator<Item = &CStr> {
        names
            .split_inclusive(|&b| b == 0)
            .filter_map(|name| CStr::from_bytes_with_nul(name).ok())
    }

    fn list(path: &CStr) -> io::Result<Vec<u8>> {
        // SAFETY: `path` is NUL-terminated and the buffer is writable for `len` bytes, or
        // null with a length of zero.
        read(|buf, len| unsafe { libc::llistxattr(path.as_ptr(), buf.cast(), len) })
    }

    fn get(path: &CStr, name: &CStr) -> io::Result<Vec<u8>> {
        // SAFETY: as for `list`, and `name` is NUL-terminated.
        read(|buf, len| unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), buf.cast(), len) })
    }

    /// Asks `call` for the size, then for the bytes, again if they grew in between.
    fn read(call: impl Fn(*mut u8, usize) -> libc::ssize_t) -> io::Result<Vec<u8>> {
        for _ in 0..ATTEMPTS {
            let Ok(size) = usize::try_from(call(std::ptr::null_mut(), 0)) else {
                return Err(io::Error::last_os_error());
            };
            // A second call with no room would be another size query, not a read.
            if size == 0 {
                return Ok(Vec::new());
            }
            let mut buf = vec![0; size];
            if let Ok(read) = usize::try_from(call(buf.as_mut_ptr(), size)) {
                buf.truncate(read);
                return Ok(buf);
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ERANGE) {
                return Err(e);
            }
        }
        Err(io::Error::other("extended attributes kept growing"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn errno(code: i32) -> io::Error {
            io::Error::from_raw_os_error(code)
        }

        fn names(xattrs: &ExtendedAttributes) -> Vec<&[u8]> {
            xattrs.list.iter().map(|ea| ea.name.as_slice()).collect()
        }

        #[test]
        fn a_failed_value_keeps_the_others_and_marks_the_list() {
            let (xattrs, notes) = collect_with(
                || Ok(b"user.b system.posix_acl_access user.a ".to_vec()),
                |name| match name.to_bytes() {
                    b"system.posix_acl_access" => Err(errno(libc::EIO)),
                    _ => Ok(Vec::new()),
                },
            );
            assert_eq!(names(&xattrs), [b"user.a", b"user.b"]);
            assert!(xattrs.incomplete);
            assert!(
                matches!(notes.as_slice(), [MetadataNote::ExtendedAttributes(e)]
                    if e.starts_with("`system.posix_acl_access`: ")),
                "{notes:?}"
            );
        }

        #[test]
        fn attributes_an_ordinary_user_may_set_come_first() {
            let (xattrs, _) = collect_with(
                || {
                    Ok(b"trusted.t\0security.selinux\0system.posix_acl_access\0user.b\0security.capability\0user.a\0".to_vec())
                },
                |_| Ok(Vec::new()),
            );
            assert_eq!(
                names(&xattrs),
                [
                    &b"user.a"[..],
                    b"user.b",
                    b"system.posix_acl_access",
                    b"security.capability",
                    b"security.selinux",
                    b"trusted.t",
                ]
            );
        }

        #[test]
        fn only_an_unlisted_name_counts_as_removed() {
            for (later, incomplete) in [(&b"user.a "[..], false), (b"user.a user.gone ", true)] {
                let calls = std::cell::Cell::new(0);
                let (xattrs, notes) = collect_with(
                    || {
                        calls.set(calls.get() + 1);
                        Ok(if calls.get() == 1 {
                            b"user.a user.gone ".to_vec()
                        } else {
                            later.to_vec()
                        })
                    },
                    |name| match name.to_bytes() {
                        b"user.gone" => Err(errno(libc::ENODATA)),
                        _ => Ok(b"v".to_vec()),
                    },
                );
                assert_eq!(names(&xattrs), [b"user.a"]);
                assert_eq!(xattrs.incomplete, incomplete);
                assert_eq!(notes.len(), usize::from(incomplete));
            }
        }

        #[test]
        fn an_unsupported_list_is_empty_and_a_failed_one_unknown() {
            let none = |_: &CStr| Ok(Vec::new());
            let (xattrs, notes) = collect_with(|| Err(errno(libc::EOPNOTSUPP)), none);
            assert_eq!((xattrs, notes.len()), (ExtendedAttributes::default(), 0));
            let (xattrs, notes) = collect_with(|| Err(errno(libc::EACCES)), none);
            assert!(xattrs.incomplete);
            assert_eq!(notes.len(), 1);
        }

        #[test]
        fn a_growing_value_is_read_again_a_bounded_number_of_times() {
            // SAFETY: the location is this thread's errno.
            let set_errno = |code| unsafe { *libc::__errno_location() = code };
            let calls = std::cell::Cell::new(0);
            let grows_once = |buf: *mut u8, len: usize| {
                calls.set(calls.get() + 1);
                match (calls.get(), len) {
                    (_, 0) => 1,
                    (2, _) => {
                        set_errno(libc::ERANGE);
                        -1
                    }
                    _ => {
                        // SAFETY: the caller passes a buffer of `len` writable bytes.
                        unsafe { *buf = 7 };
                        1
                    }
                }
            };
            assert_eq!(read(grows_once).ok(), Some(vec![7]));
            assert!(
                read(|_, len| {
                    set_errno(libc::ERANGE);
                    if len == 0 { 1 } else { -1 }
                })
                .is_err()
            );
        }
    }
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
        (Kind::MetadataOnly(Unread::UnknownFileType), 0)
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
        user: None,
        group: None,
        links: m.nlink(),
        win: WindowsAttributes::default(),
        xattrs: ExtendedAttributes::default(),
        notes: Vec::new(),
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
