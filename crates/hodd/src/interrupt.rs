//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor (docs/design.md §6.3, exit
//! 130). The handler only sets a flag; the supervisor polls it where it already waits (hooks,
//! the worker) and between steps, stops the worker like on the deadline, releases VSS,
//! writes status and exits 130.
//!
//! Windows: `SetConsoleCtrlHandler`. For close/logoff/shutdown events Windows ends the
//! process when the handler returns (or after a few seconds), so the handler waits a bounded
//! time for the supervisor to report [`done`]. Task Scheduler's "End" and the task's
//! `ExecutionTimeLimit` terminate the process without any notification: that is a hard kill
//! (journal entry left `started`, reconciled by the next run; the job object takes the
//! worker; process exit releases the VSS set).
//!
//! The worker installs nothing: it dies with the default handling and the supervisor treats
//! that like any other worker loss.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);

/// True once an interrupt arrived.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// The supervisor has written status: a waiting close/shutdown handler may return.
pub fn done() {
    DONE.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
pub fn install() {
    extern "C" fn on_signal(_sig: libc::c_int) {
        REQUESTED.store(true, Ordering::SeqCst);
    }
    let handler: extern "C" fn(libc::c_int) = on_signal;
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut sa.sa_mask);
            libc::sigaction(sig, &raw const sa, std::ptr::null_mut());
        }
    }
}

#[cfg(windows)]
pub fn install() {
    use windows_sys::Win32::System::Console::{
        CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn on_ctrl(kind: u32) -> windows_sys::core::BOOL {
        REQUESTED.store(true, Ordering::SeqCst);
        if matches!(
            kind,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            // The process ends when this returns: give the supervisor a moment to stop the
            // worker and write status (Windows allows about 5 s for close).
            let t = std::time::Instant::now();
            while !DONE.load(Ordering::SeqCst) && t.elapsed() < std::time::Duration::from_secs(4) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        1
    }
    // SAFETY: registers a handler with the documented signature.
    if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
        log::warn!(
            "could not install the console control handler: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(any(unix, windows)))]
pub fn install() {}
