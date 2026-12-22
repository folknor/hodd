//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor. The handler sets a flag and wakes child supervision. The supervisor checks the flag
//! between other steps and during REST retries, stops the worker like on
//! the deadline, releases VSS and writes status. An interrupt that stops the backup
//! yields exit 130. During release or after hooks it preserves the recorded exit. It
//! starts no further before-snapshot or after-success hook and stops a running one;
//! `always-after` hooks still run, bounded by `max-runtime` and any console close
//! (`hooks::runs_on_interrupt`). A second request is a hard stop:
//! `_exit(130)` on Unix, the system's default Ctrl-C handling on Windows.
//!
//! Windows: `SetConsoleCtrlHandler`. For close/logoff/shutdown events Windows ends the
//! process when the handler returns (or after a few seconds), so the handler waits a bounded
//! time for the supervisor to report completion, and [`close_deadline`] tells cleanup waits
//! (worker reap, VSS release) when to give up so status still gets written. Task
//! Scheduler's "End" and the task's `ExecutionTimeLimit` first try a graceful stop, then
//! may terminate the process. Either outcome is possible and neither is promised: the
//! graceful stop can reach only the worker (which then ends without a report and the
//! supervisor publishes that loss), and a termination before status is written leaves the
//! journal entry `started`, reconciled by the next run. The job object takes the worker
//! and process exit releases the VSS set.
//!
//! The shipped worker installs nothing: it dies with the default handling and the supervisor treats
//! that like any other worker loss.

#![allow(unsafe_code)]

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::{Condvar, OnceLock};
#[cfg(windows)]
use std::time::Duration;
use std::time::Instant;

use crate::platform;

const IDLE: u64 = 0;
const ACTIVE: u64 = 1;
const REQUESTED: u64 = 2;
/// This value plus the nanosecond offset from CLOSE_EPOCH encodes console close.
#[cfg(windows)]
const CLOSING: u64 = 3;

/// Windows allows a close event about five seconds before it ends the process.
#[cfg(windows)]
const CLOSE_GRACE: Duration = Duration::from_secs(4);
/// Keep this part of the grace for journal and status writes.
#[cfg(windows)]
const CLOSE_RESERVE: Duration = Duration::from_secs(1);

static STATE: AtomicU64 = AtomicU64::new(IDLE);
static REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);
#[cfg(windows)]
static CLOSE_EPOCH: OnceLock<Instant> = OnceLock::new();
#[cfg(windows)]
static COMPLETION: Mutex<()> = Mutex::new(());
#[cfg(windows)]
static DONE: Condvar = Condvar::new();

pub fn requested() -> bool {
    STATE.load(Ordering::SeqCst) >= REQUESTED
}

/// The instant by which cleanup waits must end after a console close.
pub fn close_deadline() -> Option<Instant> {
    #[cfg(windows)]
    {
        let offset = STATE.load(Ordering::SeqCst).checked_sub(CLOSING)?;
        let epoch = *CLOSE_EPOCH.get()?;
        Some(epoch + Duration::from_nanos(offset) + CLOSE_GRACE - CLOSE_RESERVE)
    }
    #[cfg(target_os = "linux")]
    None
}

// Command dispatch owns one interruptible operation at a time.
pub fn install() {
    let mut registration = REGISTRATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registration.is_some() {
        return;
    }
    match platform::init_interrupt_wake().and_then(|()| {
        #[cfg(windows)]
        CLOSE_EPOCH.get_or_init(Instant::now);
        // A callback can run as soon as its OS registration is visible. Publish
        // ACTIVE with the wake already available, including between the two
        // sigaction calls on Linux.
        STATE.store(ACTIVE, Ordering::SeqCst);
        Registration::install()
    }) {
        Ok(handler) => *registration = Some(handler),
        Err(err) => {
            STATE.store(IDLE, Ordering::SeqCst);
            log::warn!("could not install the interrupt handler: {err}");
        }
    }
}

/// Ends the interruptible operation and returns whether an interrupt was recorded.
pub fn take() -> bool {
    let mut registration = REGISTRATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(windows)]
    let completion = COMPLETION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = STATE.swap(IDLE, Ordering::SeqCst);
    #[cfg(windows)]
    {
        DONE.notify_all();
        drop(completion);
    }
    drop(registration.take());
    #[cfg(windows)]
    trace("take", u32::from(previous >= REQUESTED));
    // The state is idle, so no handler signals the retry wake after this reset.
    if let Err(err) = platform::reset_retry_wake() {
        log::warn!("could not reset the interrupt retry wake: {err}");
    }
    previous >= REQUESTED
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    First,
    Repeat,
    Inactive,
}

