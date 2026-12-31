//! Windows implementation. Unproven until run on Windows (AGENTS.md).
//!
//! Handle-relative traversal:
//!
//! - a [`Dir`] is a directory handle opened with `FILE_LIST_DIRECTORY`, no-follow;
//! - enumeration: `GetFileInformationByHandleEx(FileFullDirectoryInfo)` on that handle;
//! - children are opened with `NtCreateFile` relative to it (`OBJECT_ATTRIBUTES.RootDirectory`
//!   = the parent handle, the name a single component), always with `FILE_OPEN_REPARSE_POINT`
//!   and `FILE_OPEN_FOR_BACKUP_INTENT` (SeBackupPrivilege bypasses the DACL);
//! - stat: one metadata handle (`FILE_READ_ATTRIBUTES | FILE_READ_EA | READ_CONTROL |
//!   ACCESS_SYSTEM_SECURITY`, stepping down per restic's privilege fallback), then
//!   `FILE_BASIC_INFO`, `BY_HANDLE_FILE_INFORMATION`, `FILE_ID_INFO` (the 128-bit file id;
//!   see [`FileId`]), `FILE_ATTRIBUTE_TAG_INFO`, for links
//!   `FSCTL_GET_REPARSE_POINT`, and for the node's Windows metadata `GetSecurityInfo` and
//!   `NtQueryEaFile` on the same handle;
//! - a child directory is opened relative to its parent with `FILE_DIRECTORY_FILE`, and its
//!   file id must equal the stat'ed one and it must still classify as a directory to list
//!   (a cloud directory without a recall attribute does), so a directory swapped for a
//!   junction after the stat is never descended (a directory opened by path,
//!   a root or a crossed mount's target, is checked against its path stat's id the same way);
//! - `FILE_ATTRIBUTE_RECALL_ON_OPEN` is taken from enumeration only (the child's
//!   `FILE_FULL_DIR_INFO`, or for a root a query of its parent), never from a handle, where the
//!   same bit is `FILE_ATTRIBUTE_EA`; metadata handles are opened with no-recall;
//! - file content is opened relative to the parent handle (`FILE_NON_DIRECTORY_FILE`), and
//!   the opened file id must equal the enumerated one and the handle must classify as the
//!   stat did; a file under a data-transparent filter (Data Deduplication, WOF) is then
//!   reopened from that handle without the reparse flag so the filter serves its bytes.
//!   Only transparent storage changes qualify. Both classes archive as regular files,
//!   so a parent match can reuse the logical bytes across compression or deduplication.
//!   No read can certify transparency for a different filter or its future versions.
//!
//! Path-based opens remain for roots and where the resolver moves to another volume.
//!
//! The recall veto is best effort: a placeholder state that appears between the stat and
//! a content or listing open (which do not use no-recall, so filters serve their bytes)
//! is caught only through the handle's tag and `RECALL_ON_DATA_ACCESS`, and for a cloud
//! entry only through the latter.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hodd_repo::relative::{self, nt_error};
use hodd_vss::filetime_to_system_time;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_NO_RECALL, FILE_SEQUENTIAL_ONLY,
    FileFullDirectoryInformation, NtQueryDirectoryFile, NtQueryEaFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED,
    ERROR_PRIVILEGE_NOT_HELD, INVALID_HANDLE_VALUE, LocalFree, NTSTATUS, OBJ_CASE_INSENSITIVE,
    STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_EAS_NOT_SUPPORTED,
    STATUS_NO_EAS_ON_FILE, STATUS_SUCCESS, UNICODE_STRING,
};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ATTRIBUTE_SECURITY_INFORMATION, BACKUP_SECURITY_INFORMATION, DACL_SECURITY_INFORMATION,
    GROUP_SECURITY_INFORMATION, GetSecurityDescriptorLength, LABEL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PROTECTED_SACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SACL_SECURITY_INFORMATION,
    SCOPE_SECURITY_INFORMATION, UNPROTECTED_DACL_SECURITY_INFORMATION,
    UNPROTECTED_SACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_ID_INFO,
    FILE_LIST_DIRECTORY, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_EA,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STREAM_INFO, FILE_TRAVERSE,
    FileAttributeTagInfo, FileBasicInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
    FileIdInfo, FileStreamInfo, FindClose, FindFirstFileW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
    MAXIMUM_REPARSE_DATA_BUFFER_SIZE, READ_CONTROL, ReOpenFile, SYNCHRONIZE, VOLUME_NAME_DOS,
    VOLUME_NAME_GUID, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
use windows_sys::Win32::System::SystemServices::{
    ACCESS_SYSTEM_SECURITY, FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS,
};

use super::{
    Entry, FileId, IdScheme, IdentityChanged, Kind, Stat, append_resolved_ancestors, verify,
};
use crate::attributes::{ExtendedAttributes, MetadataNote, RawAttribute};
use crate::descriptor;
use crate::dirinfo;
use crate::mode::{ModeKind, windows_mode};
use crate::reparse::{
    EntryClass, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_WOF, Link, classify, parse_link,
    recorded_attributes,
};
use crate::streams;
use crate::winattrs::{self, WindowsAttributes};

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const DIRECTORY_BUFFER_WORDS: usize = 8192;
/// Room for one `FILE_FULL_DIR_INFO` with the longest name, 255 UTF-16 units.
const ENTRY_BUFFER_WORDS: usize = 128;
const INITIAL_EA_BUFFER_BYTES: usize = 1024;
// The 1 MiB ceiling leaves ample room for NTFS's 64 KiB of EAs. If another
// filesystem needs more, the caller warns about incomplete metadata instead
// of accepting a partial list from STATUS_BUFFER_OVERFLOW.
const MAX_EA_BUFFER_BYTES: usize = 1 << 20;
const INITIAL_STREAM_BUFFER_BYTES: usize = 1024;
const MAX_STREAM_BUFFER_BYTES: usize = 1 << 24;
const INITIAL_FINAL_PATH_UNITS: usize = 512;
const FILESYSTEM_NAME_UNITS: usize = 64;
const LEGACY_ID_FILESYSTEMS: [&str; 3] = ["FAT", "FAT32", "exFAT"];
/// Read the final component's directory entry, including for a junction.
pub fn entry_name(path: &[u16]) -> Option<Vec<u16>> {
    let mut path = hodd_vss::path::verbatim_disk_path(path)?;
    path.push(0);
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: path is NUL-terminated and data is writable for the duration of the call.
    let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the successful search returned a live handle owned by this call.
    unsafe { FindClose(handle) };
    let len = data.cFileName.iter().position(|&unit| unit == 0)?;
    Some(data.cFileName[..len].to_vec())
}

// The portable parser's offsets must match the real structure.
const _: () = {
    assert!(
        std::mem::offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset) == dirinfo::NEXT_ENTRY_OFFSET
    );
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileAttributes) == dirinfo::FILE_ATTRIBUTES);
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength) == dirinfo::FILE_NAME_LENGTH);
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) == dirinfo::FILE_NAME);
};

