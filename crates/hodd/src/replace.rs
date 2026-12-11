//! Durable atomic replacement of a small state file (`status.json`, the password file).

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
    #[cfg_attr(
        windows,
        expect(
            dead_code,
            reason = "Windows has no step after the write-through rename"
        )
    )]
    NotDurable(io::Error),
}

/// Renames `tmp` over `target` (same directory, already written and synced) and makes the
/// new directory entry durable, assuming the directory itself already is: directories the
/// caller just created above it are not synced here.
///
/// Unix: `rename`, then `fsync` of the parent directory.
///
/// Windows: the rename is issued on a handle to `tmp` opened with `FILE_FLAG_WRITE_THROUGH`,
/// which per the `CreateFileW` documentation ("Caching Behavior") makes NTFS flush the
/// metadata a request changes, a rename included, before returning. There is no separate
/// directory flush: `FlushFileBuffers` documents no contract for a directory handle. It uses
/// `FileRenameInfoEx` with POSIX semantics, so a reader holding the old target open (as
/// `hodd status` may) does not block the replacement, as with `std::fs::rename`; where the
/// filesystem rejects that class it retries the legacy `FileRenameInfo` on the same
/// write-through handle, so no path drops write-through (but the legacy rename can fail
/// while a reader holds the target open). Durability on filesystems other than NTFS rests on
/// their own handling of write-through. Not yet run on Windows.
pub fn replace_file(tmp: &Path, target: &Path) -> Result<(), ReplaceError> {
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, target).map_err(ReplaceError::NotPublished)?;
        let dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(dir)
            .and_then(|directory| directory.sync_all())
            .map_err(ReplaceError::NotDurable)
    }
    #[cfg(windows)]
    {
        win::replace(tmp, target).map_err(ReplaceError::NotPublished)
    }
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_WRITE_THROUGH, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileRenameInfo, FileRenameInfoEx, SYNCHRONIZE,
        SetFileInformationByHandle,
    };

    // winbase.h; windows-sys keeps these under a feature we do not otherwise need.
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;

    pub fn replace(tmp: &Path, target: &Path) -> io::Result<()> {
        let target = std::path::absolute(target)?;
        let name: Vec<u16> = target.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .access_mode(DELETE | SYNCHRONIZE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(tmp)?;
        match rename(&file, &name, true) {
            // Codes a filesystem without FileRenameInfoEx returns; Git for Windows retries
            // on the same set.
            Err(err)
                if [
                    ERROR_INVALID_PARAMETER,
                    ERROR_NOT_SUPPORTED,
                    ERROR_INVALID_FUNCTION,
                ]
                .iter()
                .any(|&code| err.raw_os_error() == i32::try_from(code).ok()) =>
            {
                rename(&file, &name, false).map_err(|legacy| {
                    io::Error::new(
                        legacy.kind(),
                        format!("{legacy} (after FileRenameInfoEx failed: {err})"),
                    )
                })
            }
            other => other,
        }
    }

    /// One `SetFileInformationByHandle` rename of `file` to `name` (no NUL terminator).
    fn rename(file: &std::fs::File, name: &[u16], ex: bool) -> io::Result<()> {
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
            if ex {
                (*info).Anonymous.Flags =
                    FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
            } else {
                (*info).Anonymous.ReplaceIfExists = 1;
            }
            (*info).RootDirectory = std::ptr::null_mut();
            (*info).FileNameLength = name_bytes;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                buf.as_mut_ptr().cast::<u8>().add(name_offset).cast::<u16>(),
                name.len(),
            );
        }
        let class = if ex { FileRenameInfoEx } else { FileRenameInfo };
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
