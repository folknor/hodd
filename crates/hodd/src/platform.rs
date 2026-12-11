//! Child supervision, Windows job-object containment, and privileges.
//!
//! Windows: workers and hooks are assigned to jobs with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
//! The supervisor owns the non-inheritable job handles. As in design §6.1, std's
//! `Command` starts the child before it can be assigned, so a crash or a descendant
//! spawned in that window can escape containment.
//!
//! Off Windows, supervision can only kill and reap the direct child.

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
        if crate::interrupt::requested() {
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

/// Privileges are a Windows concept; on Linux every name "fails" silently.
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
            return Err(std::io::Error::last_os_error());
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

    /// The machine Windows directory and the default profiles directory (the expanded
    /// `ProfileList\ProfilesDirectory` value). Either is `None` when it cannot be read.
    pub fn exclude_host_paths() -> hodd_source::ExcludeHostPaths {
        hodd_source::ExcludeHostPaths {
            system_root: system_windows_directory(),
            profiles_directory: profiles_directory(),
        }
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

    fn profiles_directory() -> Option<String> {
        use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
        };

        let key: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\0"
            .encode_utf16()
            .collect();
        let value: Vec<u16> = "ProfilesDirectory\0".encode_utf16().collect();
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
