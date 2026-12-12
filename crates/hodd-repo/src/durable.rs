//! Atomic publication and platform-specific durable renames.
//!
//! On Unix a rename is made durable by syncing the directory that holds it afterwards. On
//! Windows a directory has no documented flush (`FlushFileBuffers` states no contract for a
//! directory handle), so the rename itself is issued on a handle opened with
//! `FILE_FLAG_WRITE_THROUGH`, which per the `CreateFileW` documentation ("Caching
//! Behavior") makes NTFS flush the metadata the request changes, a rename included, before
//! returning. Either way the guarantee assumes the containing directory's own entry is
//! already durable: nothing here makes a newly created directory durable on Windows.
//! Durability on filesystems other than NTFS rests on their own handling of write-through.
//! The Windows code has not yet been run on Windows.

#![allow(unsafe_code)]

use std::io;
use std::path::Path;

/// How [`replace_file`] failed: before the new file took the target's name, or after.
#[derive(Debug)]
pub enum ReplaceError {
    /// The target still names the old file (or nothing); the temporary is the caller's to
    /// remove.
    NotPublished(io::Error),
    /// The target names the new file, but syncing its directory failed, so whether the
    /// replacement survives a crash is uncertain. The temporary no longer exists.
    /// Never returned on Windows, which has no step after the write-through rename.
    NotDurable(io::Error),
}

/// Renames `tmp` over `target` and makes the new directory entry durable.
///
/// `tmp` is in the same directory, already written and synced. The guarantee assumes the
/// directory itself is durable: directories the caller just created above it are not
/// synced here. The caller keeps `tmp` at that path,
/// unchanged, until this returns; on Windows the file is opened again by that path.
///
/// Unix: `rename`, then `fsync` of the parent directory.
///
/// Windows: a write-through rename (see the module documentation) with POSIX semantics, so
/// a reader holding the old target open with delete sharing (as `hodd status` may) does not
/// block the replacement; where the filesystem rejects that class it retries the legacy
/// rename on the same write-through handle, which can fail while a reader holds the target
/// open.
///
/// # Errors
///
/// * [`ReplaceError::NotPublished`] if the rename failed.
/// * [`ReplaceError::NotDurable`] if the directory sync after it failed (Unix only).
pub fn replace_file(tmp: &Path, target: &Path) -> Result<(), ReplaceError> {
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, target).map_err(ReplaceError::NotPublished)?;
        sync_dir(target.parent().unwrap_or_else(|| Path::new(".")))
            .map_err(ReplaceError::NotDurable)
    }
    #[cfg(windows)]
    {
        win::replace_by_path(tmp, target).map_err(ReplaceError::NotPublished)
    }
}

/// Syncs `dir` itself (`fsync` of the directory), so the entries created or renamed in it
/// survive a crash. An empty path means the current directory.
///
/// A rename [`replace_file`] reported as [`ReplaceError::NotDurable`] stays visible, so a
/// later reader that is about to rely on it calls this first to confirm it.
///
/// Not on Windows, which documents no flush for a directory (see the module
/// documentation): there the renames this module publishes are write-through instead.
///
/// # Errors
///
/// * If the directory could not be opened or synced.
#[cfg(not(windows))]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::File::open(dir).and_then(|directory| directory.sync_all())
}

