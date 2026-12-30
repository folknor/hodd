//! Ctrl-C and console close for a process that has a console of its own.
//!
//! Both calls move the calling process to that console for good, so they are for a short-lived
//! helper process. The caller of the helper keeps its console and never gets the event.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleProcessList,
    GetConsoleWindow, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClassNameW, PostMessageW, WM_CLOSE};

/// A new console may not accept clients the moment its process exists.
const ATTACH_LIMIT: Duration = Duration::from_secs(10);
/// A process that handles the close ends within these, counted from the close.
const CLOSE_AT_LEAST: Duration = Duration::from_secs(2);
const CLOSE_AT_MOST: Duration = Duration::from_secs(8);

fn check(ok: windows_sys::core::BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Waits for the process to end, and returns whether it did.
fn ended(process: &OwnedHandle, limit: Duration) -> io::Result<bool> {
    let limit = u32::try_from(limit.as_millis()).map_err(io::Error::other)?;
    // SAFETY: process is live and was opened with SYNCHRONIZE.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), limit) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Leaves this process's console for that of `pid`, and checks that exactly `others` are in it too.
fn join_console(pid: u32, others: &[u32]) -> io::Result<OwnedHandle> {
    // SAFETY: no preconditions.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so nothing else owns the handle.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };

    // This fails without a console, which is as good. If it fails otherwise, attaching does too.
    // SAFETY: no preconditions.
    unsafe { FreeConsole() };
    let started = Instant::now();
    // SAFETY: no preconditions.
    while let Err(e) = check(unsafe { AttachConsole(pid) }) {
        let gone = ended(&process, Duration::ZERO)?;
        if gone || started.elapsed() >= ATTACH_LIMIT {
            return Err(io::Error::other(format!(
                "could not attach to the console of process {pid} (exited: {gone}): {e}"
            )));
        }
        thread::sleep(Duration::from_millis(50));
    }

    let mut members = [0; 32];
    // SAFETY: members is writable for the count given.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), 32) };
    if count == 0 {
        return Err(io::Error::last_os_error());
    }
    // A count past the array leaves it unfilled.
    let mut actual = usize::try_from(count)
        .ok()
        .and_then(|count| members.get(..count))
        .unwrap_or_default()
        .to_vec();
    let mut expected = [&[pid, std::process::id()], others].concat();
    actual.sort_unstable();
    expected.sort_unstable();
    if actual != expected {
        return Err(io::Error::other(format!(
            "expected processes {expected:?} in the console of {pid}, got {count}: {actual:?}"
        )));
    }
    Ok(process)
}

/// Sends Ctrl-C to the console of the process, which must hold exactly it and `others`, such as
/// hodd's worker. They get it too. Returns once it is sent.
///
/// # Errors
///
/// Returns an error if the console cannot be joined, has other members, or refuses the event.
pub fn interrupt(pid: u32, others: &[u32]) -> io::Result<()> {
    let _process = join_console(pid, others)?;
    // The event goes to every process in the console, this one too. Attaching resets the
    // handlers, so this comes after it.
    // SAFETY: a null handler with 1 makes this process ignore Ctrl-C.
    check(unsafe { SetConsoleCtrlHandler(None, 1) })?;
    // SAFETY: no preconditions. Group 0 is every process in this console.
    check(unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) })
}

/// Closes the console window of the process, which must be alone in it, and waits for the
/// process to end.
///
/// # Errors
///
/// Returns an error if the window cannot be closed, or if the process ends too early to have
/// handled the close or later than Windows should allow.
pub fn close(pid: u32) -> io::Result<()> {
    let process = join_console(pid, &[])?;
    // SAFETY: no preconditions.
    let window = unsafe { GetConsoleWindow() };
    let mut class = [0; 64];
    // SAFETY: class is writable for the length given. A null window is an error return.
    let len = unsafe { GetClassNameW(window, class.as_mut_ptr(), 64) };
    let class = usize::try_from(len)
        .ok()
        .and_then(|len| class.get(..len))
        .map(String::from_utf16_lossy)
        .unwrap_or_default();
    if class != "ConsoleWindowClass" {
        return Err(io::Error::other(format!(
            "expected a Windows console window to close, got class {class:?}"
        )));
    }
    // The close ends every process in the console.
    // SAFETY: no preconditions.
    check(unsafe { FreeConsole() })?;

    let closed = Instant::now();
    // WM_CLOSE asks the console host to deliver CTRL_CLOSE_EVENT to its processes.
    // SAFETY: the message carries no pointers.
    check(unsafe { PostMessageW(window, WM_CLOSE, 0, 0) })?;
    let ended = ended(&process, CLOSE_AT_MOST)?;
    let elapsed = closed.elapsed();
    // The wait starts its own limit after the message, so its result does not bound the time.
    if !ended || !(CLOSE_AT_LEAST..=CLOSE_AT_MOST).contains(&elapsed) {
        return Err(io::Error::other(format!(
            "process {pid} did not end between {CLOSE_AT_LEAST:?} and {CLOSE_AT_MOST:?} after the \
             close (ended: {ended}, after {elapsed:?})"
        )));
    }
    Ok(())
}

/// Makes this process, and those it starts from here on, take Ctrl-C. A process started in a new
/// process group ignores it, and its descendants inherit that.
///
/// # Errors
///
/// Returns the system's error.
pub fn accept_interrupts() -> io::Result<()> {
    // SAFETY: a null handler with 0 ends the ignoring of Ctrl-C.
    check(unsafe { SetConsoleCtrlHandler(None, 0) })
}
