//! OS interfaces and child supervision.
//!
//! Windows: workers and hooks are assigned to jobs with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
//! The supervisor owns the non-inheritable job handles. As in design §6.1, std's
//! `Command` starts the child before it can be assigned, so a crash or a descendant
//! spawned in that window can escape containment.
//!
//! Off Windows, supervision can only kill and reap the direct child.

#![allow(unsafe_code)]

use std::io;
use std::process::{Child, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};

const CHILD_POLL: Duration = Duration::from_millis(100);

pub enum ChildStop {
    Deadline,
    Interrupt,
    WaitFailed(io::Error),
}

pub enum ChildOutcome {
    Exited(ExitStatus),
    Stopped {
        reason: ChildStop,
        /// True only when the direct child's exit was observed.
        reaped: io::Result<bool>,
    },
}

/// Polls the child, letting the caller process messages before each poll.
/// Consumes the job guard so descendants are stopped before returning.
pub fn supervise_child(
    child: &mut Child,
    containment: Containment,
    start: Instant,
    limit: Duration,
    reap_timeout: Duration,
    mut before_poll: impl FnMut(),
) -> ChildOutcome {
    let reason = loop {
        before_poll();
        match child.try_wait() {
            Ok(Some(status)) => {
                close_containment(containment);
                return ChildOutcome::Exited(status);
            }
            Ok(None) => {}
            Err(e) => break ChildStop::WaitFailed(e),
        }
        let remaining = limit.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break ChildStop::Deadline;
        }
        if interrupt_requested() {
            break ChildStop::Interrupt;
        }
        sleep(CHILD_POLL.min(remaining));
    };
    close_containment(containment);
    ChildOutcome::Stopped {
        reason,
        reaped: terminate_and_reap(child, reap_timeout),
    }
}

fn close_containment(containment: Containment) {
    #[allow(clippy::drop_non_drop)] // Drop closes the job handle on Windows.
    drop(containment);
}

/// Also used when job assignment fails and there is no guard to close.
pub fn terminate_and_reap(child: &mut Child, timeout: Duration) -> io::Result<bool> {
    let start = Instant::now();
    // A concurrent exit can make kill fail. Confirm exit through try_wait.
    _ = child.kill();
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        sleep(CHILD_POLL.min(remaining));
    }
}

/// Keeps the child contained while alive. Dropping it closes the job on Windows.
pub struct Containment {
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(not(windows))]
pub fn contain(_child: &Child) -> std::io::Result<Containment> {
    Ok(Containment {})
}

/// Privileges are a Windows concept. Off Windows there is nothing to enable, so no name
/// is reported as failed.
#[cfg(not(windows))]
pub fn enable_privileges(names: &[String]) -> Vec<String> {
    let _ = names;
    Vec::new()
}

/// The raw `REG_MULTI_SZ` values of `FilesNotToBackup` (design §4.1). None off Windows.
#[cfg(not(windows))]
pub fn files_not_to_backup() -> std::io::Result<Vec<Vec<u16>>> {
    Ok(Vec::new())
}

/// The host directories host-rooted exclusions hang off (design §4). None off Windows.
#[cfg(not(windows))]
pub fn exclude_host_paths() -> hodd_source::ExcludeHostPaths {
    hodd_source::ExcludeHostPaths::default()
}

#[cfg(windows)]
pub use self::win::{contain, enable_privileges, exclude_host_paths, files_not_to_backup};

#[cfg(windows)]
mod win {
    //! Unproven until run on Windows.

    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::Containment;

    impl Drop for Containment {
        fn drop(&mut self) {
            // SAFETY: the job handle is owned and closed once. Closing terminates the job.
            unsafe { CloseHandle(self.job) };
        }
    }

    pub fn contain(child: &Child) -> std::io::Result<Containment> {
        // SAFETY: default security (not inheritable), unnamed.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let guard = Containment { job };
        // SAFETY: zeroed POD, then the one flag we need.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .map_err(std::io::Error::other)?;
        // SAFETY: `info` is the structure for this information class.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both handles are live.
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == 0 {
            let error = std::io::Error::last_os_error();
            let message = if error.kind() == std::io::ErrorKind::PermissionDenied {
                format!(
                    "AssignProcessToJobObject failed: {error}. If the child inherited a job, \
                     assigning it to hodd's containment job requires nested jobs \
                     (Windows Server 2012 or later)"
                )
            } else {
                format!("AssignProcessToJobObject failed: {error}")
            };
            return Err(std::io::Error::new(error.kind(), message));
        }
        Ok(guard)
    }

