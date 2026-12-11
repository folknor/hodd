//! Windows implementation. Unproven until run on Windows (AGENTS.md).
//!
//! Handle-relative traversal (design §2, "Live reads (no VSS) and races"):
//!
//! - a [`Dir`] is a directory handle opened with `FILE_LIST_DIRECTORY`, no-follow;
//! - enumeration: `GetFileInformationByHandleEx(FileFullDirectoryInfo)` on that handle;
//! - children are opened with `NtCreateFile` relative to it (`OBJECT_ATTRIBUTES.RootDirectory`
//!   = the parent handle, the name a single component), always with `FILE_OPEN_REPARSE_POINT`
//!   and `FILE_OPEN_FOR_BACKUP_INTENT` (SeBackupPrivilege bypasses the DACL);
//! - stat: one metadata handle (`FILE_READ_ATTRIBUTES`), then `FILE_BASIC_INFO`,
//!   `BY_HANDLE_FILE_INFORMATION`, `FILE_ATTRIBUTE_TAG_INFO` and for links
//!   `FSCTL_GET_REPARSE_POINT`;
//! - a child directory is opened relative to its parent with `FILE_DIRECTORY_FILE`, and its
//!   file id must equal the stat'ed one and it must not be a reparse point, so a directory
//!   swapped for a junction after the stat is never descended;
//! - file content is opened relative to the parent handle (`FILE_NON_DIRECTORY_FILE`), and
//!   the opened file id must equal the enumerated one.
//!
//! Path-based opens remain for roots and where the resolver moves to another volume.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hodd_vss::filetime_to_system_time;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT,
    FILE_OPEN_REPARSE_POINT, FILE_SEQUENTIAL_ONLY, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, HANDLE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO,
    FILE_GENERIC_READ, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, FileBasicInfo, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    MAXIMUM_REPARSE_DATA_BUFFER_SIZE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use super::{FileId, Kind, Names, Stat};
use crate::dirinfo;
use crate::mode::{ModeKind, windows_mode};
use crate::reparse::{FILE_ATTRIBUTE_DIRECTORY, ReparseClass, classify, parse_link};

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

// The portable parser's offsets must match the real structure.
const _: () = {
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileAttributes) == dirinfo::FILE_ATTRIBUTES);
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength) == dirinfo::FILE_NAME_LENGTH);
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, EaSize) == dirinfo::EA_SIZE);
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) == dirinfo::FILE_NAME);
};

/// An opened directory: children are stat'ed and opened relative to its handle.
#[derive(Debug, Clone)]
pub struct Dir(Arc<DirInner>);

#[derive(Debug)]
struct DirInner {
    handle: File,
}

fn path_open(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | flags)
        .open(path)
}

/// `NtCreateFile(parent, name)`: no follow, backup intent, synchronous I/O.
fn open_relative(parent: &Dir, name: &OsStr, access: u32, options: u32) -> io::Result<File> {
    let mut wide: Vec<u16> = name.encode_wide().collect();
    if wide.is_empty() || wide.contains(&u16::from(b'\\')) {
        return Err(io::Error::other("not a single path component"));
    }
    let bytes = u16::try_from(wide.len() * 2).map_err(|_| io::Error::other("name too long"))?;
    let uname = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).unwrap_or(48),
        RootDirectory: parent.0.handle.as_raw_handle(),
        ObjectName: &raw const uname,
        // Case-sensitive: the name is the exact one enumerated.
        Attributes: 0,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: every pointer refers to a live local for the duration of the call; the
    // parent handle is borrowed from `parent`, which outlives the call.
    let status = unsafe {
        NtCreateFile(
            &raw mut handle,
            access | SYNCHRONIZE,
            &raw const attrs,
            &raw mut iosb,
            std::ptr::null(),
            0,
            SHARE_ALL,
            FILE_OPEN,
            options
                | FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: pure conversion function.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(
            i32::try_from(code).unwrap_or(i32::MAX),
        ));
    }
    // SAFETY: NtCreateFile succeeded, so `handle` is an owned, open file handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub fn open_dir(path: &Path) -> io::Result<Dir> {
    let f = path_open(
        path,
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        0,
    )?;
    let st = stat_handle(&f)?;
    if st.kind != Kind::Dir {
        return Err(io::Error::other("not a directory (or a reparse point)"));
    }
    Ok(Dir(Arc::new(DirInner { handle: f })))
}

pub fn open_dir_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<Dir> {
    let f = open_relative(
        parent,
        name,
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
        FILE_DIRECTORY_FILE,
    )?;
    let st = stat_handle(&f)?;
    if st.kind != Kind::Dir || st.id != expect {
        return Err(io::Error::other(
            "directory changed identity between stat and open",
        ));
    }
    Ok(Dir(Arc::new(DirInner { handle: f })))
}

pub fn read_dir(dir: &Dir) -> io::Result<Names> {
    // u64 elements: FILE_FULL_DIR_INFO needs 8-byte alignment.
    let mut buf = vec![0u64; 8192];
    let size = u32::try_from(buf.len() * 8).map_err(io::Error::other)?;
    let mut names = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is writable for `size` bytes and suitably aligned.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.0.handle.as_raw_handle(),
                class,
                buf.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == i32::try_from(ERROR_NO_MORE_FILES).ok() {
                return Ok(names);
            }
            return Err(e);
        }
        class = FileFullDirectoryInfo;
        // SAFETY: plain bytes view of the initialised u64 buffer.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
        let batch = dirinfo::parse_names(bytes)
            .ok_or_else(|| io::Error::other("malformed directory information"))?;
        names.extend(batch.into_iter().map(|n| OsString::from_wide(&n)));
    }
}

