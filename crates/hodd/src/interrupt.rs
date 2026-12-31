//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor. The handler sets a flag
//! and wakes the supervisor's waits. The supervisor checks the flag between other steps,
//! stops waiting for the backup paths, the password files and the repository (`step`), stops
//! the worker like on the deadline, releases VSS and writes status. An interrupt that stops
//! the backup yields exit 130. During release or after hooks it preserves the recorded exit. It
//! starts no further before-snapshot or after-success hook, and stops one that runs or is
//! being started;
//! `always-after` hooks still run, bounded by `max-runtime` and any console close
//! (`hooks::runs_on_interrupt`). A repeated Ctrl-C, Ctrl-Break, SIGINT or
//! SIGTERM is a hard stop: the process ends without cleanup, with 130, and whatever is not
//! yet published stays so. Not once a console close is recorded: the process then ends within
//! the grace anyway, and a hard stop would only cost the cleanup and the status.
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
#[cfg(windows)]
use std::sync::Condvar;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::platform;

const IDLE: u64 = 0;
const ACTIVE: u64 = 1;
const REQUESTED: u64 = 2;
/// This value plus the nanosecond offset from CLOSE_EPOCH encodes console close. Linux has no
/// console close; there only [`close_on_sigterm`] records one.
const CLOSING: u64 = 3;

/// Windows allows a close event about five seconds before it ends the process.
const CLOSE_GRACE: Duration = Duration::from_secs(4);
/// Cooperative waits leave this part of the grace to the journal and status writes; only
/// waits for the log go a little into it (`logging::delivery`). It is an
/// allowance, not a bound: file I/O cannot be cut, and giving up on it would not help, since
/// a disk that stalls past the grace loses the status either way. More reserve would come
/// out of the worker's reap, the VSS release and the cleanup hooks. Leaving out the syncs
/// would let a shutdown, which is a close too, replace the last status with an empty file
/// if the power then fails. What the journal holds by then is what the next run resolves.
const CLOSE_RESERVE: Duration = Duration::from_secs(1);
/// How long after [`close_deadline`] the last log flush may go on, once the status is out.
/// The rest of the reserve is for ending the process before the handler returns.
pub const CLOSE_LOG_END: Duration = Duration::from_millis(900);
const _: () = assert!(CLOSE_LOG_END.as_nanos() < CLOSE_RESERVE.as_nanos());

static STATE: AtomicU64 = AtomicU64::new(IDLE);
static REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);
static CLOSE_EPOCH: OnceLock<Instant> = OnceLock::new();
#[cfg(target_os = "linux")]
static CLOSE_ON_SIGTERM: AtomicBool = AtomicBool::new(false);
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
    let offset = STATE.load(Ordering::SeqCst).checked_sub(CLOSING)?;
    let epoch = *CLOSE_EPOCH.get()?;
    Some(epoch + Duration::from_nanos(offset) + CLOSE_GRACE - CLOSE_RESERVE)
}

/// Test seam (`worker::seams`): SIGTERM records a console close, so that Linux runs what the
/// supervisor does with one. Nothing ends the process there when the grace is over. Call it
/// before [`install`].
#[cfg(target_os = "linux")]
pub fn close_on_sigterm() {
    CLOSE_ON_SIGTERM.store(true, Ordering::SeqCst);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    First,
    Repeat,
    /// A console close is recorded, which this adds nothing to. An interrupt that comes
    /// before the close's own handler has recorded it still counts as a repeat.
    Closing,
    Inactive,
}

/// The state after an ordinary interrupt in `state`, and what the interrupt was.
fn interrupted(state: u64) -> (u64, Request) {
    match state {
        IDLE => (IDLE, Request::Inactive),
        ACTIVE => (REQUESTED, Request::First),
        REQUESTED => (REQUESTED, Request::Repeat),
        _ => (state, Request::Closing),
    }
}

/// The state after a console close in `state`, where `closing` encodes the close. The first
/// close sets the deadline.
fn closed(state: u64, closing: u64) -> u64 {
    match state {
        IDLE => IDLE,
        ACTIVE | REQUESTED => closing,
        _ => state,
    }
}