    /// Enables the named privileges (`SeBackupPrivilege`, ...) in the process token.
    /// Returns the names that could not be enabled.
    pub fn enable_privileges(names: &[String]) -> Vec<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: pseudo handle of the current process; `token` receives a handle.
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &raw mut token,
            )
        } == 0
        {
            return names.to_vec();
        }
        let mut failed = Vec::new();
        for name in names {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            // SAFETY: NUL-terminated name, valid out-pointer.
            if unsafe { LookupPrivilegeValueW(std::ptr::null(), wide.as_ptr(), &raw mut luid) } == 0
            {
                failed.push(name.clone());
                continue;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: valid token and privileges structure; no previous state requested.
            let ok = unsafe {
                AdjustTokenPrivileges(
                    token,
                    0,
                    &raw const tp,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: reads the thread's last error right after the call.
            if ok == 0 || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
                failed.push(name.clone());
            }
        }
        // SAFETY: owned token handle.
        unsafe { CloseHandle(token) };
        failed
    }

    /// Every value under
    /// `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup` whose type is
    /// `REG_MULTI_SZ` (or `REG_SZ` / `REG_EXPAND_SZ`, read the same way), as raw UTF-16.
    /// A missing key is no entries.
    pub fn files_not_to_backup() -> std::io::Result<Vec<Vec<u16>>> {
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
        };
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_MULTI_SZ, REG_SZ, RegCloseKey,
            RegEnumValueW, RegOpenKeyExW,
        };

        let path: Vec<u16> =
            "SYSTEM\\CurrentControlSet\\Control\\BackupRestore\\FilesNotToBackup\0"
                .encode_utf16()
                .collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: NUL-terminated subkey, valid out-pointer.
        let r =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &raw mut key) };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new());
        }
        if r != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(r as i32));
        }
        let mut out = Vec::new();
        let mut result = Ok(());
        for index in 0u32.. {
            // Value names are at most 16,383 characters; data is read in a generous buffer
            // and retried larger on ERROR_MORE_DATA.
            let mut name = vec![0u16; 16_384];
            let mut data = vec![0u8; 64 * 1024];
            let r = loop {
                let mut name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
                let mut data_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
                let mut kind = 0u32;
                // SAFETY: buffers sized as passed; open key.
                let r = unsafe {
                    RegEnumValueW(
                        key,
                        index,
                        name.as_mut_ptr(),
                        &raw mut name_len,
                        std::ptr::null(),
                        &raw mut kind,
                        data.as_mut_ptr(),
                        &raw mut data_len,
                    )
                };
                if r == windows_sys::Win32::Foundation::ERROR_MORE_DATA && data.len() < (16 << 20) {
                    data.resize(data.len() * 4, 0);
                    continue;
                }
                if r == ERROR_SUCCESS && matches!(kind, REG_MULTI_SZ | REG_SZ | REG_EXPAND_SZ) {
                    let bytes = data.get(..data_len as usize).unwrap_or(&data);
                    let (pairs, _) = bytes.as_chunks::<2>();
                    out.push(pairs.iter().map(|&c| u16::from_le_bytes(c)).collect());
                }
                break r;
            };
            if r == ERROR_NO_MORE_ITEMS {
                break;
            }
            if r != ERROR_SUCCESS {
                result = Err(std::io::Error::from_raw_os_error(r as i32));
                break;
            }
        }
        // SAFETY: key opened above, closed once.
        unsafe { RegCloseKey(key) };
        result.map(|()| out)
    }

    /// The machine Windows directory, the default profiles directory (the expanded
    /// `ProfileList\ProfilesDirectory` value) and the expanded `ProfileImagePath` of every
    /// registered SID entry under `ProfileList`. A value that cannot be read is left out;
    /// hodd-source keeps only local drive-absolute directories.
    pub fn exclude_host_paths() -> hodd_source::ExcludeHostPaths {
        hodd_source::ExcludeHostPaths {
            system_root: system_windows_directory(),
            profiles_directory: profile_list_value(PROFILE_LIST, "ProfilesDirectory"),
            profile_image_paths: profile_image_paths(),
        }
    }

    const PROFILE_LIST: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList";

    /// `ProfileImagePath` of each subkey of `ProfileList`. An unreadable key is no entries.
    fn profile_image_paths() -> Vec<String> {
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        };

        let path: Vec<u16> = PROFILE_LIST.encode_utf16().chain([0]).collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: NUL-terminated subkey, valid out-pointer.
        let r =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &raw mut key) };
        if r != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut sids = Vec::new();
        for index in 0u32.. {
            // Key names are at most 255 characters.
            let mut name = [0u16; 256];
            let mut len: u32 = 256;
            // SAFETY: buffer of `len` characters; open key; optional outputs null.
            let r = unsafe {
                RegEnumKeyExW(
                    key,
                    index,
                    name.as_mut_ptr(),
                    &raw mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            // ERROR_NO_MORE_ITEMS ends the list; another error ends it early.
            if r != ERROR_SUCCESS {
                break;
            }
            if let Ok(sid) = String::from_utf16(&name[..(len as usize).min(name.len())]) {
                sids.push(sid);
            }
        }
        // SAFETY: key opened above, closed once.
        unsafe { RegCloseKey(key) };
        let mut out = Vec::new();
        for sid in sids {
            let subkey = format!("{PROFILE_LIST}\\{sid}");
            if let Some(path) = profile_list_value(&subkey, "ProfileImagePath")
                && !out.contains(&path)
            {
                out.push(path);
            }
        }
        out
    }

    fn system_windows_directory() -> Option<String> {
        use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

        let mut buf = vec![0u16; 260];
        loop {
            let size = u32::try_from(buf.len()).ok()?;
            // SAFETY: the buffer holds `size` characters.
            let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), size) } as usize;
            if n == 0 {
                return None;
            }
            if n < buf.len() {
                return String::from_utf16(&buf[..n]).ok();
            }
            // Too small: `n` is the required size including the NUL.
            buf.resize(n, 0);
        }
    }

    /// A string value under `HKLM\<subkey>`, with `REG_EXPAND_SZ` expanded.
    fn profile_list_value(subkey: &str, value: &str) -> Option<String> {
        use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
        };

        let key: Vec<u16> = subkey.encode_utf16().chain([0]).collect();
        let value: Vec<u16> = value.encode_utf16().chain([0]).collect();
        let mut buf = vec![0u16; 512];
        loop {
            let mut bytes = u32::try_from(buf.len() * 2).ok()?;
            // SAFETY: NUL-terminated names, a buffer of `bytes` bytes. Without RRF_NOEXPAND
            // a REG_EXPAND_SZ value is expanded and accepted as REG_SZ.
            let r = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &raw mut bytes,
                )
            };
            if r == ERROR_MORE_DATA && buf.len() < 32_768 {
                buf.resize((bytes as usize).div_ceil(2).max(buf.len() * 2), 0);
                continue;
            }
            if r != ERROR_SUCCESS {
                return None;
            }
            let chars = &buf[..(bytes as usize / 2).min(buf.len())];
            let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
            return String::from_utf16(&chars[..end]).ok();
        }
    }
}

