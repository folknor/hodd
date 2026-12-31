//! Opening a file relative to an open directory on Windows, for the source walk and the
//! cache cleanup. What a path resolves to can change between two uses; a handle cannot.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_MR_MID_NOT_FOUND, HANDLE, NTSTATUS, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const OBJECT_ATTRIBUTES_LENGTH: u32 = {
    let size = size_of::<OBJECT_ATTRIBUTES>();
    assert!(size <= u32::MAX as usize);
    #[allow(clippy::cast_possible_truncation)]
    let length = size as u32;
    length
};

/// `NtCreateFile(parent, name)`: no follow, backup intent, synchronous I/O, all sharing.
/// `attributes` say how the name is matched.
///
/// # Errors
///
/// * If `name` is not a single component or could not be opened.
pub fn open(
    parent: &File,
    name: &OsStr,
    access: u32,
    options: u32,
    attributes: u32,
) -> io::Result<File> {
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
        Length: OBJECT_ATTRIBUTES_LENGTH,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &raw const uname,
        Attributes: attributes,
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
        return Err(nt_error("NtCreateFile", status));
    }
    // SAFETY: NtCreateFile succeeded, so `handle` is an owned, open file handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// A failing NTSTATUS as an `io::Error`. `op` names the call.
///
/// This is its Win32 mapping, or, where there is none (`RtlNtStatusToDosError` answers
/// `ERROR_MR_MID_NOT_FOUND`), the status itself in hex, so the original value is not lost.
#[must_use]
pub fn nt_error(op: &str, status: NTSTATUS) -> io::Error {
    // SAFETY: pure conversion function.
    let code = unsafe { RtlNtStatusToDosError(status) };
    if code == ERROR_MR_MID_NOT_FOUND {
        io::Error::other(format!("{op}: NTSTATUS {:#010x}", status.cast_unsigned()))
    } else {
        io::Error::from_raw_os_error(code.cast_signed())
    }
}