const _: () = {
    assert!(std::mem::offset_of!(FILE_STREAM_INFO, NextEntryOffset) == 0);
    assert!(std::mem::offset_of!(FILE_STREAM_INFO, StreamNameLength) == 4);
    assert!(std::mem::offset_of!(FILE_STREAM_INFO, StreamSize) == 8);
    assert!(
        std::mem::offset_of!(FILE_STREAM_INFO, StreamAllocationSize)
            == streams::STREAM_ALLOCATION_SIZE
    );
    assert!(std::mem::offset_of!(FILE_STREAM_INFO, StreamName) == streams::STREAM_NAME);
};

/// What one walk's stats share: the security-descriptor privilege fallback (restic's
/// `lowerPrivileges`). No other walk sees it, so one walk's privilege failure does not lower
/// another's reads.
#[derive(Debug, Default)]
pub struct WalkState {
    /// SACL access failed with a privilege error: SDs are read without the SACL from
    /// then on.
    low: AtomicBool,
    /// The walk switched to SACL-less reads and the caller has not taken that yet. Kept
    /// here rather than on the stat result, so a stat that fails after the switch, or an
    /// entry dropped after it, cannot lose the one warning.
    unreported: AtomicBool,
    /// Why the last path stat could not look up the entry's recall attribute, not taken yet.
    /// Here because the root's listing can fail after its stat, and the stat's own notes are
    /// reported only with a node.
    recall_unchecked: Mutex<Option<String>>,
}

impl WalkState {
    /// Problems to report even if the entry just stat'ed is dropped, each returned once: the
    /// switch to SACL-less reads, and a root's recall attribute that was not looked up.
    pub fn take_notes(&self) -> Vec<MetadataNote> {
        let dropped = self.unreported.swap(false, Ordering::Relaxed);
        let unchecked = self
            .recall_unchecked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        dropped
            .then_some(MetadataNote::SaclDropped)
            .into_iter()
            .chain(unchecked.map(MetadataNote::RecallUnchecked))
            .collect()
    }
}

/// An opened directory: children are stat'ed and opened relative to its handle.
#[derive(Debug, Clone)]
pub struct Dir(Arc<File>);

fn path_open(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | flags)
        .open(path)
}

/// [`relative::open`] with the exact name that was enumerated.
fn open_relative(parent: &Dir, name: &OsStr, access: u32, options: u32) -> io::Result<File> {
    relative::open(&parent.0, name, access, options, 0)
}

/// The handle to be listed must be a directory that is no link and has no recall attribute
/// ([`EntryClass::Dir`]) and, where it was stat'ed (`expect`),
/// the one stat'ed.
fn listable(f: File, expect: Option<FileId>) -> io::Result<Dir> {
    let st = stat_handle(&f)?;
    match expect {
        Some(expect) => verify(
            expect,
            st.id,
            st.kind == Kind::Dir,
            IdentityChanged::Directory,
        )?,
        None if st.kind != Kind::Dir => {
            return Err(io::Error::other("not a directory that can be listed"));
        }
        None => {}
    }
    Ok(Dir(Arc::new(f)))
}

/// Opens a directory by path (a root, a crossed mount's target). `expect` is the id its
/// path stat saw; only a volume root as a backup root has none.
pub fn open_dir(path: &Path, expect: Option<FileId>) -> io::Result<Dir> {
    listable(
        path_open(
            path,
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            0,
        )?,
        expect,
    )
}

pub fn open_dir_at(parent: &Dir, name: &OsStr, expect: FileId) -> io::Result<Dir> {
    listable(
        open_relative(
            parent,
            name,
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_DIRECTORY_FILE,
        )?,
        Some(expect),
    )
}

pub fn read_dir(dir: &Dir) -> io::Result<Vec<Entry>> {
    // u64 elements: FILE_FULL_DIR_INFO needs 8-byte alignment.
    let mut buf = vec![0u64; DIRECTORY_BUFFER_WORDS];
    read_dir_with_buffer(dir, &mut buf)
}

fn read_dir_with_buffer(dir: &Dir, buf: &mut [u64]) -> io::Result<Vec<Entry>> {
    let bytes_len = size_of_val(buf);
    let size = u32::try_from(bytes_len).map_err(io::Error::other)?;
    let mut names = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is writable for `size` bytes and suitably aligned.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.0.as_raw_handle(),
                class,
                buf.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if is_os_error(&e, ERROR_NO_MORE_FILES) {
                return Ok(names);
            }
            return Err(e);
        }
        class = FileFullDirectoryInfo;
        // SAFETY: plain bytes view of the initialised u64 buffer.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_len) };
        let batch = dirinfo::parse_entries(bytes)
            .ok_or_else(|| io::Error::other("malformed directory information"))?;
        names.extend(batch.into_iter().map(|(n, attributes)| Entry {
            name: OsString::from_wide(&n),
            recall_on_open: attributes & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0,
        }));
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

/// The handle's [`FileId`]: the 128-bit `FILE_ID_INFO`, or the legacy 64-bit index only
/// where the query is unsupported and the volume is FAT or exFAT, which have no 128-bit id.
/// Anywhere else (ReFS above all, whose legacy index collapses ids it cannot map) a failed
/// query is an error, not a fallback, so one file never gets ids of two schemes.
fn file_id(f: &File, bh: &BY_HANDLE_FILE_INFORMATION) -> io::Result<FileId> {
    match info_ex::<FILE_ID_INFO>(f, FileIdInfo) {
        Ok(info) => Ok(FileId {
            volume: info.VolumeSerialNumber,
            index: u128::from_le_bytes(info.FileId.Identifier),
            scheme: IdScheme::Full,
        }),
        Err(e)
            if [
                ERROR_INVALID_PARAMETER,
                ERROR_INVALID_FUNCTION,
                ERROR_NOT_SUPPORTED,
            ]
            .iter()
            .any(|&c| is_os_error(&e, c))
                && legacy_id_volume(f)? =>
        {
            Ok(FileId {
                volume: u64::from(bh.dwVolumeSerialNumber),
                index: (u128::from(bh.nFileIndexHigh) << 32) | u128::from(bh.nFileIndexLow),
                scheme: IdScheme::Legacy,
            })
        }
        Err(e) => Err(e),
    }
}

/// Whether the handle's filesystem is one that has only the legacy 64-bit file index.
/// This is a filesystem capability check. An NTFS test that forces the newer
/// query to fail must still fail closed and cannot stand in for FAT media.
fn legacy_id_volume(f: &File) -> io::Result<bool> {
    let mut name = [0u16; FILESYSTEM_NAME_UNITS];
    // SAFETY: only the filesystem-name buffer is requested, sized as passed.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            u32::try_from(name.len()).map_err(io::Error::other)?,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let fs = OsString::from_wide(&name[..len]);
    Ok(LEGACY_ID_FILESYSTEMS
        .iter()
        .any(|known| fs.eq_ignore_ascii_case(known)))
}

