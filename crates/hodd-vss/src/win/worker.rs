//! The worker thread: COM setup, command loop and the abort path.

use std::sync::mpsc::Receiver;
use std::time::Instant;

use super::com::{Budget, ComGuard};
use super::requester;
use super::{Ready, Reply};
use crate::error::{CleanupIssue, Error, ErrorKind};
use crate::path::ParsedPath;
use crate::types::{Completion, SnapshotOptions};
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

/// A command from the handle, with the channel its outcome goes back on.
pub(super) enum Command {
    Complete {
        deadline: Instant,
        reply: Reply<Completion>,
    },
    Abort {
        reply: Reply<Result<(), Error>>,
    },
}

// IsWow64Process2 reports IMAGE_FILE_MACHINE_UNKNOWN for pProcessMachine when the
// process is not under WOW64, and pNativeMachine identifies the host architecture.
// x64 emulation on ARM64 has no WOW64 layer, so it reports UNKNOWN and ARM64; matching
// the host to this binary's target rejects that case. These Windows API results are
// lint-checked from Linux only and have not been exercised on a Windows host here.
fn native_only() -> Result<(), Error> {
    let (mut process, mut native) = (0u16, 0u16);
    // SAFETY: pseudo-handle of this process; valid out pointers.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
    if ok == 0 {
        return Err(Error::new(ErrorKind::Win32 {
            op: "IsWow64Process2",
            path: None,
            source: std::io::Error::last_os_error(),
        }));
    }
    let target_machine = if cfg!(target_arch = "x86_64") {
        Some(IMAGE_FILE_MACHINE_AMD64)
    } else if cfg!(target_arch = "aarch64") {
        Some(IMAGE_FILE_MACHINE_ARM64)
    } else {
        None
    };
    if !is_native_requester(process, native, target_machine) {
        return Err(Error::new(ErrorKind::NotNative));
    }
    Ok(())
}

fn is_native_requester(
    process_machine: u16,
    native_machine: u16,
    target_machine: Option<u16>,
) -> bool {
    process_machine == IMAGE_FILE_MACHINE_UNKNOWN && target_machine == Some(native_machine)
}

fn abort_result(issues: Vec<CleanupIssue>) -> Result<(), Error> {
    if issues.is_empty() {
        Ok(())
    } else {
        let mut e = Error::new(ErrorKind::CleanupFailed);
        e.cleanup = issues;
        Err(e)
    }
}

/// Thread body. The detached worker returns outcomes through replies. When the
/// handle goes away before handoff or before sending a command, the worker logs
/// teardown issues directly. No test covers the teardown before handoff.
pub(super) fn run(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    ready: Reply<Ready>,
    commands: &Receiver<Command>,
) {
    let (com, warning) = match native_only().and_then(|()| ComGuard::init()) {
        Ok(ok) => ok,
        Err(e) => {
            let _ = ready.send(Ready(Some(Err(e))));
            return;
        }
    };
    let (session, created) = match requester::create(
        &com,
        roots,
        opts,
        budget,
        warning.into_iter().collect(),
        #[cfg(all(test, feature = "fault-injection"))]
        None,
    ) {
        Ok(ok) => ok,
        Err(e) => {
            let _ = ready.send(Ready(Some(Err(e))));
            return;
        }
    };
    if ready.send(Ready(Some(Ok(created)))).is_err() {
        for issue in session.teardown() {
            log::warn!("VSS cleanup: {issue}");
        }
        return;
    }
    // Nobody may be listening by the time an outcome is ready: what is not received is
    // logged here.
    match commands.recv() {
        // The finish budget is the caller's deadline alone, never the create options: the
        // create's time-left cap says nothing about how long the finish may take.
        Ok(Command::Complete { deadline, reply }) => {
            if let Err(unread) = reply.send(session.complete(&Budget::until(deadline))) {
                let c = unread.0;
                if let Err(e) = &c.notify {
                    log::warn!("VSS completion nobody waited for: {e}");
                }
                for issue in &c.cleanup {
                    log::warn!("VSS cleanup nobody waited for: {issue}");
                }
            }
        }
        Ok(Command::Abort { reply }) => {
            if let Err(unread) = reply.send(abort_result(session.teardown()))
                && let Err(e) = unread.0
            {
                log::warn!("VSS abort nobody waited for: {e}");
                for issue in &e.cleanup {
                    log::warn!("VSS cleanup: {issue}");
                }
            }
        }
        Err(_) => {
            // Handle dropped: nobody is left to receive the issues.
            for issue in session.teardown() {
                log::warn!("VSS cleanup after drop: {issue}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_I386;

    // These cover the decision only. IsWow64Process2's actual Windows results remain
    // unverified here because this code is lint-checked from Linux, not run on Windows.
    #[test]
    fn accepts_native_x64_on_amd64() {
        assert!(is_native_requester(
            IMAGE_FILE_MACHINE_UNKNOWN,
            IMAGE_FILE_MACHINE_AMD64,
            Some(IMAGE_FILE_MACHINE_AMD64),
        ));
    }

    #[test]
    fn rejects_x64_emulation_on_arm64() {
        assert!(!is_native_requester(
            IMAGE_FILE_MACHINE_UNKNOWN,
            IMAGE_FILE_MACHINE_ARM64,
            Some(IMAGE_FILE_MACHINE_AMD64),
        ));
    }

    #[test]
    fn accepts_native_arm64_on_arm64() {
        assert!(is_native_requester(
            IMAGE_FILE_MACHINE_UNKNOWN,
            IMAGE_FILE_MACHINE_ARM64,
            Some(IMAGE_FILE_MACHINE_ARM64),
        ));
    }

    #[test]
    fn rejects_a_wow64_process() {
        assert!(!is_native_requester(
            IMAGE_FILE_MACHINE_I386,
            IMAGE_FILE_MACHINE_AMD64,
            Some(IMAGE_FILE_MACHINE_AMD64),
        ));
    }
}