pub use self::password_os::{create_private_dir_all, echo_off, protect, unprotect, write_private};

#[cfg(not(windows))]
mod password_os {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use anyhow::{Result, bail};

    pub fn unprotect(_blob: &[u8]) -> Result<zeroize::Zeroizing<Vec<u8>>> {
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
mod password_os {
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
    use zeroize::{Zeroize, Zeroizing};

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

    fn take(out: &CRYPT_INTEGER_BLOB, wipe: bool) -> Vec<u8> {
        let v = if out.cbData == 0 {
            Vec::new()
        } else {
            // SAFETY: DPAPI returned a nonempty buffer of `cbData` bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
            let copy = bytes.to_vec();
            if wipe {
                bytes.zeroize();
            }
            copy
        };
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
        Ok(take(&out, false))
    }

    pub fn unprotect(data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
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
        Ok(Zeroizing::new(take(&out, true)))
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

#[cfg(windows)]
pub fn write_event(
    source: &str,
    id: u32,
    level: crate::eventlog::Level,
    message: &str,
) -> io::Result<()> {
    use crate::eventlog::Level;
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE,
        EVENTLOG_WARNING_TYPE, RegisterEventSourceW, ReportEventW,
    };

    let kind = match level {
        Level::Information => EVENTLOG_INFORMATION_TYPE,
        Level::Warning => EVENTLOG_WARNING_TYPE,
        Level::Error => EVENTLOG_ERROR_TYPE,
    };
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let source: Vec<u16> = source.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated source name; local computer.
    let h = unsafe { RegisterEventSourceW(std::ptr::null(), source.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let strings = [text.as_ptr()];
    // SAFETY: one NUL-terminated insertion string, no raw data, no user SID.
    let ok = unsafe {
        ReportEventW(
            h,
            kind,
            0,
            id,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        )
    };
    let err = (ok == 0).then(std::io::Error::last_os_error);
    // SAFETY: handle from RegisterEventSourceW, released once.
    unsafe { DeregisterEventSource(h) };
    err.map_or(Ok(()), Err)
}

pub use self::interrupt_handler::{
    done as interrupt_done, install as install_interrupt, requested as interrupt_requested,
};

mod interrupt_handler {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, Ordering};

    const IDLE: u8 = 0;
    const ACTIVE: u8 = 1;
    const REQUESTED: u8 = 2;

    static STATE: AtomicU8 = AtomicU8::new(IDLE);
    static REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);

    pub fn requested() -> bool {
        STATE.load(Ordering::SeqCst) == REQUESTED
    }

    // Command dispatch owns one interruptible operation at a time.
    pub fn install() {
        let mut registration = REGISTRATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registration.is_some() {
            return;
        }
        STATE.store(ACTIVE, Ordering::SeqCst);
        match Registration::install() {
            Ok(handler) => *registration = Some(handler),
            Err(err) => {
                STATE.store(IDLE, Ordering::SeqCst);
                log::warn!("could not install the interrupt handler: {err}");
            }
        }
    }

    pub fn done() {
        let mut registration = REGISTRATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        STATE.store(IDLE, Ordering::SeqCst);
        drop(registration.take());
    }

    #[cfg(any(unix, windows))]
    fn request() -> bool {
        match STATE.compare_exchange(ACTIVE, REQUESTED, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) | Err(REQUESTED) => true,
            Err(_) => false,
        }
    }

    #[cfg(unix)]
    struct Registration(Vec<(libc::c_int, libc::sigaction)>);

    #[cfg(unix)]
    impl Registration {
        fn install() -> io::Result<Self> {
            extern "C" fn on_signal(_sig: libc::c_int) {
                request();
            }

            let handler: extern "C" fn(libc::c_int) = on_signal;
            let mut registration = Self(Vec::with_capacity(2));
            // SAFETY: zero-initialize the C structures. Set the handler and mask before
            // registration and supply writable storage for the previous disposition.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                if libc::sigemptyset(&raw mut action.sa_mask) != 0 {
                    return Err(io::Error::last_os_error());
                }
                for sig in [libc::SIGINT, libc::SIGTERM] {
                    let mut previous = std::mem::zeroed::<libc::sigaction>();
                    if libc::sigaction(sig, &raw const action, &raw mut previous) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    registration.0.push((sig, previous));
                }
            }
            Ok(registration)
        }
    }

