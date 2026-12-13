//! The worker thread: COM setup, command loop, cleanup state and the abort path.

use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::time::Instant;

use windows_core::GUID;

use super::Ready;
use super::com::{Budget, ComGuard, WaitOutcome, hres, run_async, security};
use super::requester;
use super::status::{check_status, guid};
use super::sys::*;
use crate::error::{CleanupIssue, Error, ErrorKind};
use crate::path::ParsedPath;
use crate::types::{Completion, DeletionOutcome, Phase, SnapshotOptions, StatusReport};
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Creation {
    NotAttempted,
    Unresolved,
    Succeeded,
    Failed,
}

/// Worker-owned cleanup state. Dropping an armed session runs the abort path, so an unwind
/// after starting the set still reaches abort and release.
pub(crate) struct Session {
    components: Option<IVssBackupComponents>,
    pub set_id: GUID,
    pub snapshot_ids: Vec<GUID>,
    pub abort_armed: bool,
    pub creation: Creation,
}

impl Session {
    pub fn new(c: IVssBackupComponents) -> Self {
        Session {
            components: Some(c),
            set_id: GUID::zeroed(),
            snapshot_ids: Vec::new(),
            abort_armed: false,
            creation: Creation::NotAttempted,
        }
    }

    pub fn components(&self) -> IVssBackupComponents {
        self.components.clone().expect("session already torn down")
    }

    /// Taking the requester makes this idempotent. Abort if armed, then explicitly
    /// delete a successful or unresolved snapshot set. Releasing the requester backs
    /// up explicit deletion for auto-release sets.
    pub fn teardown(&mut self) -> Vec<CleanupIssue> {
        let Some(c) = self.components.take() else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        if self.abort_armed {
            issues.extend(abort_backup(&c));
        }
        if !matches!(self.creation, Creation::NotAttempted | Creation::Failed) {
            let (_, issue) = delete_set(&c, self);
            issues.extend(issue);
        }
        drop(c); // release: the backstop for auto-release sets
        issues
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for issue in self.teardown() {
            log::warn!("VSS cleanup: {issue}");
        }
    }
}

fn abort_backup(c: &IVssBackupComponents) -> Option<CleanupIssue> {
    // SAFETY: live interface on its owning thread.
    let hr = unsafe { c.AbortBackup() };
    hr.is_err().then(|| CleanupIssue {
        op: "AbortBackup",
        hr: hres(hr),
        detail: None,
    })
}

/// Deletes the whole set explicitly so that leftover shadows are reported. VSS deletes
/// sequentially and can stop at the first failure even with forced deletion. Keep the
/// count and first undeleted snapshot ID together with the HRESULT.
fn delete_set(
    c: &IVssBackupComponents,
    session: &Session,
) -> (DeletionOutcome, Option<CleanupIssue>) {
    let mut deleted = 0i32;
    let mut nondeleted = GUID::zeroed();
    // SAFETY: writable out pointers. The binding currently coerces them to `*const`.
    let hr = unsafe {
        c.DeleteSnapshots(
            session.set_id,
            VSS_OBJECT_SNAPSHOT_SET,
            true,
            &raw mut deleted,
            &raw mut nondeleted,
        )
    };
    if hr.is_ok() {
        return (DeletionOutcome::Deleted { deleted }, None);
    }
    // Abort can leave the set absent. A set-wide error can also stop at the
    // first missing member, so verify every ID before accepting it. An
    // unresolved creation might still publish snapshots after a lookup.
    if hr == VSS_E_OBJECT_NOT_FOUND
        && session.creation == Creation::Succeeded
        && !session.snapshot_ids.is_empty()
        && session.snapshot_ids.iter().all(|&id| {
            matches!(
                requester::snapshot_properties(c, id, None),
                Err(Error {
                    kind: ErrorKind::Com { hr, .. },
                    ..
                }) if hr == hres(VSS_E_OBJECT_NOT_FOUND)
            )
        })
    {
        return (DeletionOutcome::Deleted { deleted }, None);
    }
    let hr = hres(hr);
    let first = guid(&nondeleted);
    let first_undeleted = (!first.is_nil()).then_some(first);
    let issue = CleanupIssue {
        op: "DeleteSnapshots",
        hr,
        detail: Some(format!(
            "deleted {deleted}; first undeleted {}",
            first_undeleted.map_or_else(|| "unknown".into(), |g| g.to_string())
        )),
    };
    (
        DeletionOutcome::Partial {
            hr,
            deleted,
            first_undeleted,
        },
        Some(issue),
    )
}

/// A confirmed BackupComplete permits diagnostic writer-status collection. The session's
/// implicit abort (its `Drop`) is disarmed before BackupComplete can start, so a panic
/// after delivery never reaches AbortBackup; from then on abort is decided here, once:
/// An expired deadline, a failed initiating call, a definite operation failure, or
/// confirmed cancellation takes the abort path. A timeout or an ambiguous result
/// (including a missing async interface) leaves delivery uncertain: no abort, and no
/// further writer calls. Deletion stays armed and every outcome releases the requester. The
/// caller's repository commit already happened and stands regardless of notification.
fn complete(mut session: Session, budget: Budget) -> Completion {
    const OP: &str = "BackupComplete";
    let c = session.components();
    let mut cleanup = Vec::new();
    session.abort_armed = false;
    // SAFETY: live interface, valid out pointer.
    let outcome = run_async(&budget, OP, |p| unsafe { c.BackupComplete(p) });
    if matches!(
        &outcome,
        Err(_) | Ok(WaitOutcome::Failed(_) | WaitOutcome::Cancelled)
    ) {
        cleanup.extend(abort_backup(&c));
    }
    let notify = outcome.and_then(|outcome| outcome.into_result(OP));
    let writers = if notify.is_ok() {
        check_status(&c, &budget, Phase::Complete)
    } else {
        StatusReport::NotCollected
    };
    let (deletion, issue) = delete_set(&c, &session);
    cleanup.extend(issue);
    // Deletion already ran.
    session.creation = Creation::Failed;
    drop(c);
    cleanup.extend(session.teardown()); // releases the requester
    Completion {
        notify,
        writers,
        deletion,
        cleanup,
    }
}

/// A command from the handle, with the channel its outcome goes back on.
pub(crate) enum Command {
    Complete {
        deadline: Instant,
        reply: Sender<Completion>,
    },
    Abort {
        reply: Sender<Result<(), Error>>,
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
/// teardown issues directly. Actual COM teardown on these abandonment paths
/// remains unverified on Windows.
pub(super) fn run(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    ready: &SyncSender<Ready>,
    commands: &Receiver<Command>,
) {
    let mut warnings = Vec::new();
    let setup = (|| {
        native_only()?;
        let com = ComGuard::init()?;
        if let Some(w) = security()? {
            warnings.push(w);
        }
        Ok::<_, Error>(com)
    })();
    // Declared before the session: COM is uninitialised only after every interface is gone.
    let _com = match setup {
        Ok(com) => com,
        Err(e) => {
            let _ = ready.send(Ready(Some(Err(e))));
            return;
        }
    };
    let (mut session, created) = match requester::create(
        roots,
        opts,
        budget,
        warnings,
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
            if let Err(unread) = reply.send(complete(session, Budget::until(deadline))) {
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