/// The capability flags of the handle's volume.
fn volume_flags(f: &File) -> io::Result<u32> {
    let mut flags = 0u32;
    // SAFETY: only the flags are requested, into a live local.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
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

fn read_link(f: &File) -> io::Result<Link> {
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
    parse_link(&buf).ok_or_else(|| io::Error::other("unparseable reparse buffer"))
}

fn reparse_tag(f: &File, attrs: u32) -> io::Result<Option<u32>> {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(None);
    }
    let t: FILE_ATTRIBUTE_TAG_INFO = info_ex(f, FileAttributeTagInfo)?;
    Ok(Some(t.ReparseTag))
}

/// A handle's attribute word. `0x40000` there is `FILE_ATTRIBUTE_EA`, not the recall
/// attribute it is in enumeration, and restore has no use for it (EAs travel separately).
fn handle_attributes(raw: u32) -> u32 {
    raw & !FILE_ATTRIBUTE_RECALL_ON_OPEN
}

fn stat_handle(f: &File) -> io::Result<Stat> {
    stat_basic(f, false).map(|(st, ..)| st)
}

/// `recall_on_open` is the enumeration's hint for the entry ([`classify`]).
/// The attributes returned are the ones to record ([`recorded_attributes`]).
fn stat_basic(f: &File, recall_on_open: bool) -> io::Result<(Stat, FILE_BASIC_INFO, u32)> {
    let basic: FILE_BASIC_INFO = info_ex(f, FileBasicInfo)?;
    let bh = by_handle(f)?;
    let attrs = handle_attributes(basic.FileAttributes);
    let tag = reparse_tag(f, attrs)?;
    let class = classify(attrs, tag, recall_on_open);
    let recorded = recorded_attributes(attrs, &class);
    let (kind, mode_kind) = match class {
        EntryClass::Dir => (Kind::Dir, ModeKind::Dir),
        EntryClass::File => (Kind::File, ModeKind::File),
        EntryClass::FilterFile(t) => (Kind::FilterFile(t), ModeKind::File),
        EntryClass::OpaqueDir(why) => (Kind::OpaqueDir(why), ModeKind::Dir),
        EntryClass::MetadataOnly(why) => (Kind::MetadataOnly(why), ModeKind::File),
        EntryClass::Symlink => {
            let link = read_link(f)?;
            (
                Kind::Symlink(PathBuf::from(OsString::from_wide(&link.target))),
                ModeKind::Symlink,
            )
        }
        EntryClass::MountPoint { recall } => {
            let link = read_link(f)?;
            (
                Kind::MountPoint {
                    target: PathBuf::from(OsString::from_wide(&link.target)),
                    is_volume_mount: link.is_volume_mount,
                    recall,
                },
                ModeKind::Symlink,
            )
        }
    };
    let size = (u64::from(bh.nFileSizeHigh) << 32) | u64::from(bh.nFileSizeLow);
    let st = Stat {
        size: if matches!(kind, Kind::File | Kind::FilterFile(_)) {
            size
        } else {
            0
        },
        kind,
        mtime: None,
        ctime: None,
        id: file_id(f, &bh)?,
        mode: windows_mode(mode_kind, attrs),
        uid: None,
        gid: None,
        user: None,
        group: None,
        links: u64::from(bh.nNumberOfLinks),
        win: WindowsAttributes::default(),
        xattrs: ExtendedAttributes::default(),
        notes: Vec::new(),
    };
    Ok((st, basic, recorded))
}

// ---- Windows metadata for the node ----------------------------------------

/// restic's `highBackupSecurityFlags` (`internal/fs/sd_windows.go`).
const HIGH_SECURITY_INFO: u32 = OWNER_SECURITY_INFORMATION
    | GROUP_SECURITY_INFORMATION
    | DACL_SECURITY_INFORMATION
    | SACL_SECURITY_INFORMATION
    | LABEL_SECURITY_INFORMATION
    | ATTRIBUTE_SECURITY_INFORMATION
    | SCOPE_SECURITY_INFORMATION
    | BACKUP_SECURITY_INFORMATION
    | PROTECTED_DACL_SECURITY_INFORMATION
    | PROTECTED_SACL_SECURITY_INFORMATION
    | UNPROTECTED_DACL_SECURITY_INFORMATION
    | UNPROTECTED_SACL_SECURITY_INFORMATION;

/// restic's `lowBackupSecurityFlags`: of the SACL only label, attribute and scope entries.
const LOW_SECURITY_INFO: u32 = OWNER_SECURITY_INFORMATION
    | GROUP_SECURITY_INFORMATION
    | DACL_SECURITY_INFORMATION
    | LABEL_SECURITY_INFORMATION
    | ATTRIBUTE_SECURITY_INFORMATION
    | SCOPE_SECURITY_INFORMATION
    | PROTECTED_DACL_SECURITY_INFORMATION
    | UNPROTECTED_DACL_SECURITY_INFORMATION;

/// What [`recorded_descriptor`] reads again. Asking for label, attribute and scope parts too was
/// seen to lose the marks it is after. Which of them does it is not known.
const ACCESS_INFO: u32 =
    OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;

/// What the metadata handle was opened with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SdAccess {
    /// `READ_CONTROL | ACCESS_SYSTEM_SECURITY | FILE_READ_EA`: full SD and EAs.
    High,
    /// `READ_CONTROL | FILE_READ_EA`: SD without SACL, EAs. `sacl_denied`: this entry's own
    /// open with SACL access was denied, rather than the walk lacking the privilege.
    Low { sacl_denied: bool },
    /// `FILE_READ_ATTRIBUTES` only: neither.
    None,
}

/// Whether `e` carries exactly the Win32 error `code`. A custom error has no raw code and
/// never matches.
fn is_os_error(e: &io::Error, code: u32) -> bool {
    e.raw_os_error()
        .is_some_and(|raw| raw.cast_unsigned() == code)
}

/// A Win32 error code as an `io::Error`, carrying the code bit for bit.
fn win32_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code.cast_signed())
}

/// Opens the metadata handle with as much access as the process gets. With
/// SeBackupPrivilege and backup intent (both open paths use it) `READ_CONTROL`,
/// `ACCESS_SYSTEM_SECURITY` and `FILE_READ_EA` are granted regardless of the DACL.
///
/// Once SACL access fails with `ERROR_PRIVILEGE_NOT_HELD`, SDs are read without the SACL
/// for the rest of the walk (`policy`), like restic's `lowerPrivileges`. The switch is
/// recorded on `policy` for the walker to report, not in `notes`. `ERROR_ACCESS_DENIED`
/// lowers this entry only, and the result says so.
fn open_meta(
    open: &dyn Fn(u32) -> io::Result<File>,
    policy: &WalkState,
    notes: &mut Vec<MetadataNote>,
) -> io::Result<(File, SdAccess)> {
    let base = FILE_READ_ATTRIBUTES | FILE_READ_EA | READ_CONTROL;
    let mut sacl_denied = false;
    if !policy.low.load(Ordering::Relaxed) {
        match open(base | ACCESS_SYSTEM_SECURITY) {
            Ok(f) => return Ok((f, SdAccess::High)),
            Err(e) if is_os_error(&e, ERROR_PRIVILEGE_NOT_HELD) => {
                if !policy.low.swap(true, Ordering::Relaxed) {
                    policy.unreported.store(true, Ordering::Relaxed);
                }
            }
            // restic: retry without the SACL, but don't switch for good (removable media
            // report access denied instead of a privilege error).
            Err(e) if is_os_error(&e, ERROR_ACCESS_DENIED) => sacl_denied = true,
            Err(e) => return Err(e),
        }
    }
    match open(base) {
        Ok(f) => Ok((f, SdAccess::Low { sacl_denied })),
        Err(e) if is_os_error(&e, ERROR_ACCESS_DENIED) => {
            let f = open(FILE_READ_ATTRIBUTES)?;
            notes.push(MetadataNote::AccessDenied);
            Ok((f, SdAccess::None))
        }
        Err(e) => Err(e),
    }
}