/// Records an ordinary interrupt. Lock-free, so safe in a signal handler.
fn request() -> Request {
    match STATE.try_update(Ordering::SeqCst, Ordering::SeqCst, |s| {
        (s != IDLE).then_some(s.max(REQUESTED))
    }) {
        Ok(ACTIVE) => Request::First,
        Ok(_) => Request::Repeat,
        Err(_) => Request::Inactive,
    }
}

#[cfg(target_os = "linux")]
struct Registration(Vec<(libc::c_int, libc::sigaction)>);

#[cfg(target_os = "linux")]
impl Registration {
    fn install() -> io::Result<Self> {
        /// A second SIGINT/SIGTERM exits with the table's interrupted code.
        const HARD_STOP: libc::c_int = crate::exit::Exit::Interrupted.code() as libc::c_int;

        extern "C" fn on_signal(_sig: libc::c_int) {
            // A second SIGINT/SIGTERM (any mix) is a hard stop: the journal entry stays
            // `started` for the next run to reconcile. On Linux the worker and hook
            // leaders carry a parent-death SIGKILL (`prepare`), so they go too.
            // Preserve the interrupted thread's errno around the wakeup write.
            // SAFETY: errno points to this thread's errno storage.
            let errno = unsafe { libc::__errno_location() };
            // SAFETY: as above.
            let saved = unsafe { *errno };
            match request() {
                Request::First => platform::notify_interrupt(),
                // SAFETY: _exit is async-signal-safe. The code is a constant from the
                // exit table, evaluated at compile time.
                Request::Repeat => unsafe { libc::_exit(HARD_STOP) },
                Request::Inactive => {}
            }
            // SAFETY: restore this thread's errno.
            unsafe {
                *errno = saved;
            };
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

#[cfg(target_os = "linux")]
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

// Only a private copy of hodd-test with a sibling console-trace directory opts
// in. Task Scheduler starts it directly as SYSTEM, without an environment
// override or wrapper. Pre-open one file per process: the worker's stderr
// relay can already be gone when the console thread runs.
#[cfg(windows)]
static TRACE: OnceLock<std::fs::File> = OnceLock::new();

#[cfg(windows)]
pub fn trace_driver(worker: bool) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    unsafe extern "system" fn observe(kind: u32) -> windows_sys::core::BOOL {
        trace("default", kind);
        0 // Fall through to the normal system handler.
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let path = exe
        .with_file_name("console-trace")
        .join(format!("{}.txt", std::process::id()));
    if let Ok(file) = std::fs::File::create_new(path) {
        let _ = TRACE.set(file);
        // SAFETY: observe is a static callback with the required signature.
        // The supervisor registers its own handler later, so it runs first.
        if unsafe { SetConsoleCtrlHandler(Some(observe), 1) } != 0 {
            trace(if worker { "worker" } else { "supervisor" }, 0);
        }
    }
}

#[cfg(windows)]
pub fn trace(label: &str, value: u32) {
    use std::io::Write;
    use std::time::SystemTime;

    if let Some(mut file) = TRACE.get() {
        #[expect(
            clippy::disallowed_methods,
            reason = "correlate console events across the two processes with Task Scheduler timestamps"
        )]
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let _ = file.write_all(format!("{now} {label} {value}\n").as_bytes());
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{
        CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };

    if !matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        // Ctrl-C/Break: the first is handled; a repeat falls through to the system's
        // default handler, which ends the process (best effort: the exit code is the
        // system's, not 130). Closing the job at exit takes the worker.
        let handled = match request() {
            Request::First => {
                platform::notify_interrupt();
                1
            }
            Request::Repeat | Request::Inactive => 0,
        };
        trace("interrupt", kind);
        return handled;
    }
    // Serialize with take() and other close callbacks. Deadline readers need only
    // the atomic word, while the condition variable uses this lock to avoid a
    // lost completion notification.
    let completion = COMPLETION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let epoch = *CLOSE_EPOCH
        .get()
        .expect("initialized before console registration");
    let offset = u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX - CLOSING);
    let closing = CLOSING + offset.min(u64::MAX - CLOSING);
    let Ok(previous) = STATE.try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
        (state != IDLE).then_some(if state >= CLOSING { state } else { closing })
    }) else {
        return 0;
    };
    let published = if previous >= CLOSING {
        previous
    } else {
        closing
    };
    platform::notify_interrupt();
    trace("close", kind);
    // Windows ends the process when the handler returns or its own deadline expires.
    let at = epoch + Duration::from_nanos(published - CLOSING);
    let remaining = (at + CLOSE_GRACE).saturating_duration_since(Instant::now());
    drop(DONE.wait_timeout_while(completion, remaining, |_| {
        STATE.load(Ordering::SeqCst) == published
    }));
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
        trace("installed", 1);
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