    #[cfg(unix)]
    impl Drop for Registration {
        fn drop(&mut self) {
            for (sig, previous) in self.0.drain(..).rev() {
                // SAFETY: restore the action returned by sigaction for this signal.
                if unsafe { libc::sigaction(sig, &raw const previous, std::ptr::null_mut()) } != 0 {
                    log::warn!(
                        "could not restore signal {sig}: {}",
                        io::Error::last_os_error()
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
        use std::time::{Duration, Instant};
        use windows_sys::Win32::System::Console::{
            CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        };

        if !request() {
            return 0;
        }
        if matches!(
            kind,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            // Windows ends the process when the handler returns or its deadline expires.
            let start = Instant::now();
            while STATE.load(Ordering::SeqCst) == REQUESTED
                && start.elapsed() < Duration::from_secs(4)
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        1
    }

    #[cfg(windows)]
    struct Registration;

    #[cfg(windows)]
    impl Registration {
        fn install() -> io::Result<Self> {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

            // SAFETY: on_console has the required signature and a static address.
            if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self)
        }
    }

    #[cfg(windows)]
    impl Drop for Registration {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

            // SAFETY: remove the same function registered by install.
            if unsafe { SetConsoleCtrlHandler(Some(on_console), 0) } == 0 {
                log::warn!(
                    "could not remove the console control handler: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    struct Registration;

    #[cfg(not(any(unix, windows)))]
    impl Registration {
        fn install() -> io::Result<Self> {
            Ok(Self)
        }
    }
}
