//! OS side of the supervisor and worker: worker containment (job object) and privileges.
//!
//! Windows: the worker is assigned to a job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//! whose handle only the supervisor holds (not inheritable), so the worker cannot outlive
//! a crashed supervisor. Deviation from design §6.1: std's `Command` has no stable
//! `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so the worker is assigned right after spawn; it runs
//! a few instructions outside the job, and a supervisor crash in exactly that window would
//! leave it running until it finishes or the task's `ExecutionTimeLimit` hits. std creates
//! the stdio pipes non-inheritable except for the child's ends.
//!
//! Linux (tests): no containment; the worker is reaped or killed by the supervisor.

#[cfg(not(windows))]
use std::process::Child;

/// Keeps the worker contained while alive; dropping it kills the worker on Windows.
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

#[cfg(windows)]
pub use self::win::{contain, enable_privileges};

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
            // SAFETY: the job handle is owned and closed once; closing kills the worker.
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
}
