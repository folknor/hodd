//! The worker thread: COM setup, command loop and the abort path.

use std::sync::mpsc::Receiver;
use std::time::Instant;

use super::com::{Budget, ComGuard};
use super::requester;
use crate::error::{CleanupIssue, CreateError, Error, ErrorKind};
use crate::path::ParsedPath;
use crate::reply::Reply;
use crate::types::{Completion, Created, SnapshotOptions};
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
        reply: Reply<Vec<CleanupIssue>>,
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

/// Thread body. The detached worker returns outcomes through replies, and a reply nobody
/// takes logs itself. The session logs its teardown. No test covers the teardown before
/// handoff.
pub(super) fn run(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    ready: Reply<Result<Created, CreateError>>,
    commands: &Receiver<Command>,
) {
    let com = match native_only().and_then(|()| ComGuard::init()) {
        Ok(com) => com,
        Err(e) => {
            drop(ready.send(Err(e.into())));
            return;
        }
    };
    let created = requester::create(
        &com,
        roots,
        opts,
        budget,
        #[cfg(all(test, feature = "fault-injection"))]
        None,
    );
    let session = match created {
        Ok((session, mut created)) => {
            created.history.com_security_fixed = com.security_fixed;
            if let Err(unread) = ready.send(Ok(created)) {
                // Tear down first: nothing else is left to do for the caller.
                session.teardown();
                drop(unread);
                return;
            }
            session
        }
        Err(mut e) => {
            e.history.com_security_fixed = com.security_fixed;
            drop(ready.send(Err(e)));
            return;
        }
    };
    match commands.recv() {
        // The finish budget is the caller's deadline alone, never the create options: the
        // create's time-left cap says nothing about how long the finish may take.
        Ok(Command::Complete { deadline, reply }) => {
            drop(reply.send(session.complete(&Budget::until(deadline))));
        }
        Ok(Command::Abort { reply }) => drop(reply.send(session.teardown())),
        // Handle dropped: nobody is left to receive the issues.
        Err(_) => {
            session.teardown();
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