/// The self-relative security descriptor via `GetSecurityInfo` on the handle. `Ok(None)`
/// where the file system has none (`ERROR_NOT_SUPPORTED`, as restic).
fn security_descriptor(f: &File, info: u32) -> io::Result<Option<Vec<u8>>> {
    let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: live handle; only the descriptor out-pointer is requested.
    let rc = unsafe {
        GetSecurityInfo(
            f.as_raw_handle(),
            SE_FILE_OBJECT,
            info,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut psd,
        )
    };
    if rc == ERROR_NOT_SUPPORTED {
        return Ok(None);
    }
    if rc != 0 {
        return Err(win32_error(rc));
    }
    if psd.is_null() {
        return Ok(None);
    }
    // SAFETY: `psd` is the self-relative descriptor GetSecurityInfo allocated; it is read
    // within its length and freed exactly once.
    let bytes = unsafe {
        let len = GetSecurityDescriptorLength(psd) as usize;
        let bytes = std::slice::from_raw_parts(psd.cast::<u8>(), len).to_vec();
        _ = LocalFree(psd);
        bytes
    };
    Ok(Some(bytes))
}

/// The security descriptor to record: `info`, with the inheritance marks and the order of the
/// DACL that a read of owner, group and DACL alone gives ([`descriptor`]). Restic reads once
/// and lacks the marks for the same objects.
///
/// Reads of a live object can fall on either side of a change, so a pair that does not fit is
/// read once more. After that the descriptor is recorded as `info` gave it, with a note.
/// This includes a split or merged entry. Both reads use the same handle, but
/// Windows does not report which parent it consulted to derive inheritance
/// (or whether it found one). Two agreeing reads cannot detect missing marks
/// or a live parent consulted for a shadow handle. Only the DACL has a second
/// source here. Rebuilding a SACL from a narrower read could lose audit data
/// or turn a missing SACL into an empty one.
fn recorded_descriptor(
    f: &File,
    info: u32,
    notes: &mut Vec<MetadataNote>,
) -> io::Result<Option<Vec<u8>>> {
    let marked = |full: &[u8]| match security_descriptor(f, ACCESS_INFO) {
        Ok(Some(access)) => descriptor::with_inheritance(full, &access).map_err(str::to_owned),
        Ok(None) => Err("no DACL when read by itself".to_owned()),
        Err(e) => Err(format!("DACL not read by itself: {e}")),
    };
    let Some(mut full) = security_descriptor(f, info)? else {
        return Ok(None);
    };
    let mut result = marked(&full);
    if result.is_err()
        && let Ok(Some(again)) = security_descriptor(f, info)
    {
        result = marked(&again);
        full = again;
    }
    Ok(Some(result.unwrap_or_else(|why| {
        notes.push(MetadataNote::Inheritance(why));
        full
    })))
}

/// Extended attributes via `NtQueryEaFile` (port of restic's `fgetEA`).
fn extended_attributes(f: &File) -> io::Result<Vec<RawAttribute>> {
    query_extended_attributes(|buf, len| {
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: `buf` is writable for `len` bytes; no EA list, no index.
        let status = unsafe {
            NtQueryEaFile(
                f.as_raw_handle(),
                &raw mut iosb,
                buf.as_mut_ptr().cast::<c_void>(),
                len,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
            )
        };
        (status, iosb.Information)
    })
}

fn query_extended_attributes(
    mut query: impl FnMut(&mut [u32], u32) -> (NTSTATUS, usize),
) -> io::Result<Vec<RawAttribute>> {
    let mut len = INITIAL_EA_BUFFER_BYTES;
    loop {
        // u32 elements: FILE_FULL_EA_INFORMATION needs 4-byte alignment.
        let mut buf = vec![0u32; len / size_of::<u32>()];
        let bytes_len = size_of_val(buf.as_slice());
        let size = u32::try_from(bytes_len).map_err(io::Error::other)?;
        let (status, written) = query(&mut buf, size);
        match status {
            STATUS_NO_EAS_ON_FILE | STATUS_EAS_NOT_SUPPORTED => return Ok(Vec::new()),
            STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL if len < MAX_EA_BUFFER_BYTES => {
                len *= 2;
            }
            s if s < 0 => return Err(nt_error("NtQueryEaFile", s)),
            _ => {
                // SAFETY: plain bytes view of the initialised u32 buffer.
                let bytes =
                    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_len) };
                return bytes
                    .get(..written)
                    .and_then(winattrs::parse_full_ea)
                    .ok_or_else(|| io::Error::other("malformed extended attribute buffer"));
            }
        }
    }
}

/// The raw `FILE_STREAM_INFO` chain of a handle, `None` where it has no streams at all.
fn stream_info(f: &File) -> io::Result<Option<Vec<u8>>> {
    let mut len = INITIAL_STREAM_BUFFER_BYTES;
    loop {
        // u64 elements: FILE_STREAM_INFO needs 8-byte alignment.
        let mut buf = vec![0u64; len / size_of::<u64>()];
        let bytes_len = size_of_val(buf.as_slice());
        let size = u32::try_from(bytes_len).map_err(io::Error::other)?;
        // SAFETY: `buf` is writable for `size` bytes and suitably aligned.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                f.as_raw_handle(),
                FileStreamInfo,
                buf.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        if ok != 0 {
            // SAFETY: plain bytes view of the initialised u64 buffer.
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_len) };
            return Ok(Some(bytes.to_vec()));
        }
        let e = io::Error::last_os_error();
        if is_os_error(&e, ERROR_HANDLE_EOF) {
            return Ok(None);
        }
        let short = is_os_error(&e, ERROR_MORE_DATA) || is_os_error(&e, ERROR_INSUFFICIENT_BUFFER);
        if !short || len >= MAX_STREAM_BUFFER_BYTES {
            return Err(e);
        }
        len *= 2;
    }
}

