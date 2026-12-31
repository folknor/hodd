//! Linux extended attributes for fixtures: POSIX ACLs, file capabilities and raw names.

use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    io,
    os::unix::{
        ffi::OsStrExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::Command,
};

use crate::namespace::in_new_namespace;

/// The file capability [`file_capability`] sets, as root reads it: `CAP_NET_RAW` in the
/// permitted set and the effective bit, as `setcap cap_net_raw=ep` stores it
/// (`struct vfs_cap_data`, revision 2).
pub const NET_RAW: [u8; 20] = {
    let mut data = [0; 20];
    data[0] = 1;
    data[3] = 2;
    data[5] = 0x20;
    data
};

fn c_path(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_raw(path: &CStr, name: &CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: both strings are NUL-terminated and value is readable for its length.
    check(unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    })
}

/// Sets one attribute, without following a final symlink.
///
/// # Errors
///
/// Returns the system's error.
pub fn set(path: &Path, name: &[u8], value: &[u8]) -> io::Result<()> {
    set_raw(&c_path(path)?, &CString::new(name)?, value)
}

/// The value of the attribute `name` of `path`, whatever its namespace, or `None` without one.
///
/// # Errors
///
/// Returns the system's error.
pub fn get(path: &Path, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    match get_raw(&c_path(path)?, name) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.raw_os_error() == Some(libc::ENODATA) => Ok(None),
        Err(e) => Err(e),
    }
}

fn get_raw(path: &CStr, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 1 << 16];
    // SAFETY: both strings are NUL-terminated and buf is writable for its length.
    let len = unsafe {
        libc::lgetxattr(
            path.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    buf.truncate(usize::try_from(len).map_err(|_| io::Error::last_os_error())?);
    Ok(buf)
}

/// Every attribute of `path` but the `security.*` ones, which the host may add by itself.
///
/// # Errors
///
/// Returns the system's error.
pub fn all(path: &Path) -> io::Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let path = c_path(path)?;
    let mut buf = vec![0u8; 1 << 16];
    // SAFETY: the path is NUL-terminated and buf is writable for its length.
    let len = unsafe { libc::llistxattr(path.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    let names = buf[..usize::try_from(len).map_err(|_| io::Error::last_os_error())?].to_vec();
    names
        .split_inclusive(|&b| b == 0)
        .filter(|name| !name.starts_with(b"security."))
        .map(|name| {
            let name = CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
            Ok((name.to_bytes().to_vec(), get_raw(&path, name)?))
        })
        .collect()
}

/// A POSIX ACL in the kernel's attribute format: owner `rw`, user `uid` and the group `r`.
#[must_use]
pub fn acl_for_user(uid: u32) -> Vec<u8> {
    const NO_ID: u32 = u32::MAX;
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, permissions, id) in [
        (0x01u16, 6u16, NO_ID),
        (0x02, 4, uid),
        (0x04, 4, NO_ID),
        (0x10, 4, NO_ID),
        (0x20, 0, NO_ID),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(permissions.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    acl
}

/// Set to `1` where the kernel refuses this process a file capability, as in a sandbox that
/// allows no ids in a nested user namespace.
pub const NO_CAPABILITIES_VAR: &str = "HODD_TEST_NO_FILE_CAPABILITIES";

/// Gives `path` a file capability for a test that needs one. `false` means that the
/// environment declares it impossible with [`NO_CAPABILITIES_VAR`], and that the kernel did
/// refuse it. Without the declaration a refusal is an error, so no test loses its coverage
/// unnoticed.
///
/// # Errors
///
/// Returns an error if the capability cannot be set, or if the declaration is wrong.
pub fn file_capability(path: &Path) -> io::Result<bool> {
    let set = set_file_capability(path);
    match std::env::var_os(NO_CAPABILITIES_VAR) {
        None => set.map(|()| true).map_err(|e| {
            io::Error::other(format!(
                "cannot set a file capability: {e}. Where the kernel refuses it, set \
                 {NO_CAPABILITIES_VAR}=1 to leave out what needs one"
            ))
        }),
        Some(value) if value != "1" => Err(io::Error::other(format!(
            "{NO_CAPABILITIES_VAR} takes only the value 1"
        ))),
        Some(_) => match set {
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    && get(path, c"security.capability")?.is_none() =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
            Ok(()) => Err(io::Error::other(format!(
                "{NO_CAPABILITIES_VAR} is set, but file capabilities work here"
            ))),
        },
    }
}

/// Gives `path`, owned by this process's user, a file capability. Without the privilege it is
/// set from a new user namespace, which the kernel records in the attribute.
fn set_file_capability(path: &Path) -> io::Result<()> {
    let path = c_path(path)?;
    let name = c"security.capability";
    match set_raw(&path, name, &NET_RAW) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
        done => return done,
    }
    let mut child = Command::new("true");
    _ = in_new_namespace(&mut child);
    // SAFETY: the closure makes one system call and allocates nothing, so it is safe in the
    // child of a threaded process. It runs after the one that enters the namespace.
    let status = unsafe { child.pre_exec(move || set_raw(&path, name, &NET_RAW)) }.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "capability helper: exit {:?}, signal {:?}",
            status.code(),
            status.signal()
        )))
    }
}
