//! Windows permissions as programs without automatic inheritance write them.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_TOKEN, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, GetKernelObjectSecurity, ImpersonateSelf,
    LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, OBJECT_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    RevertToSelf, SACL_SECURITY_INFORMATION, SE_PRIVILEGE_ENABLED, SE_SECURITY_NAME,
    SecurityImpersonation, SetKernelObjectSecurity, TOKEN_ACCESS_MASK, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::SystemServices::ACCESS_SYSTEM_SECURITY;
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

const LISTS: OBJECT_SECURITY_INFORMATION = DACL_SECURITY_INFORMATION | SACL_SECURITY_INFORMATION;

fn check(ok: windows_sys::core::BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Memory that Windows allocated for the caller to free with `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a call that documents LocalFree, and is freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// `SeSecurityPrivilege` for this thread alone. Tests in other threads must not have it.
struct SecurityPrivilege(PhantomData<*const ()>);

impl SecurityPrivilege {
    fn enable() -> io::Result<Self> {
        // The end of the guard would drop an identity that the thread had before.
        match thread_token(TOKEN_QUERY) {
            Ok(_) => return Err(io::Error::other("the thread already impersonates")),
            Err(e) if e.raw_os_error() == Some(ERROR_NO_TOKEN.cast_signed()) => {}
            Err(e) => return Err(e),
        }
        // SAFETY: no preconditions.
        check(unsafe { ImpersonateSelf(SecurityImpersonation) })?;
        let guard = Self(PhantomData);

        let token = thread_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)?;
        let mut luid = LUID::default();
        // SAFETY: the name is a NUL-terminated constant and luid is writable.
        check(unsafe { LookupPrivilegeValueW(ptr::null(), SE_SECURITY_NAME, &raw mut luid) })?;
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // SAFETY: the token is live, privileges is readable and no previous state is requested.
        check(unsafe {
            AdjustTokenPrivileges(
                token.as_raw_handle(),
                0,
                &raw const privileges,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })?;
        // The call succeeds without assigning a privilege that the account does not hold.
        let assigned = io::Error::last_os_error();
        if assigned.raw_os_error() == Some(ERROR_NOT_ALL_ASSIGNED.cast_signed()) {
            return Err(assigned);
        }
        Ok(guard)
    }
}

impl Drop for SecurityPrivilege {
    fn drop(&mut self) {
        // SAFETY: the guard cannot leave the thread that enable made impersonate.
        if unsafe { RevertToSelf() } == 0 {
            // Whatever ran next would have the wrong token.
            eprintln!("RevertToSelf: {}", io::Error::last_os_error());
            std::process::abort();
        }
    }
}

fn thread_token(access: TOKEN_ACCESS_MASK) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle is always valid and token is writable.
    check(unsafe { OpenThreadToken(GetCurrentThread(), access, 1, &raw mut token) })?;
    // SAFETY: the call succeeded, so token is a handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Opens a file or directory for its lists. Only the open needs the privilege.
fn open(path: &Path, access: u32) -> io::Result<File> {
    let _privilege = SecurityPrivilege::enable()?;
    OpenOptions::new()
        .access_mode(access | READ_CONTROL | ACCESS_SYSTEM_SECURITY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Writes both lists as they are. The calls behind `Set-Acl` work out inheritance marks and write
/// those too. Microsoft advises against this one for files, since it does not do that, which is
/// the point here.
fn write_raw(path: &Path, sddl: &str) -> io::Result<()> {
    let sddl = wide(sddl);
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: sddl is NUL-terminated and descriptor is writable.
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            ptr::null_mut(),
        )
    })?;
    let descriptor = Local(descriptor);
    let file = open(path, WRITE_DAC)?;
    // SAFETY: file and descriptor are live.
    check(unsafe { SetKernelObjectSecurity(file.as_raw_handle(), LISTS, descriptor.0) })
}

/// Both lists as they are on disk, in SDDL.
fn read_raw(path: &Path) -> io::Result<String> {
    let file = open(path, 0)?;
    let mut len = 0;
    // SAFETY: a length of zero asks for the size only.
    let sized = check(unsafe {
        GetKernelObjectSecurity(
            file.as_raw_handle(),
            LISTS,
            ptr::null_mut(),
            0,
            &raw mut len,
        )
    });
    match sized {
        Err(e) if e.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER.cast_signed()) => {}
        Err(e) => return Err(e),
        Ok(()) => return Err(io::Error::other("GetKernelObjectSecurity returned nothing")),
    }
    let bytes = usize::try_from(len).map_err(io::Error::other)?;
    // Words, since a descriptor has to be aligned.
    let mut buf = vec![0u32; bytes.div_ceil(4)];
    // SAFETY: buf is aligned and writable for len bytes.
    check(unsafe {
        GetKernelObjectSecurity(
            file.as_raw_handle(),
            LISTS,
            buf.as_mut_ptr().cast(),
            len,
            &raw mut len,
        )
    })?;
    to_sddl(buf.as_mut_ptr().cast(), LISTS)
}

/// The DACL with the inheritance marks that Windows works out, in SDDL.
fn read_resolved(path: &Path) -> io::Result<String> {
    let path = wide(path);
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: path is NUL-terminated, descriptor is writable and no part is asked for by itself.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    let descriptor = Local(descriptor);
    to_sddl(descriptor.0, DACL_SECURITY_INFORMATION)
}

/// `descriptor` must be a valid one.
fn to_sddl(
    descriptor: PSECURITY_DESCRIPTOR,
    parts: OBJECT_SECURITY_INFORMATION,
) -> io::Result<String> {
    let mut text = ptr::null_mut();
    let mut len = 0;
    // SAFETY: both callers pass a live descriptor that Windows wrote; the rest is writable.
    check(unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            parts,
            &raw mut text,
            &raw mut len,
        )
    })?;
    let owner = Local(text.cast());
    let len = usize::try_from(len).map_err(io::Error::other)?;
    // SAFETY: Windows wrote len units at text, which owner keeps alive.
    let units = unsafe { std::slice::from_raw_parts(text, len) };
    // The length counts the terminator.
    let sddl = String::from_utf16(units).map_err(io::Error::other)?;
    drop(owner);
    Ok(sddl.trim_end_matches('\0').to_owned())
}

/// The flags and the entries of an SDDL list, without its `D:` or `S:`.
fn list(sddl: &str) -> (&str, &str) {
    sddl.split_at(sddl.find('(').unwrap_or(sddl.len()))
}

/// Makes `folder` with a `file.txt`, whose permissions say nothing on disk of their inheritance:
/// not that the folder's are protected, nor that the file's are inherited. A `mixed.txt` has an
/// explicit entry after the inherited ones, which Windows was seen to put first when it works out
/// the marks. The SACL is marked auto-inherited. Needs an elevated process.
///
/// # Errors
///
/// Returns an error if the fixture cannot be made, or does not show what it is for: the lists on
/// disk without the marks, and Windows working them out.
pub fn unmarked(folder: &Path) -> io::Result<()> {
    let file = folder.join("file.txt");
    let mixed = folder.join("mixed.txt");
    fs::create_dir(folder)?;
    fs::write(&file, b"permissions without inheritance marks\n")?;
    fs::write(&mixed, b"one of these permissions is explicit\n")?;

    // Administrators may only modify, so that the folder's entries do not pass for ones inherited
    // from a parent that gives full access. The check at the end tells if they did.
    let audit = "(AU;SA;FR;;;BU)";
    let items = [
        (
            folder,
            "(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;BA)",
            true,
            "(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;BA)",
        ),
        (
            &file,
            "(A;;FA;;;SY)(A;;0x1301bf;;;BA)",
            false,
            "(A;ID;FA;;;SY)(A;ID;0x1301bf;;;BA)",
        ),
        (
            &mixed,
            "(A;;FA;;;SY)(A;;0x1301bf;;;BA)(A;;0x1200a9;;;BA)",
            false,
            "(A;;0x1200a9;;;BA)(A;ID;FA;;;SY)(A;ID;0x1301bf;;;BA)",
        ),
    ];
    for (path, entries, ..) in items {
        write_raw(path, &format!("D:{entries}S:ARAI{audit}"))?;
    }

    for (path, entries, protected, resolved_entries) in items {
        let raw = read_raw(path)?;
        let as_written = raw
            .strip_prefix("D:")
            .and_then(|lists| lists.split_once("S:"))
            .is_some_and(|(dacl, sacl)| {
                let (dacl, sacl) = (list(dacl), list(sacl));
                !dacl.0.contains('P')
                    && !dacl.0.contains("AI")
                    && dacl.1 == entries
                    && sacl.0.contains("AI")
                    && sacl.1 == audit
            });
        if !as_written {
            return Err(io::Error::other(format!(
                "unexpected permissions on disk for {}: {raw}",
                path.display()
            )));
        }
        let resolved = read_resolved(path)?;
        let worked_out = resolved.strip_prefix("D:").is_some_and(|dacl| {
            let dacl = list(dacl);
            dacl.0.contains('P') == protected && dacl.1 == resolved_entries
        });
        if !worked_out {
            return Err(io::Error::other(format!(
                "Windows did not work out the inheritance for {}: {resolved}",
                path.display()
            )));
        }
    }
    Ok(())
}
