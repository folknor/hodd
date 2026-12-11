//! Repository password file (docs/design.md §8).
//!
//! `dpapi`: a `CryptProtectData` blob, machine scope, no entropy (Windows only). `plain`:
//! a restic-compatible password file. Writing goes through a temp file that already
//! has the restrictive ACL (Windows) or mode 0600 (Unix) and is then renamed into place.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::PasswordFormat;

pub fn load(path: &Path, format: PasswordFormat) -> Result<Vec<u8>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading password file {}", path.display()))?;
    let password = match format {
        PasswordFormat::Plain => {
            let decoded = decode_plain(&bytes)?;
            trim_plain(&decoded).to_vec()
        }
        PasswordFormat::Dpapi => {
            let text = platform::unprotect(&bytes)
                .with_context(|| format!("decrypting password file {}", path.display()))?;
            String::from_utf8(text)
                .context("password is not UTF-8")?
                .lines()
                .next()
                .unwrap_or("")
                .as_bytes()
                .to_vec()
        }
    };
    if password.is_empty() {
        bail!("password file {} is empty", path.display());
    }
    Ok(password)
}

/// Strip the UTF-8 BOM or decode BOM-marked UTF-16. Unmarked bytes pass through.
fn decode_plain(bytes: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    if let Some(bytes) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        return Ok(bytes.into());
    }
    if let Some(bytes) = bytes.strip_prefix(b"\xff\xfe") {
        return Ok(decode_utf16(bytes, true)?.into_bytes().into());
    }
    if let Some(bytes) = bytes.strip_prefix(b"\xfe\xff") {
        return Ok(decode_utf16(bytes, false)?.into_bytes().into());
    }
    Ok(bytes.into())
}

/// Match Go's strings.TrimSpace: invalid UTF-8 stops trimming at either end.
fn trim_plain(bytes: &[u8]) -> &[u8] {
    let Some(first) = bytes.utf8_chunks().next() else {
        return bytes;
    };
    let start = first.valid().len() - first.valid().trim_start().len();
    let bytes = &bytes[start..];
    let Some(last) = bytes.utf8_chunks().last() else {
        return bytes;
    };
    if !last.invalid().is_empty() {
        return bytes;
    }
    let trailing = last.valid().len() - last.valid().trim_end().len();
    &bytes[..bytes.len() - trailing]
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<String> {
    if bytes.len() % 2 != 0 {
        bail!("password file has an incomplete UTF-16 code unit");
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs
        .iter()
        .map(|&pair| {
            if little_endian {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        })
        .collect::<Vec<_>>();
    Ok(std::char::decode_utf16(units)
        .map(|decoded| decoded.unwrap_or(std::char::REPLACEMENT_CHARACTER))
        .collect())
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
    platform::create_private_dir_all(dir)
        .with_context(|| format!("creating password directory {}", dir.display()))?;
    let tmp = loop {
        let tmp = dir.join(format!(".hodd-password.tmp-{}", uuid::Uuid::new_v4()));
        match platform::write_private(&tmp, &data) {
            Ok(()) => break tmp,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("writing {}", tmp.display()));
            }
        }
    };
    if let Err(e) = std::fs::rename(&tmp, path) {
        _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("syncing password directory {}", dir.display()))?;
    Ok(())
}

/// Reads one line from stdin, hiding input when stdin is a console or terminal.
pub fn read_new() -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let guard = if tty {
        let guard = platform::echo_off().context("disabling terminal echo")?;
        eprint!("repository password: ");
        _ = std::io::stderr().flush();
        Some(guard)
    } else {
        None
    };
    let mut line = String::new();
    let r = stdin.lock().read_line(&mut line);
    // Restore terminal echo before ending the interactive stderr prompt. The newline
    // belongs to the prompt, so a log prefix here would interrupt the terminal interaction.
    #[allow(clippy::drop_non_drop)]
    drop(guard);
    if tty {
        _ = writeln!(std::io::stderr().lock());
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
        let result = f.write_all(data).and_then(|()| f.sync_all());
        drop(f);
        if result.is_err() {
            _ = std::fs::remove_file(path);
        }
        result
    }

    pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    pub struct EchoGuard {
        fd: libc::c_int,
        mode: libc::termios,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            // SAFETY: `fd` is stdin and `mode` was read from it before echo was disabled.
            unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.mode) };
        }
    }

    pub fn echo_off() -> Result<EchoGuard> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: `tcgetattr` initializes the termios value on success.
        let mut mode = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: `fd` is stdin and `mode` is a valid writable termios pointer.
        if unsafe { libc::tcgetattr(fd, &mut mode) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut disabled = mode;
        disabled.c_lflag &= !(libc::ECHO | libc::ECHONL);
        // SAFETY: `fd` is stdin and both termios values were initialized by `tcgetattr`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &disabled) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(EchoGuard { fd, mode })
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
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    /// SYSTEM and Administrators full control, protected (no inheritance).
    const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

    fn create_private_dir(path: &Path) -> std::io::Result<()> {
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
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &raw const sa) };
        let err = std::io::Error::last_os_error();
        // SAFETY: `sd` was allocated by the SDDL conversion.
        unsafe { LocalFree(sd) };
        if ok == 0 { Err(err) } else { Ok(()) }
    }

    pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
        if path.as_os_str().is_empty() || path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent().filter(|parent| *parent != path) {
            create_private_dir_all(parent)?;
        }
        match create_private_dir(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
            Err(err) => Err(err),
        }
    }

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
        let result = f.write_all(data).and_then(|()| f.sync_all());
        drop(f);
        if result.is_err() {
            _ = std::fs::remove_file(path);
        }
        result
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

    pub fn echo_off() -> Result<EchoGuard> {
        // SAFETY: plain console API calls on the process's stdin handle.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode: CONSOLE_MODE = 0;
            if GetConsoleMode(handle, &raw mut mode) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(EchoGuard { handle, mode })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new").join("nested").join("pw");
        // `store` creates the missing parent directories.
        store(&p, PasswordFormat::Plain, "s3cret").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"s3cret"
        );
        // A temp file named the old pid-based way must not be clobbered by a later store.
        let stale_tmp = p
            .parent()
            .unwrap()
            .join(format!(".pw.tmp-{}", std::process::id()));
        std::fs::write(&stale_tmp, b"left by earlier run").unwrap();
        store(&p, PasswordFormat::Plain, "other").unwrap();
        assert_eq!(std::fs::read(&stale_tmp).unwrap(), b"left by earlier run");
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"other"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn plain_password_matches_restic_text_file_semantics() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"\xef\xbb\xbf \tsecret\r\n").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"secret"
        );

        std::fs::write(&p, b" first line\nsecond line ").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"first line\nsecond line"
        );

        std::fs::write(
            &p,
            [
                0xff, 0xfe, b's', 0, b'e', 0, b'c', 0, b'r', 0, b'e', 0, b't', 0,
            ],
        )
        .unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"secret"
        );
    }

    #[test]
    fn plain_password_preserves_invalid_utf8_after_trimming() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"\t\xc2\xa0\xff secret \xfe\xe3\x80\x80\r\n").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"\xff secret \xfe"
        );

        std::fs::write(&p, b"\xef\xbb\xbf\t\xf0\x9f ").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"\xf0\x9f"
        );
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