/// Notes about the alternate data streams of the handle's object, which are not backed up.
/// A failed query is reported unless the volume says it has no named streams.
fn handle_stream_notes(f: &File, wof: bool, object: &str) -> Vec<MetadataNote> {
    match stream_info(f) {
        Ok(None) => Vec::new(),
        Ok(Some(info)) => streams::notes(&info, wof, object),
        Err(_) if volume_flags(f).is_ok_and(|flags| flags & FILE_NAMED_STREAMS == 0) => Vec::new(),
        Err(e) => vec![MetadataNote::StreamsUnchecked(format!("{object}{e}"))],
    }
}

/// [`handle_stream_notes`] for an opened directory. `object` says which object at the
/// reported path it is.
pub fn stream_notes(dir: &Dir, object: &str) -> Vec<MetadataNote> {
    handle_stream_notes(&dir.0, false, object)
}

fn record_timestamp<T>(
    value: Option<T>,
    field: &'static str,
    notes: &mut Vec<MetadataNote>,
) -> Option<T> {
    if value.is_none() {
        notes.push(MetadataNote::Timestamp(field));
    }
    value
}

/// Stat plus the Windows node metadata (creation time, attributes, SD, EAs). Like restic,
/// SD and EAs only for files and directories (here also the entries recorded as plain
/// file or directory nodes), not for links. Failures to read SD or EAs are warnings, not
/// errors.
/// `open` opens the metadata handle with no-recall: it never needs the data.
fn stat_full(
    open: &dyn Fn(u32) -> io::Result<File>,
    recall_on_open: bool,
    policy: &WalkState,
) -> io::Result<Stat> {
    let (f, mut st) = stat_open(open, recall_on_open, policy)?;
    let wof = st.kind == Kind::FilterFile(IO_REPARSE_TAG_WOF);
    st.notes.extend(handle_stream_notes(&f, wof, ""));
    Ok(st)
}

/// [`stat_full`] without a look at alternate data streams, and the handle all of it was read
/// from.
fn stat_open(
    open: &dyn Fn(u32) -> io::Result<File>,
    recall_on_open: bool,
    policy: &WalkState,
) -> io::Result<(File, Stat)> {
    let mut notes = Vec::new();
    let (f, access) = open_meta(open, policy, &mut notes)?;
    let (mut st, basic, recorded) = stat_basic(&f, recall_on_open)?;
    let mut win = WindowsAttributes::default();
    st.mtime = record_timestamp(
        filetime_to_system_time(basic.LastWriteTime),
        "mtime",
        &mut notes,
    );
    st.ctime = record_timestamp(
        filetime_to_system_time(basic.ChangeTime),
        "ctime",
        &mut notes,
    );
    win.creation_time = record_timestamp(
        u64::try_from(basic.CreationTime).ok(),
        "creation",
        &mut notes,
    );
    // The per-directory case sensitivity flag is separate from these attributes.
    // We skip that query because stock restic cannot restore it (see winattrs).
    win.file_attributes = Some(recorded);
    // A mount can be emitted as a directory. Read its metadata through the same
    // no-follow handle used for its stat. SD and EA reads on this kind of handle
    // still need runtime verification on Windows.
    let with_sd = matches!(
        st.kind,
        Kind::File
            | Kind::FilterFile(_)
            | Kind::Dir
            | Kind::OpaqueDir(_)
            | Kind::MetadataOnly(_)
            | Kind::MountPoint { recall: false, .. }
    );
    if with_sd && access != SdAccess::None {
        let info = if access == SdAccess::High {
            HIGH_SECURITY_INFO
        } else {
            LOW_SECURITY_INFO
        };
        match recorded_descriptor(&f, info, &mut notes) {
            Ok(sd) => {
                // FAT and exFAT deny SACL access too, but have no SACL to lose. If the
                // volume cannot say, report the loss.
                if sd.is_some()
                    && access == (SdAccess::Low { sacl_denied: true })
                    && volume_flags(&f).map_or(true, |flags| flags & FILE_PERSISTENT_ACLS != 0)
                {
                    notes.push(MetadataNote::SaclDenied);
                }
                win.security_descriptor = sd;
            }
            Err(e) => notes.push(MetadataNote::SecurityDescriptor(e.to_string())),
        }
        match extended_attributes(&f) {
            Ok(list) => st.xattrs.list = list,
            Err(e) => {
                st.xattrs.incomplete = true;
                notes.push(MetadataNote::ExtendedAttributes(e.to_string()));
            }
        }
    } else if with_sd {
        st.xattrs.incomplete = true;
    }
    st.win = win;
    st.notes = notes;
    Ok((f, st))
}

/// A directory above a root, held open by the handle its metadata was read from.
#[derive(Debug)]
pub struct Pinned(File);

/// Opens with the right to pass through the directory, or without it where that is denied. A
/// process with the usual bypass of traverse checks can still open names below.
fn with_traverse(open: impl Fn(u32) -> io::Result<File>, access: u32) -> io::Result<File> {
    match open(access | FILE_TRAVERSE) {
        Err(e) if is_os_error(&e, ERROR_ACCESS_DENIED) => open(access),
        opened => opened,
    }
}

/// Opens the root directory of a drive (for a `subst` drive, the directory it stands for).
/// `None` if it is no plain directory.
///
/// Its stat has the mode and the times only, as stock restic records a volume root. The rest
/// belongs to the volume: with its attributes, a folder restored in its place would be hidden
/// and a system folder.
pub fn pin_top(path: &Path) -> io::Result<Option<(Pinned, Stat)>> {
    check_shadow_ancestors(path)?;
    let f = with_traverse(
        |access| path_open(path, access, FILE_FLAG_OPEN_NO_RECALL),
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
    )?;
    let (mut st, basic, _) = stat_basic(&f, false)?;
    if st.kind != Kind::Dir {
        return Ok(None);
    }
    st.mtime = filetime_to_system_time(basic.LastWriteTime);
    st.ctime = filetime_to_system_time(basic.ChangeTime);
    Ok(Some((Pinned(f), st)))
}

/// Opens the directory `name` in `parent` and reads its metadata from that same handle.
/// `None` if it is a link, an entry only partly present, or no directory. Where an open is
/// repeated with less access, the object that open found is judged from the start.
///
/// The name comes from a configured path, so it is matched as Win32 matches one.
pub fn pin_at(
    parent: &Pinned,
    name: &OsStr,
    policy: &WalkState,
) -> io::Result<Option<(Pinned, Stat)>> {
    let open = |access| {
        relative::open(
            &parent.0,
            name,
            access,
            FILE_OPEN_NO_RECALL,
            OBJ_CASE_INSENSITIVE,
        )
    };
    let (f, st) = stat_open(&|access| with_traverse(open, access), false, policy)?;
    Ok((st.kind == Kind::Dir).then_some((Pinned(f), st)))
}