fn by_handle(f: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    // SAFETY: zeroed POD out-parameter.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is live for the borrow of `f`.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn file_id(bh: &BY_HANDLE_FILE_INFORMATION) -> FileId {
    FileId {
        volume: u64::from(bh.dwVolumeSerialNumber),
        index: (u64::from(bh.nFileIndexHigh) << 32) | u64::from(bh.nFileIndexLow),
    }
}

fn info_ex<T: Default>(f: &File, class: i32) -> io::Result<T> {
    let mut out = T::default();
    let size = u32::try_from(size_of::<T>()).map_err(io::Error::other)?;
    // SAFETY: `out` is a properly sized buffer for `class`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            class,
            (&raw mut out).cast::<c_void>(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(out)
}

fn link_target(f: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut returned = 0u32;
    // SAFETY: output buffer of the stated size; no overlapped I/O.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            buf.as_mut_ptr().cast::<c_void>(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(returned as usize);
    let link = parse_link(&buf).ok_or_else(|| io::Error::other("unparseable reparse buffer"))?;
    Ok(PathBuf::from(OsString::from_wide(&link.target)))
}

fn stat_handle(f: &File) -> io::Result<Stat> {
    let basic: FILE_BASIC_INFO = info_ex(f, FileBasicInfo)?;
    let bh = by_handle(f)?;
    let attrs = basic.FileAttributes;
    let tag = if attrs & crate::reparse::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let t: FILE_ATTRIBUTE_TAG_INFO = info_ex(f, FileAttributeTagInfo)?;
        Some(t.ReparseTag)
    } else {
        None
    };
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
    let (kind, mode_kind) = match classify(attrs, tag) {
        ReparseClass::None if is_dir => (Kind::Dir, ModeKind::Dir),
        ReparseClass::None => (Kind::File, ModeKind::File),
        ReparseClass::Symlink | ReparseClass::MountPoint => {
            (Kind::Symlink(link_target(f)?), ModeKind::Symlink)
        }
        ReparseClass::Placeholder => (
            Kind::MetadataOnly("cloud placeholder (not hydrated)".into()),
            ModeKind::File,
        ),
        ReparseClass::Other(t) => (
            Kind::MetadataOnly(format!("unsupported reparse tag {t:#010x}")),
            if is_dir {
                ModeKind::Dir
            } else {
                ModeKind::File
            },
        ),
    };
    let size = (u64::from(bh.nFileSizeHigh) << 32) | u64::from(bh.nFileSizeLow);
    Ok(Stat {
        size: if kind == Kind::File { size } else { 0 },
        kind,
        mtime: filetime_to_system_time(basic.LastWriteTime),
        atime: filetime_to_system_time(basic.LastAccessTime),
        ctime: filetime_to_system_time(basic.ChangeTime),
        id: file_id(&bh),
        mode: windows_mode(mode_kind, attrs),
        uid: None,
        gid: None,
        links: u64::from(bh.nNumberOfLinks),
    })
}

pub fn stat(path: &Path) -> io::Result<Stat> {
    stat_handle(&path_open(path, FILE_READ_ATTRIBUTES, 0)?)
}

pub fn stat_at(parent: &Dir, name: &OsStr) -> io::Result<Stat> {
    stat_handle(&open_relative(parent, name, FILE_READ_ATTRIBUTES, 0)?)
}

fn check_file(f: File, expect: FileId) -> io::Result<File> {
    let bh = by_handle(&f)?;
    if file_id(&bh) != expect || bh.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(io::Error::other(
            "file changed identity between enumeration and open",
        ));
    }
    Ok(f)
}

/// Opens for reading by path and checks the opened file is the one that was enumerated.
pub fn open(path: &Path, expect: FileId) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;
    check_file(
        path_open(path, FILE_GENERIC_READ, FILE_FLAG_SEQUENTIAL_SCAN)?,
        expect,
    )
}

/// Opens `name` relative to `parent` for reading; same identity check as [`open`].
pub fn open_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<File> {
    check_file(
        open_relative(
            parent,
            name,
            FILE_GENERIC_READ,
            FILE_NON_DIRECTORY_FILE | FILE_SEQUENTIAL_ONLY,
        )?,
        expect,
    )
}

/// Volume serial + file id of `path` and of each ancestor, resolved by the OS (links
/// followed), for the run-time root alias check (design §2).
pub fn identity_chain(path: &Path) -> io::Result<Vec<FileId>> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let parsed = hodd_vss::path::parse(&wide)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let comps = parsed.components();
    let mut out = Vec::with_capacity(comps.len() + 1);
    for n in (0..=comps.len()).rev() {
        let mut p: Vec<u16> = r"\\?\".encode_utf16().collect();
        p.extend(parsed.drive_root());
        for (i, c) in comps[..n].iter().enumerate() {
            if i > 0 {
                p.push(u16::from(b'\\'));
            }
            p.extend_from_slice(c);
        }
        let f = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(PathBuf::from(OsString::from_wide(&p)))?;
        out.push(file_id(&by_handle(&f)?));
    }
    Ok(out)
}
