//! Repository password file (docs/design.md §8).
//!
//! `dpapi`: a `CryptProtectData` blob, machine scope, no entropy (Windows only). `plain`:
//! the first line of a text file (tests). Writing goes through a temp file that already
//! has the restrictive ACL (Windows) or mode 0600 (Unix) and is then renamed into place.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::PasswordFormat;

pub fn load(path: &Path, format: PasswordFormat) -> Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading password file {}", path.display()))?;
    let text = match format {
        PasswordFormat::Plain => bytes,
        PasswordFormat::Dpapi => platform::unprotect(&bytes)
            .with_context(|| format!("decrypting password file {}", path.display()))?,
    };
    let text = String::from_utf8(text).context("password is not UTF-8")?;
    let first = text.lines().next().unwrap_or("").to_string();
    if first.is_empty() {
        bail!("password file {} is empty", path.display());
    }
    Ok(first)
}

pub fn store(path: &Path, format: PasswordFormat, password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("empty password");
    }
    let data = match format {
        PasswordFormat::Plain => format!("{password}\n").into_bytes(),
        PasswordFormat::Dpapi => platform::protect(password.as_bytes())?,
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .map_or_else(|| "password".into(), |n| n.to_string_lossy()),
        std::process::id()
    ));
    platform::write_private(&tmp, &data).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

/// Reads one line: a console prompt without echo where possible, else stdin.
pub fn read_new() -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    if tty {
        eprint!("repository password: ");
        _ = std::io::stderr().flush();
    }
    let guard = if tty { platform::echo_off() } else { None };
    let mut line = String::new();
    let r = stdin.lock().read_line(&mut line);
    // Restores echo on Windows; a no-op guard elsewhere.
    #[allow(clippy::drop_non_drop)]
    drop(guard);
    if tty {
        eprintln!();
    }
    r.context("reading password")?;
    let p = line.trim_end_matches(['\r', '\n']).to_string();
    if p.is_empty() {
        bail!("empty password");
    }
    Ok(p)
}

#[cfg(not(windows))]
mod platform {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use anyhow::{Result, bail};

    pub fn unprotect(_blob: &[u8]) -> Result<Vec<u8>> {
        bail!("password-format = \"dpapi\" needs Windows; use \"plain\" for tests")
    }

    pub fn protect(_data: &[u8]) -> Result<Vec<u8>> {
        bail!("password-format = \"dpapi\" needs Windows; use \"plain\" for tests")
    }

    pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        f.sync_all()
    }

    pub struct EchoGuard;

    pub fn echo_off() -> Option<EchoGuard> {
        // No termios without libc; Linux is tests only. Input is echoed.
        None
    }
}

#[cfg(windows)]
mod platform {
    //! DPAPI and an ACL'd create. Unproven until run on Windows.

    use std::ffi::c_void;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    use anyhow::Result;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
        CryptProtectData, CryptUnprotectData,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    /// SYSTEM and Administrators full control, protected (no inheritance).
    const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

    fn blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len())?,
            pbData: data.as_ptr().cast_mut(),
        })
    }

    fn take(out: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned `cbData` bytes at `pbData`, freed below with LocalFree.
        let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        // SAFETY: allocated by DPAPI with LocalAlloc.
        unsafe { LocalFree(out.pbData.cast::<c_void>()) };
        v
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: valid in/out blobs; no entropy, no prompt struct.
        let ok = unsafe {
            CryptProtectData(
                &raw const input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(take(&out))
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: valid in/out blobs.
        let ok = unsafe {
            CryptUnprotectData(
                &raw const input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(take(&out))
    }

    /// Creates `path` (must not exist) with the SYSTEM/Administrators-only DACL already in
    /// place, then writes `data`.
    pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
        let sddl: Vec<u16> = SDDL.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: NUL-terminated SDDL; `sd` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: valid path and security attributes.
        let h: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &raw const sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        let err = std::io::Error::last_os_error();
        // SAFETY: `sd` was allocated by the SDDL conversion.
        unsafe { LocalFree(sd) };
        if h == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        // SAFETY: `h` is a fresh, owned file handle.
        let mut f = unsafe { std::fs::File::from_raw_handle(h) };
        f.write_all(data)?;
        f.sync_all()
    }

    pub struct EchoGuard {
        handle: HANDLE,
        mode: CONSOLE_MODE,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the mode read earlier on the same console handle.
            unsafe { SetConsoleMode(self.handle, self.mode) };
        }
    }

    pub fn echo_off() -> Option<EchoGuard> {
        // SAFETY: plain console API calls on the process's stdin handle.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode: CONSOLE_MODE = 0;
            if GetConsoleMode(handle, &raw mut mode) == 0 {
                return None;
            }
            if SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) == 0 {
                return None;
            }
            Some(EchoGuard { handle, mode })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        store(&p, PasswordFormat::Plain, "s3cret").unwrap();
        assert_eq!(load(&p, PasswordFormat::Plain).unwrap(), "s3cret");
        store(&p, PasswordFormat::Plain, "other").unwrap();
        assert_eq!(load(&p, PasswordFormat::Plain).unwrap(), "other");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_needs_windows() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"x").unwrap();
        assert!(load(&p, PasswordFormat::Dpapi).is_err());
    }
}