/// The enumeration's `FILE_ATTRIBUTE_RECALL_ON_OPEN` for a path's final component, asked of
/// the directory that lists it. False for the root of a volume, which none lists (so for every
/// crossed mount's target).
///
/// The directory is opened with backup intent, so one that denies listing can still be asked
/// under SeBackupPrivilege, which `FindFirstFileW` does not promise. Links are followed: a live
/// root may be reached through a junction. If the directory is itself only partly present, the
/// query can make its provider fetch entries, as opening the root by name can. No-recall is no
/// documented guarantee against that.
fn enumerated_recall(path: &Path) -> io::Result<bool> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let Some((dir, name)) = dirinfo::listed_in(&wide) else {
        return Ok(false);
    };
    let dir = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | SYNCHRONIZE)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL)
        .open(PathBuf::from(OsString::from_wide(dir)))?;
    let mut name = name.to_vec();
    let name_bytes = u16::try_from(size_of_val(name.as_slice()))
        .map_err(|_| io::Error::other("name too long"))?;
    // Matched as Win32 matches names: any case, and a short name too. A configured root holds
    // no wildcard (`hodd_vss::path::parse`).
    let name = UNICODE_STRING {
        Length: name_bytes,
        MaximumLength: name_bytes,
        Buffer: name.as_mut_ptr(),
    };
    // u64 elements: FILE_FULL_DIR_INFO needs 8-byte alignment.
    let mut buf = [0u64; ENTRY_BUFFER_WORDS];
    let size = u32::try_from(size_of_val(&buf)).map_err(io::Error::other)?;
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: the handle is live and synchronous, `buf` is writable for `size` bytes and
    // aligned, and `name` and the units it points to outlive the call.
    let status = unsafe {
        NtQueryDirectoryFile(
            dir.as_raw_handle(),
            std::ptr::null_mut(),
            None,
            std::ptr::null(),
            &raw mut iosb,
            buf.as_mut_ptr().cast::<c_void>(),
            size,
            FileFullDirectoryInformation,
            1,
            &raw const name,
            1,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(nt_error("NtQueryDirectoryFile", status));
    }
    // SAFETY: plain bytes view of the initialised u64 buffer.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size_of_val(&buf)) };
    let attributes = bytes
        .get(..iosb.Information)
        .and_then(dirinfo::parse_entries)
        .and_then(|entries| entries.first().map(|(_, attributes)| *attributes))
        .ok_or_else(|| io::Error::other("malformed directory information"))?;
    Ok(attributes & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0)
}

/// Check the mapped shadow path from the volume down before any lookup of the leaf.
/// Each no-follow open checks one more component. The VSS volume is read-only, so a
/// checked ancestor cannot be replaced between this check and the leaf open. The probe is the
/// one the requester verified the root with, so what it was told to refuse does not get here.
///
/// The enumeration's recall attribute is not looked up for these directories, nor for those
/// recorded above a root ([`pin_at`]): they are passed through or recorded, never listed as
/// part of the backup, and the lookup would itself query the directory above each.
fn check_shadow_ancestors(path: &Path) -> io::Result<()> {
    use hodd_vss::path::{Ancestor, ShadowPath, classify_shadow_path};

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let device_len = match classify_shadow_path(&wide) {
        // Live roots may intentionally be reached through junctions.
        ShadowPath::Live => return Ok(()),
        ShadowPath::Malformed => return Err(io::Error::other("malformed shadow path")),
        ShadowPath::Shadow { device_len } => device_len,
    };
    // Components below the device; the last is the leaf itself, checked by its own open.
    let below = wide[device_len..]
        .split(|&c| c == u16::from(b'\\'))
        .filter(|c| !c.is_empty())
        .count();
    let depth = below.saturating_sub(1);
    let ancestors: Vec<_> = path.ancestors().skip(1).take(depth).collect();
    for ancestor in ancestors.into_iter().rev() {
        let name: Vec<u16> = ancestor.as_os_str().encode_wide().collect();
        if hodd_vss::probe_ancestor(&name)? != Ancestor::Passable {
            return Err(io::Error::other(format!(
                "shadow ancestor is not a directory that can be passed through (a link, or a cloud directory that is not fully local?): {}",
                ancestor.display()
            )));
        }
    }
    Ok(())
}

/// Stats a path (a root, a crossed mount's target), with the recall hint from its parent
/// directory ([`enumerated_recall`]).
///
/// The hint only ever vetoes, so a root is not lost over a failed lookup. The failure is
/// recorded on `policy` where a veto would have kept the entry from being read. An entry that
/// is refused anyway, or whose stat fails, has its own error.
pub fn stat(path: &Path, policy: &WalkState) -> io::Result<Stat> {
    check_shadow_ancestors(path)?;
    // Before the entry is opened: opening it can change what its provider reports.
    let recall = enumerated_recall(path);
    let st = stat_full(
        &|access| path_open(path, access, FILE_FLAG_OPEN_NO_RECALL),
        matches!(recall, Ok(true)),
        policy,
    )?;
    if let Err(e) = recall
        && matches!(st.kind, Kind::Dir | Kind::File | Kind::FilterFile(_))
    {
        *policy
            .recall_unchecked
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(e.to_string());
    }
    Ok(st)
}

/// Stats the child `name` of `parent`; `recall_on_open` is its enumeration's hint.
pub fn stat_at(
    parent: &Dir,
    name: &OsStr,
    recall_on_open: bool,
    policy: &WalkState,
) -> io::Result<Stat> {
    stat_full(
        &|access| open_relative(parent, name, access, FILE_OPEN_NO_RECALL),
        recall_on_open,
        policy,
    )
}

/// Checks that an opened handle is still the stat'ed file and still classifies as it did:
/// one read as is ([`EntryClass::File`]) when `filter` is `None`, else a file under exactly
/// that filter tag. A class change is an entry error, so content is
/// never read from a raw reparse stream or a placeholder that appeared after the stat.
/// Only the handle's recall attribute is seen here: an enumeration-only
/// `RECALL_ON_OPEN` that appeared after the stat is not.
///
/// Nothing looks at the recall attribute again when the read ends, although a live file has a
/// provider that could remove its local data meanwhile. hodd relies on the provider acquiring
/// exclusive access before dehydration, which Microsoft requires of it (without that, "data
/// corruption can occur"). The recommended share-none open conflicts with this handle's read
/// access. This rests on the documentation, not on a test. A look at the end would add
/// little: a recall attribute there does not say which bytes were returned, data removed and
/// fetched again leaves none, and failing the file could discard a good copy of it.
fn check_file(f: &File, expect: FileId, filter: Option<u32>) -> io::Result<()> {
    let bh = by_handle(f)?;
    verify(
        expect,
        file_id(f, &bh)?,
        bh.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0,
        IdentityChanged::File,
    )?;
    let attrs = handle_attributes(bh.dwFileAttributes);
    let class = classify(attrs, reparse_tag(f, attrs)?, false);
    let expected = match filter {
        None => EntryClass::File,
        Some(tag) => EntryClass::FilterFile(tag),
    };
    if class == expected {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "file changed class between stat and open (now {class})"
        )))
    }
}

