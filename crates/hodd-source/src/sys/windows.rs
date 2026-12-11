//! Windows implementation. Unproven until run on Windows (AGENTS.md).
//!
//! - enumeration: `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`;
//! - stat: one metadata handle opened with `FILE_READ_ATTRIBUTES`,
//!   `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` (no follow, no hydration),
//!   then `FILE_BASIC_INFO`, `BY_HANDLE_FILE_INFORMATION`, `FILE_ATTRIBUTE_TAG_INFO` and
//!   for links `FSCTL_GET_REPARSE_POINT`;
//! - open: `GENERIC_READ` with backup semantics, sequential scan, open-reparse-point and
//!   share read/write/delete; the opened handle's file id must match the enumerated one.
//!
//! M2 replaces path-based opens with handle-relative traversal (`NtCreateFile` relative to
//! the validated parent handle), design §2 "Live reads (no VSS) and races".

use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use hodd_vss::filetime_to_system_time;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, FileAttributeTagInfo, FileBasicInfo, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, MAXIMUM_REPARSE_DATA_BUFFER_SIZE, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use super::{FileId, Kind, Names, Stat};
use crate::mode::{ModeKind, windows_mode};
use crate::reparse::{FILE_ATTRIBUTE_DIRECTORY, ReparseClass, classify, parse_link};

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn wide_nul(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn read_dir(dir: &Path) -> io::Result<Names> {
    let pattern = wide_nul(&dir.join("*"));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated; `data` is a valid WIN32_FIND_DATAW.
    let h = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast::<c_void>(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut names = Vec::new();
    let result = loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name = &data.cFileName[..len];
        let dot = u16::from(b'.');
        if name != [dot] && name != [dot, dot] {
            names.push(OsString::from_wide(name));
        }
        // SAFETY: `h` is a live find handle; `data` is valid.
        if unsafe { FindNextFileW(h, &raw mut data) } == 0 {
            let e = io::Error::last_os_error();
            break if e.raw_os_error() == Some(i32::try_from(ERROR_NO_MORE_FILES).unwrap_or(18)) {
                Ok(names)
            } else {
                Err(e)
            };
        }
    };
    // SAFETY: `h` is a live find handle, closed once.
    unsafe { FindClose(h) };
    result
}

fn meta_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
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

pub fn stat(path: &Path) -> io::Result<Stat> {
    let f = meta_handle(path)?;
    let basic: FILE_BASIC_INFO = info_ex(&f, FileBasicInfo)?;
    let bh = by_handle(&f)?;
    let attrs = basic.FileAttributes;
    let tag = if attrs & crate::reparse::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let t: FILE_ATTRIBUTE_TAG_INFO = info_ex(&f, FileAttributeTagInfo)?;
        Some(t.ReparseTag)
    } else {
        None
    };
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
    let (kind, mode_kind) = match classify(attrs, tag) {
        ReparseClass::None if is_dir => (Kind::Dir, ModeKind::Dir),
        ReparseClass::None => (Kind::File, ModeKind::File),
        ReparseClass::Symlink | ReparseClass::MountPoint => {
            (Kind::Symlink(link_target(&f)?), ModeKind::Symlink)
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
        id: FileId {
            volume: u64::from(bh.dwVolumeSerialNumber),
            index: (u64::from(bh.nFileIndexHigh) << 32) | u64::from(bh.nFileIndexLow),
        },
        mode: windows_mode(mode_kind, attrs),
        uid: None,
        gid: None,
        links: u64::from(bh.nNumberOfLinks),
    })
}

/// Opens for reading and checks the opened file is the one that was enumerated.
pub fn open(path: &Path, expect: FileId) -> io::Result<File> {
    let f = OpenOptions::new()
        .access_mode(GENERIC_READ)
        .share_mode(SHARE_ALL)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .open(path)?;
    let bh = by_handle(&f)?;
    let got = FileId {
        volume: u64::from(bh.dwVolumeSerialNumber),
        index: (u64::from(bh.nFileIndexHigh) << 32) | u64::from(bh.nFileIndexLow),
    };
    if got != expect || bh.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(io::Error::other(
            "file changed identity between enumeration and open",
        ));
    }
    Ok(f)
}
