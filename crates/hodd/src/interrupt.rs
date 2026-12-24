//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor. The handler sets a flag
//! and wakes the supervisor's waits. The supervisor checks the flag between other steps,
//! stops waiting for the repository, stops the worker like on the deadline, releases VSS
//! and writes status. An interrupt that stops the backup
//! yields exit 130. During release or after hooks it preserves the recorded exit. It
//! starts no further before-snapshot or after-success hook and stops a running one;
//! `always-after` hooks still run, bounded by `max-runtime` and any console close
//! (`hooks::runs_on_interrupt`). A repeated Ctrl-C, Ctrl-Break, SIGINT or
//! SIGTERM is a hard stop: the process ends without cleanup, with 130, and whatever is not
//! yet published stays so.
//!
//! Windows: `SetConsoleCtrlHandler`. For close/logoff/shutdown events Windows ends the
//! process when the handler returns (or after a few seconds), so the handler waits a bounded
//! time for the supervisor to report completion, and [`close_deadline`] tells cleanup waits
//! (worker reap, VSS release) when to give up so status still gets written. Task
//! Scheduler's "End" and the task's `ExecutionTimeLimit` first try a graceful stop, then
//! may terminate the process. In the Windows Server 2022 time-limit test, both processes
//! received CTRL_CLOSE_EVENT. The worker died before the supervisor observed its own
//! close. A missing report before any commit then gives exit 1 in status. If the
//! supervisor sees its interrupt before settling the worker outcome, it reports 130.
//! A later close cannot revise that decision. Termination before the outcome is recorded
//! leaves a started journal entry for the next run to reconcile. The job object takes the worker
//! and process exit releases the VSS set.
//!
//! The worker installs nothing: it dies with the default handling and the supervisor treats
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
/// Cooperative waits leave this part of the grace to the journal and status writes. It is an
/// allowance, not a bound: file I/O cannot be cut, and giving up on it would not help, since
/// a disk that stalls past the grace loses the status either way. More reserve would come
/// out of the worker's reap, the VSS release and the cleanup hooks. Leaving out the syncs
/// would let a shutdown, which is a close too, replace the last status with an empty file
/// if the power then fails. What the journal holds by then is what the next run resolves.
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

/// How a repeated interrupt ends the process: with the exit table's interrupted code.
const HARD_STOP: u8 = crate::exit::Exit::Interrupted.code();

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
/// Returns whether the handler is in place. A failure is logged here.
pub fn install() -> bool {
    let mut registration = REGISTRATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registration.is_some() {
        return true;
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
    registration.is_some()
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
        extern "C" fn on_signal(_sig: libc::c_int) {
            // A second SIGINT/SIGTERM (any mix) is a hard stop: without a recorded outcome
            // the journal entry stays `started` for the next run to reconcile. On Linux the
            // worker and hook leaders carry a parent-death SIGKILL (`prepare`), so they go
            // too.
            // Preserve the interrupted thread's errno around the wakeup write.
            // SAFETY: errno points to this thread's errno storage.
            let errno = unsafe { libc::__errno_location() };
            // SAFETY: as above.
            let saved = unsafe { *errno };
            match request() {
                Request::First => platform::notify_interrupt(),
                // SAFETY: _exit is async-signal-safe.
                Request::Repeat => unsafe { libc::_exit(libc::c_int::from(HARD_STOP)) },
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
            // Block both signals during either handler. The first request must finish
            // notifying a graceful child before a repeat can end the process.
            if libc::sigemptyset(&raw mut action.sa_mask) != 0
                || libc::sigaddset(&raw mut action.sa_mask, libc::SIGINT) != 0
                || libc::sigaddset(&raw mut action.sa_mask, libc::SIGTERM) != 0
            {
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

#[cfg(windows)]
unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{
        CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };

    if !matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        // Ctrl-C/Break: the first is handled, a repeat ends the process.
        return match request() {
            Request::First => {
                platform::notify_interrupt();
                1
            }
            Request::Repeat => {
                use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

                // Not ExitProcess, which first runs every DLL's detach code and can block
                // there. Closing the job handles takes the worker and hooks along, and
                // process exit releases the VSS set.
                // SAFETY: the pseudo handle of this process is always valid.
                unsafe { TerminateProcess(GetCurrentProcess(), u32::from(HARD_STOP)) };
                // Only if that failed: the default handler ends the process, with the
                // system's own exit code.
                0
            }
            Request::Inactive => 0,
        };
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