/// Checks the no-follow handle, then for a filter-backed file reopens that same object
/// without `FILE_FLAG_OPEN_REPARSE_POINT`, so the filter serves the logical bytes, and
/// checks the reopened handle again. `ReOpenFile` does no name lookup, so it cannot land on
/// another object. A missing filter fails the reopen: a counted error, never a raw read.
fn content(f: File, expect: FileId, filter: Option<u32>) -> io::Result<File> {
    check_file(&f, expect, filter)?;
    if filter.is_none() {
        return Ok(f);
    }
    reopen_content(&f, expect, filter)
}

fn reopen_content(f: &File, expect: FileId, filter: Option<u32>) -> io::Result<File> {
    // SAFETY: `f` is a live handle for the call; the result is checked before use.
    let handle = unsafe {
        ReOpenFile(
            f.as_raw_handle(),
            FILE_GENERIC_READ,
            SHARE_ALL,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_SEQUENTIAL_SCAN,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile succeeded, so `handle` is an owned, open file handle.
    let reopened = unsafe { File::from_raw_handle(handle) };
    check_file(&reopened, expect, filter)?;
    Ok(reopened)
}

/// Opens for reading by path and checks the opened file is the one that was enumerated.
/// `filter` is the data-transparent tag the stat saw ([`Kind::FilterFile`]), if any.
pub fn open(path: &Path, expect: FileId, filter: Option<u32>) -> io::Result<File> {
    content(
        path_open(path, FILE_GENERIC_READ, FILE_FLAG_SEQUENTIAL_SCAN)?,
        expect,
        filter,
    )
}

/// Opens `name` relative to `parent` for reading; same checks as [`open`].
pub fn open_at(
    parent: &Dir,
    name: &OsStr,
    expect: FileId,
    filter: Option<u32>,
) -> io::Result<File> {
    content(
        open_relative(
            parent,
            name,
            FILE_GENERIC_READ,
            FILE_NON_DIRECTORY_FILE | FILE_SEQUENTIAL_ONLY,
        )?,
        expect,
        filter,
    )
}

fn open_for_identity(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn identity(path: &Path) -> io::Result<FileId> {
    let f = open_for_identity(path)?;
    file_id(&f, &by_handle(&f)?)
}

/// Volume and file id of a drive-absolute path, opened by its verbatim spelling and following links.
pub fn path_identity(path: &[u16]) -> io::Result<FileId> {
    let verbatim = hodd_vss::path::verbatim_disk_path(path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not drive-absolute"))?;
    identity(Path::new(&OsString::from_wide(&verbatim)))
}

fn final_path(file: &File, volume_format: u32) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; INITIAL_FINAL_PATH_UNITS];
    loop {
        let capacity =
            u32::try_from(buf.len()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // SAFETY: the file is live and the buffer holds `capacity` UTF-16 code units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buf.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED | volume_format,
            )
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buf.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buf[..len])));
        }
        // The required capacity includes the terminating NUL.
        buf.resize(len + 1, 0);
    }
}

