//! The worker thread: COM setup, command loop, cleanup state and the abort path.

use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Instant;

use windows_core::GUID;

use super::com::{Budget, ComGuard, WaitOutcome, hres, run_async, security};
use super::requester::{self, Created};
use super::status::{check_status, guid};
use super::sys::*;
use crate::error::{CleanupIssue, Error, ErrorKind};
use crate::path::ParsedPath;
use crate::types::{Completion, DeletionOutcome, Phase, SnapshotOptions, StatusReport};
use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_UNKNOWN;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Creation {
    NotAttempted,
    Unresolved,
    Succeeded,
    Failed,
}

/// Worker-owned cleanup state. Dropping an armed session runs the abort path, so an unwind
/// after Prepare still reaches abort and release.
pub(crate) struct Session {
    components: Option<IVssBackupComponents>,
    pub set_id: GUID,
    pub snapshot_ids: Vec<GUID>,
    pub prepare_attempted: bool,
    pub creation: Creation,
}

impl Session {
    pub fn new(c: IVssBackupComponents) -> Self {
        Session {
            components: Some(c),
            set_id: GUID::zeroed(),
            snapshot_ids: Vec::new(),
            prepare_attempted: false,
            creation: Creation::NotAttempted,
        }
    }

    pub fn components(&self) -> IVssBackupComponents {
        self.components.clone().expect("session already torn down")
    }

    /// Taking the requester makes this idempotent. Abort if Prepare was attempted, even if
    /// VSS may already have notified writers, then explicitly delete a successful or
    /// unresolved snapshot set. Releasing the requester backs up explicit deletion for
    /// auto-release sets.
    pub fn teardown(&mut self) -> Vec<CleanupIssue> {
        let Some(c) = self.components.take() else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        if self.prepare_attempted {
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
    // SAFETY: out pointers derived from &mut (the binding declares them `*const`).
    let hr = unsafe {
        c.DeleteSnapshots(
            session.set_id,
            VSS_OBJECT_SNAPSHOT_SET,
            true,
            (&raw mut deleted).cast_const(),
            (&raw mut nondeleted).cast_const(),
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
                requester::snapshot_properties(c, id),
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

/// A confirmed BackupComplete permits diagnostic writer-status collection. An expired
/// deadline before initiation or a definite notification failure takes the abort path.
/// A timeout or ambiguous wait leaves delivery uncertain, so skip further writer calls.
/// Every returned outcome still attempts deletion and releases the requester. The caller's
/// repository commit already happened and stands regardless of notification outcome.
fn complete(mut session: Session, budget: Budget) -> Completion {
    let c = session.components();
    let mut cleanup = Vec::new();
    // SAFETY: live interface, valid out pointer.
    let outcome = run_async(&budget, "BackupComplete", |p| unsafe {
        c.BackupComplete(p)
    });
    let (notify, writers) = match outcome {
        Ok(WaitOutcome::Finished) => (Ok(()), check_status(&c, &budget, Phase::Complete)),
        Ok(o @ (WaitOutcome::Failed(_) | WaitOutcome::Cancelled)) => {
            cleanup.extend(abort_backup(&c));
            (o.into_result("BackupComplete"), StatusReport::NotCollected)
        }
        Ok(o @ (WaitOutcome::TimedOut { .. } | WaitOutcome::Ambiguous { .. })) => {
            (o.into_result("BackupComplete"), StatusReport::NotCollected)
        }
        Err(e) => {
            cleanup.extend(abort_backup(&c));
            (Err(e), StatusReport::NotCollected)
        }
    };
    let (deletion, issue) = delete_set(&c, &session);
    cleanup.extend(issue);
    // Disarm: deletion already ran; never AbortBackup after a confirmed BackupComplete.
    session.prepare_attempted = false;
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

pub(crate) enum Command {
    Complete { deadline: Instant },
    Abort,
}

pub(crate) enum Exit {
    Completed(Completion),
    Aborted(Result<(), Error>),
    Failed,
}

// Reject all emulation, including x64 on ARM64. The project requires a native
// requester even on WOW layers beyond the restriction on 32-bit requesters.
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
    if process != IMAGE_FILE_MACHINE_UNKNOWN {
        return Err(Error::new(ErrorKind::NotNative));
    }
    Ok(())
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

/// Thread body.
pub(crate) fn run(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    ready: &SyncSender<Result<Created, Error>>,
    commands: &Receiver<Command>,
) -> Exit {
    let mut warnings = Vec::new();
    let setup = (|| {
        native_only()?;
        let com = ComGuard::init()?;
        if let Some(w) = security(opts.com())? {
            warnings.push(w);
        }
        Ok::<_, Error>(com)
    })();
    // Declared before the session: COM is uninitialised only after every interface is gone.
    let _com = match setup {
        Ok(com) => com,
        Err(e) => {
            let _ = ready.send(Err(e));
            return Exit::Failed;
        }
    };
    let (mut session, created) = match requester::create(roots, opts, warnings) {
        Ok(ok) => ok,
        Err(e) => {
            let _ = ready.send(Err(e));
            return Exit::Failed;
        }
    };
    if ready.send(Ok(created)).is_err() {
        for issue in session.teardown() {
            log::warn!("VSS cleanup: {issue}");
        }
        return Exit::Aborted(Ok(()));
    }
    match commands.recv() {
        // The finish budget is the caller's deadline alone, never the create options: the
        // create's time-left cap says nothing about how long the finish may take.
        Ok(Command::Complete { deadline }) => {
            Exit::Completed(complete(session, Budget::until(deadline)))
        }
        Ok(Command::Abort) => Exit::Aborted(abort_result(session.teardown())),
        Err(_) => {
            // Handle dropped: nobody is left to receive the issues.
            for issue in session.teardown() {
                log::warn!("VSS cleanup after drop: {issue}");
            }
            Exit::Aborted(Ok(()))
        }
    }
}