/// Publishes `tmp` under a new name without replacing an existing target.
///
/// Returns whether the source name was moved. When linking is the only option, the
/// caller still owns the original name and must remove it before syncing the directory.
#[cfg(not(windows))]
pub(crate) fn publish_noclobber(tmp: &Path, target: &Path) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    match rename_exclusive(tmp, target) {
        Ok(()) => return Ok(true),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) => {}
        Err(err) => return Err(err),
    }

    // Hard links may be unsupported, e.g. on FAT. An ordinary rename would clobber.
    std::fs::hard_link(tmp, target)?;
    Ok(false)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_exclusive(tmp: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let c_path = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))
    };
    let tmp = c_path(tmp)?;
    let target = c_path(target)?;

    // Use the syscall directly to support libc versions without a renameat2 wrapper.
    // SAFETY: both pointers name live, NUL-terminated strings for the duration of the call.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            tmp.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: both pointers name live, NUL-terminated strings for the duration of the call.
    #[cfg(target_vendor = "apple")]
    let result = unsafe { libc::renamex_np(tmp.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };

    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Renames the open, already synced `file` to `target` with a write-through rename (see
/// the module documentation), working on the file object rather than its path, so the file
/// published is the one written even if its temporary name was removed or reused
/// meanwhile. `file` is closed before the rename.
///
/// With `replace` an existing `target` is replaced as by [`replace_file`]. Without it the
/// rename fails with [`io::ErrorKind::AlreadyExists`] if `target` exists, leaving it alone.
///
/// # Errors
///
/// * If the file could not be opened for the rename, or the rename failed.
#[cfg(windows)]
pub(crate) fn publish_file(file: std::fs::File, target: &Path, replace: bool) -> io::Result<()> {
    win::publish(file, target, replace)
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_WRITE_THROUGH, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileRenameInfo, FileRenameInfoEx, ReOpenFile, SYNCHRONIZE,
        SetFileInformationByHandle,
    };

    // winbase.h; windows-sys keeps these under a feature we do not otherwise need.
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    pub(super) fn replace_by_path(tmp: &Path, target: &Path) -> io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .access_mode(DELETE | SYNCHRONIZE)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(tmp)?;
        rename(&file, target, true)
    }

    pub(super) fn publish(file: std::fs::File, target: &Path, replace: bool) -> io::Result<()> {
        // SAFETY: `file` owns a valid handle for the duration of the call.
        let handle = unsafe {
            ReOpenFile(
                file.as_raw_handle(),
                DELETE | SYNCHRONIZE,
                SHARE_ALL,
                FILE_FLAG_WRITE_THROUGH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a fresh, valid handle that nothing else owns.
        let renamer = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
        // The reopened handle holds the same file object; the writer is not needed for the
        // rename.
        drop(file);
        rename(&renamer, target, replace)
    }

    /// Renames the file behind `file` (opened write-through with `DELETE`) to `target`.
    /// Replacing tries `FileRenameInfoEx` with POSIX semantics and falls back to the legacy
    /// class on the codes a filesystem without it returns (Git for Windows retries on the
    /// same set). Not replacing uses the legacy class, whose collision status
    /// (`STATUS_OBJECT_NAME_COLLISION`) is documented for `ReplaceIfExists` false.
    fn rename(file: &std::fs::File, target: &Path, replace: bool) -> io::Result<()> {
        let name = wide_absolute(target)?;
        if !replace {
            return set_rename_info(file, &name, Class::Legacy { replace: false });
        }
        match set_rename_info(file, &name, Class::PosixReplace) {
            Err(err)
                if [
                    ERROR_INVALID_PARAMETER,
                    ERROR_NOT_SUPPORTED,
                    ERROR_INVALID_FUNCTION,
                ]
                .iter()
                .any(|&code| err.raw_os_error() == i32::try_from(code).ok()) =>
            {
                set_rename_info(file, &name, Class::Legacy { replace: true }).map_err(|legacy| {
                    io::Error::new(
                        legacy.kind(),
                        format!("{legacy} (after FileRenameInfoEx failed: {err})"),
                    )
                })
            }
            other => other,
        }
    }

    /// `target` made absolute, as UTF-16 without a NUL terminator. It is not given the
    /// long-path prefix `std::fs::rename` adds, so a target past `MAX_PATH` relies on the
    /// system's long-path support (an open limitation; the path-prefix helpers live in
    /// `hodd_vss::path`, which this crate does not depend on).
    fn wide_absolute(target: &Path) -> io::Result<Vec<u16>> {
        let wide: Vec<u16> = std::path::absolute(target)?
            .as_os_str()
            .encode_wide()
            .collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            ));
        }
        Ok(wide)
    }

    #[derive(Clone, Copy)]
    enum Class {
        PosixReplace,
        Legacy { replace: bool },
    }

    /// One `SetFileInformationByHandle` rename of `file` to `name` (no NUL terminator).
    fn set_rename_info(file: &std::fs::File, name: &[u16], class: Class) -> io::Result<()> {
        let too_long = || io::Error::new(io::ErrorKind::InvalidInput, "path too long");
        let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let size = (name_offset + (name.len() + 1) * 2).max(size_of::<FILE_RENAME_INFO>());
        let size_u32 = u32::try_from(size).map_err(|_| too_long())?;
        let name_bytes = u32::try_from(name.len() * 2).map_err(|_| too_long())?;
        // u64 storage keeps the HANDLE field aligned; zeroed, so the terminator is in place.
        let mut buf = vec![0u64; size.div_ceil(8)];
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: `buf` is zeroed, aligned for FILE_RENAME_INFO and at least `size` bytes,
        // which covers the header and the name plus its terminator at `FileName`.
        unsafe {
            match class {
                Class::PosixReplace => {
                    (*info).Anonymous.Flags =
                        FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
                }
                Class::Legacy { replace } => {
                    (*info).Anonymous.ReplaceIfExists = u8::from(replace);
                }
            }
            (*info).RootDirectory = std::ptr::null_mut();
            (*info).FileNameLength = name_bytes;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast::<u16>(),
                name.len(),
            );
        }
        let class = match class {
            Class::PosixReplace => FileRenameInfoEx,
            Class::Legacy { .. } => FileRenameInfo,
        };
        // SAFETY: the handle is open for the call's duration and `buf` holds `size_u32`
        // initialised bytes laid out as FILE_RENAME_INFO.
        let ok = unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), class, buf.as_ptr().cast(), size_u32)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