/// Appends the root identity, then identities along the lexical and resolved paths.
pub fn identity_chain(path: &Path, chain: &mut Vec<FileId>) -> io::Result<()> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let parsed = hodd_vss::path::parse(&wide)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let root = open_for_identity(Path::new(&OsString::from_wide(&parsed.verbatim())))?;
    chain.push(file_id(&root, &by_handle(&root)?)?);
    let lexical = parsed.verbatim_ancestors().skip(1).try_for_each(|p| {
        chain.push(identity(Path::new(&OsString::from_wide(&p)))?);
        Ok(())
    });
    // GUID paths give the target volume's ancestry even when it has no drive letter.
    // Use DOS naming for targets such as SMB shares that have no volume GUID path.
    let resolved = final_path(&root, VOLUME_NAME_GUID)
        .or_else(|_| final_path(&root, VOLUME_NAME_DOS))
        .and_then(|resolved| append_resolved_ancestors(chain, &resolved, identity));
    lexical.and(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_traverse_retries_only_the_metadata_access() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let access = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        let calls = std::cell::RefCell::new(Vec::new());
        let directory = with_traverse(
            |mask| {
                calls.borrow_mut().push(mask);
                if mask & FILE_TRAVERSE != 0 {
                    return Err(win32_error(ERROR_ACCESS_DENIED));
                }
                path_open(fixture.path(), mask, FILE_FLAG_OPEN_NO_RECALL)
            },
            access,
        )?;
        assert!(directory.metadata()?.is_dir());
        assert_eq!(calls.into_inner(), [access | FILE_TRAVERSE, access]);
        Ok(())
    }

    // The WOF driver can hide the tag on both handles. Exercise the same reopen
    // and post-open checks directly even when the walk would see a plain file.
    #[test]
    fn reopen_wof_content_checks_identity_and_class() -> anyhow::Result<()> {
        use crate::reparse::IO_REPARSE_TAG_DEDUP;
        use std::io::Read;
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;

        let fixture = hodd_test_fixture::TestDir::new()?;
        let path = fixture.path().join("payload");
        let logical = b"Windows Overlay Filter payload\n".repeat(8192);
        std::fs::write(&path, &logical)?;
        let output = std::process::Command::new("compact.exe")
            .args(["/c", "/exe:xpress4k", "payload"])
            .current_dir(fixture.path())
            .output()?;
        anyhow::ensure!(output.status.success(), "compact failed: {output:?}");

        let original = path_open(&path, FILE_GENERIC_READ, FILE_FLAG_SEQUENTIAL_SCAN)?;
        let stat = stat_handle(&original)?;
        let tag = match stat.kind {
            Kind::File => None,
            Kind::FilterFile(IO_REPARSE_TAG_WOF) => Some(IO_REPARSE_TAG_WOF),
            other => anyhow::bail!("unexpected WOF file class: {other:?}"),
        };
        if tag.is_none() {
            let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: wide is NUL terminated. This small fixture fits in a DWORD.
            let stored = unsafe { GetCompressedFileSizeW(wide.as_ptr(), std::ptr::null_mut()) };
            anyhow::ensure!(
                u64::from(stored) < stat.size,
                "expected WOF compression, got {stored} bytes stored: {output:?}"
            );
        }
        let mut reopened = reopen_content(&original, stat.id, tag)?;
        assert_ne!(reopened.as_raw_handle(), original.as_raw_handle());
        let mut bytes = Vec::new();
        reopened.read_to_end(&mut bytes)?;
        assert_eq!(bytes, logical);
        assert_eq!(stat.size, u64::try_from(bytes.len())?);

        let mut wrong = stat.id;
        wrong.index ^= 1;
        assert!(reopen_content(&original, wrong, tag).is_err());
        assert!(reopen_content(&original, stat.id, Some(IO_REPARSE_TAG_DEDUP)).is_err());
        Ok(())
    }

    /// A denied SACL is reported for each entry it hits and lowers no other entry's read.
    #[test]
    fn denied_sacl_access_is_noted_per_entry() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let policy = WalkState::default();
        for name in ["first", "second"] {
            let path = fixture.path().join(name);
            std::fs::write(&path, b"")?;
            let sacl_requests = std::cell::Cell::new(0);
            let st = stat_full(
                &|access| {
                    if access & ACCESS_SYSTEM_SECURITY != 0 {
                        sacl_requests.set(sacl_requests.get() + 1);
                        return Err(win32_error(ERROR_ACCESS_DENIED));
                    }
                    path_open(&path, access, FILE_FLAG_OPEN_NO_RECALL)
                },
                false,
                &policy,
            )?;
            assert_eq!(sacl_requests.get(), 1, "{name}");
            assert!(st.win.security_descriptor.is_some(), "{name}");
            assert!(
                matches!(st.notes.as_slice(), [MetadataNote::SaclDenied]),
                "{name}: {:?}",
                st.notes
            );
        }
        assert!(policy.take_notes().is_empty());
        Ok(())
    }

    /// Permissions without inheritance marks on disk are recorded with those Windows works
    /// out, also where the SACL is not read. The e2e script covers the read with it. The
    /// fixture needs an elevated process.
    #[test]
    fn permissions_without_marks_on_disk_are_recorded_with_them() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let folder = fixture.path().join("folder");
        hodd_test_fixture::acl::unmarked(&folder)?;

        // Protected and explicit, unprotected and inherited from that folder, and inherited but
        // for one entry, which is last on disk and first where the marks are worked out.
        for (path, expected) in [
            (folder.clone(), (true, vec![false, false])),
            (folder.join("file.txt"), (false, vec![true, true])),
            (folder.join("mixed.txt"), (false, vec![false, true, true])),
        ] {
            // The single read has to show the defect, or the rest proves nothing.
            let f = path_open(&path, READ_CONTROL, FILE_FLAG_OPEN_NO_RECALL)?;
            let single = security_descriptor(&f, LOW_SECURITY_INFO)?.unwrap_or_default();
            assert_eq!(
                descriptor::dacl_marks(&single),
                Some((false, vec![false; expected.1.len()])),
                "{path:?}: this Windows gives the marks at once"
            );
            let st = stat_full(
                &|access| {
                    if access & ACCESS_SYSTEM_SECURITY != 0 {
                        return Err(win32_error(ERROR_PRIVILEGE_NOT_HELD));
                    }
                    path_open(&path, access, FILE_FLAG_OPEN_NO_RECALL)
                },
                false,
                &WalkState::default(),
            )?;
            let sd = st.win.security_descriptor.as_deref().unwrap_or_default();
            assert_eq!(descriptor::dacl_marks(sd), Some(expected), "{path:?}");
            assert!(st.notes.is_empty(), "{path:?}: {:?}", st.notes);
        }
        Ok(())
    }

    /// Inject the enumeration bit separately from the real handle. The same
    /// bit on the handle denotes EAs and must not override the listing.
    #[test]
    fn enumeration_recall_vetoes_local_children() -> anyhow::Result<()> {
        use crate::attributes::Unread;
        let fixture = hodd_test_fixture::TestDir::new()?;
        std::fs::write(fixture.path().join("file"), b"bytes")?;
        std::fs::create_dir(fixture.path().join("folder"))?;
        let parent = open_dir(fixture.path(), None)?;
        let state = WalkState::default();
        let child = |name: &str, recall| stat_at(&parent, OsStr::new(name), recall, &state);
        assert!(matches!(child("file", false)?.kind, Kind::File));
        assert!(matches!(child("folder", false)?.kind, Kind::Dir));
        let skipped = child("file", true)?;
        assert_eq!(skipped.size, 0);
        assert!(matches!(
            skipped.kind,
            Kind::MetadataOnly(Unread::CloudPlaceholder)
        ));
        assert!(matches!(
            child("folder", true)?.kind,
            Kind::OpaqueDir(Unread::CloudPlaceholder)
        ));
        Ok(())
    }

    /// The lookup finds a root's entry by its long and its differently cased name, also through
    /// a parent spelled with links, and asks nothing for a volume root. A failure is an error.
    #[test]
    fn recall_lookup_finds_the_entry_in_its_parent() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let verbatim = |path: &Path| {
            let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            hodd_vss::path::verbatim_disk_path(&wide)
                .map(|wide| PathBuf::from(OsString::from_wide(&wide)))
                .ok_or_else(|| anyhow::anyhow!("{path:?} is not drive-absolute"))
        };
        let target = fixture.path().join("target");
        std::fs::create_dir(&target)?;
        let long = "n".repeat(255);
        std::fs::write(target.join("File"), b"")?;
        std::fs::write(verbatim(&target.join(&long))?, b"")?;
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/j", "junction", "target"])
            .current_dir(fixture.path())
            .output()?;
        anyhow::ensure!(output.status.success(), "mklink /j failed: {output:?}");
        for path in [
            target.clone(),
            target.join("fILE"),
            target.join(&long),
            fixture.path().join("junction").join("File"),
        ] {
            let path = verbatim(&path)?;
            assert!(!enumerated_recall(&path)?, "{path:?}");
            let policy = WalkState::default();
            _ = stat(&path, &policy)?;
            assert!(
                !policy
                    .take_notes()
                    .iter()
                    .any(|note| matches!(note, MetadataNote::RecallUnchecked(_))),
                "{path:?}"
            );
        }
        for missing in ["missing", r"missing\below"] {
            let path = verbatim(&target.join(missing))?;
            assert!(enumerated_recall(&path).is_err(), "{path:?}");
        }
        // No such device: an attempted lookup would fail.
        let device = format!(
            r"{}HarddiskVolumeShadowCopy4294967295\",
            hodd_vss::path::SHADOW_DEVICE_NAMESPACE
        );
        assert!(!enumerated_recall(Path::new(&device))?);
        Ok(())
    }

    #[test]
    fn read_dir_collects_multiple_batches() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let expected = (0..16)
            .map(|index| OsString::from(format!("entry-{index:02}")))
            .collect::<Vec<_>>();
        for name in &expected {
            std::fs::write(fixture.path().join(name), b"")?;
        }

        let dir = open_dir(fixture.path(), None)?;
        let mut buf = [0u64; 64];
        let mut actual = read_dir_with_buffer(&dir, &mut buf)?
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn ea_query_doubles_buffer_on_both_size_statuses() -> anyhow::Result<()> {
        let mut lengths = Vec::new();
        let attrs = query_extended_attributes(|buf, len| {
            assert_eq!(u32::try_from(size_of_val(buf)).ok(), Some(len));
            lengths.push(size_of_val(buf));
            match lengths.len() {
                1 => (STATUS_BUFFER_OVERFLOW, 0),
                2 => (STATUS_BUFFER_TOO_SMALL, 0),
                _ => (STATUS_NO_EAS_ON_FILE, 0),
            }
        })?;
        assert!(attrs.is_empty());
        assert_eq!(
            lengths,
            [
                INITIAL_EA_BUFFER_BYTES,
                INITIAL_EA_BUFFER_BYTES * 2,
                INITIAL_EA_BUFFER_BYTES * 4,
            ]
        );
        Ok(())
    }
}
