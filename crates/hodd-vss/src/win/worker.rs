//! The worker thread: COM setup, command loop, cleanup state and the abort path (§3, §4).

use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Instant;

use windows_core::GUID;

use super::com::{Budget, ComGuard, WaitOutcome, hres, run_async, security};
use super::requester::{self, Created};
use super::status::{check_status, guid};
use super::sys::*;
use crate::error::{CleanupIssue, Error, ErrorKind, HResult};
use crate::path::ParsedPath;
use crate::types::{Completion, DeletionOutcome, Phase, SnapshotOptions, StatusReport};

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
    pub prepare_attempted: bool,
    pub creation: Creation,
}

impl Session {
    pub fn new(c: IVssBackupComponents) -> Self {
        Session {
            components: Some(c),
            set_id: GUID::zeroed(),
            prepare_attempted: false,
            creation: Creation::NotAttempted,
        }
    }

    pub fn components(&self) -> IVssBackupComponents {
        self.components.clone().expect("session already torn down")
    }

    /// Abort path: `AbortBackup` if Prepare was attempted, `DeleteSnapshots` unless creation
    /// is known not to have happened, then release. Idempotent.
    pub fn teardown(&mut self) -> Vec<CleanupIssue> {
        let Some(c) = self.components.take() else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        if self.prepare_attempted {
            // SAFETY: live interface on its owning thread.
            let hr = unsafe { c.AbortBackup() };
            if hr.is_err() {
                issues.push(CleanupIssue {
                    op: "AbortBackup",
                    hr: hres(hr),
                    detail: None,
                });
            }
        }
        if !matches!(self.creation, Creation::NotAttempted | Creation::Failed)
            && let (
                DeletionOutcome::Partial {
                    hr,
                    deleted,
                    first_undeleted,
                },
                _,
            ) = delete_set(&c, self.set_id)
        {
            issues.push(CleanupIssue {
                op: "DeleteSnapshots",
                hr,
                detail: Some(format!(
                    "deleted {deleted}; first undeleted {}",
                    first_undeleted
                        .map(|g| g.to_string())
                        .unwrap_or_else(|| "unknown".into())
                )),
            });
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

/// `DeleteSnapshots(set, VSS_OBJECT_SNAPSHOT_SET, TRUE)`.
pub(crate) fn delete_set(c: &IVssBackupComponents, set_id: GUID) -> (DeletionOutcome, HResult) {
    let mut deleted = 0i32;
    let mut nondeleted = GUID::zeroed();
    // SAFETY: out pointers derived from &mut (the binding declares them `*const`).
    let hr = unsafe {
        c.DeleteSnapshots(
            set_id,
            VSS_OBJECT_SNAPSHOT_SET,
            true,
            (&raw mut deleted).cast_const(),
            (&raw mut nondeleted).cast_const(),
        )
    };
    let outcome = if hr.is_ok() {
        DeletionOutcome::Deleted { deleted }
    } else {
        let first = guid(&nondeleted);
        DeletionOutcome::Partial {
            hr: hres(hr),
            deleted,
            first_undeleted: (!first.is_nil()).then_some(first),
        }
    };
    (outcome, hres(hr))
}

/// §4.2.
fn complete(mut session: Session, phase_timeout: std::time::Duration) -> Completion {
    let c = session.components();
    let budget = Budget {
        deadline: Instant::now() + phase_timeout,
        phase: phase_timeout,
    };
    let mut cleanup = Vec::new();
    let abort = |cleanup: &mut Vec<CleanupIssue>| {
        // SAFETY: live interface.
        let hr = unsafe { c.AbortBackup() };
        if hr.is_err() {
            cleanup.push(CleanupIssue {
                op: "AbortBackup",
                hr: hres(hr),
                detail: None,
            });
        }
    };
    // SAFETY: live interface, valid out pointer.
    let outcome = run_async(&budget, "BackupComplete", |p| unsafe {
        c.BackupComplete(p)
    });
    let (notify, writers) = match outcome {
        Ok(WaitOutcome::Finished) => {
            let budget = Budget {
                deadline: Instant::now() + phase_timeout,
                phase: phase_timeout,
            };
            (Ok(()), check_status(&c, &budget, Phase::Complete))
        }
        Ok(o @ (WaitOutcome::Failed(_) | WaitOutcome::Cancelled)) => {
            abort(&mut cleanup);
            (o.into_result("BackupComplete"), StatusReport::NotCollected)
        }
        Ok(o @ (WaitOutcome::TimedOut { .. } | WaitOutcome::Ambiguous { .. })) => {
            (o.into_result("BackupComplete"), StatusReport::NotCollected)
        }
        Err(e) => {
            abort(&mut cleanup);
            (Err(e), StatusReport::NotCollected)
        }
    };
    let (deletion, _) = delete_set(&c, session.set_id);
    if let DeletionOutcome::Partial { hr, deleted, .. } = &deletion {
        cleanup.push(CleanupIssue {
            op: "DeleteSnapshots",
            hr: *hr,
            detail: Some(format!("deleted {deleted}")),
        });
    }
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
    Complete,
    Abort,
}

pub(crate) enum Exit {
    Completed(Completion),
    Aborted(Result<(), Error>),
    Failed,
}

fn native_only() -> Result<(), Error> {
    let (mut process, mut native) = (0u16, 0u16);
    // SAFETY: pseudo-handle of this process; valid out pointers.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
    if !ok.as_bool() {
        return Err(Error::new(ErrorKind::Win32 {
            op: "IsWow64Process2",
            path: None,
            source: std::io::Error::last_os_error(),
        }));
    }
    if i32::from(process) != IMAGE_FILE_MACHINE_UNKNOWN {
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
    roots: Vec<ParsedPath>,
    opts: SnapshotOptions,
    ready: SyncSender<Result<Created, Error>>,
    commands: Receiver<Command>,
) -> Exit {
    let mut warnings = Vec::new();
    let setup = (|| {
        native_only()?;
        let com = ComGuard::init()?;
        if let Some(w) = security(opts.com)? {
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
    let (mut session, created) = match requester::create(&roots, &opts, warnings) {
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
        Ok(Command::Complete) => Exit::Completed(complete(session, opts.phase_timeout)),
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