/// Records an ordinary interrupt. Lock-free, so safe in a signal handler.
fn request() -> Request {
    let before = STATE.update(Ordering::SeqCst, Ordering::SeqCst, |s| interrupted(s).0);
    interrupted(before).1
}

/// Records a console close and returns the state that now stands for it, or `None` outside an
/// interruptible operation. Lock-free. `Instant::now` is a `clock_gettime` on Linux, where
/// only the test seam comes here from a signal handler.
fn record_close() -> Option<u64> {
    let epoch = *CLOSE_EPOCH.get()?;
    let offset = u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX - CLOSING);
    let closing = CLOSING + offset.min(u64::MAX - CLOSING);
    let before = STATE.update(Ordering::SeqCst, Ordering::SeqCst, |s| closed(s, closing));
    let after = closed(before, closing);
    (after != IDLE).then_some(after)
}

#[cfg(target_os = "linux")]
struct Registration(Vec<(libc::c_int, libc::sigaction)>);

#[cfg(target_os = "linux")]
impl Registration {
    fn install() -> io::Result<Self> {
        extern "C" fn on_signal(sig: libc::c_int) {
            // A second SIGINT/SIGTERM (any mix) is a hard stop: without a recorded outcome
            // the journal entry stays `started` for the next run to reconcile. On Linux the
            // worker and hook leaders carry a parent-death SIGKILL (`prepare`), so they go
            // too.
            // Preserve the interrupted thread's errno around the wakeup write.
            // SAFETY: errno points to this thread's errno storage.
            let errno = unsafe { libc::__errno_location() };
            // SAFETY: as above.
            let saved = unsafe { *errno };
            if sig == libc::SIGTERM && CLOSE_ON_SIGTERM.load(Ordering::SeqCst) {
                if record_close().is_some() {
                    platform::notify_interrupt();
                }
            } else {
                match request() {
                    Request::First => platform::notify_interrupt(),
                    Request::Repeat => platform::end_process(HARD_STOP),
                    Request::Closing | Request::Inactive => {}
                }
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
// These three notifications share the same transition once delivered. The lifecycle
// fixture closes a classic console. It cannot make a pseudoconsole, logoff or shutdown
// deliver that callback, or choose the order in which the worker and supervisor get it.
unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{
        CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };

    if !matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        // Ctrl-C/Break: the first is handled, a repeat ends the process, and one after a
        // close is swallowed, since the default handler would end the process too.
        return match request() {
            Request::First => {
                platform::notify_interrupt();
                1
            }
            Request::Repeat => {
                platform::end_process(HARD_STOP);
                // Only if that failed: the default handler ends the process, with the
                // system's own exit code.
                0
            }
            Request::Closing => 1,
            Request::Inactive => 0,
        };
    }
    // Serialize with take() and other close callbacks. Deadline readers need only
    // the atomic word, while the condition variable uses this lock to avoid a
    // lost completion notification.
    let completion = COMPLETION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (Some(epoch), Some(published)) = (CLOSE_EPOCH.get(), record_close()) else {
        return 0;
    };
    platform::notify_interrupt();
    // Windows ends the process when the handler returns or its own deadline expires.
    let at = *epoch + Duration::from_nanos(published - CLOSING);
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

#[cfg(test)]
mod tests {
    use super::*;

    const CLOSE: u64 = CLOSING + 5;

    #[test]
    fn an_interrupt_after_a_close_is_no_hard_stop() {
        assert_eq!(interrupted(IDLE), (IDLE, Request::Inactive));
        assert_eq!(interrupted(ACTIVE), (REQUESTED, Request::First));
        assert_eq!(interrupted(REQUESTED), (REQUESTED, Request::Repeat));
        for before in [ACTIVE, REQUESTED] {
            let closing = closed(before, CLOSE);
            assert_eq!(closing, CLOSE);
            assert_eq!(interrupted(closing), (CLOSE, Request::Closing));
        }
        assert_eq!(interrupted(CLOSING), (CLOSING, Request::Closing));
    }

    #[test]
    fn the_first_close_sets_the_deadline() {
        assert_eq!(closed(CLOSE, CLOSE + 1), CLOSE);
        assert_eq!(closed(CLOSING, CLOSE), CLOSING);
        assert_eq!(closed(IDLE, CLOSE), IDLE);
    }
}
