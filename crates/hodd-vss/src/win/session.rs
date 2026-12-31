//! The requester interface together with the cleanup it owes.

use std::marker::PhantomData;

use windows_core::{BOOL, BSTR, GUID, HRESULT, Interface};

use super::com::{Budget, ComGuard, WaitOutcome, check, com_err, hres, run_async};
use super::status::{self, guid};
use super::sys::*;
use super::volume::{from_pwstr, lossy, nul_terminated};
use crate::error::{CleanupIssue, CleanupStep, Error, ErrorKind, set_label};
use crate::types::{CancelResult, Completion, Guid, Phase, StatusReport, WriterIdentity};

/// What explicit deletion still owes. A set that was never attempted, that VSS definitely did
/// not create, or whose deletion already ran all owe nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SetOwed {
    #[default]
    Nothing,
    /// Creation was attempted and may still publish snapshots.
    Unresolved,
    Created,
}

/// Owns the requester and records which cleanup it still owes: `AbortBackup`, and deletion of
/// the snapshot set. The interface stays private, and every call that changes what is owed is
/// a method here that also records the change. Each obligation is taken just before the call
/// that settles it, so [`teardown`](Self::teardown) and `Drop` never repeat one. The outcome of
/// each is logged with the set id when it is known, whoever is left to receive it: a failed
/// attempt can wait out a retry backoff the process does not survive, and a dropped set has no
/// caller at all.
///
/// The caller owns the order of the backup sequence: one [`start_set`](Self::start_set), then
/// one [`create_shadows`](Self::create_shadows). A second of either would overwrite what the
/// first one owes.
///
/// The borrowed guard keeps COM initialized until the interface is released.
pub(crate) struct Session<'com> {
    components: IVssBackupComponents,
    set_id: GUID,
    snapshot_ids: Vec<GUID>,
    abort_owed: bool,
    set_owed: SetOwed,
    _com: PhantomData<&'com ComGuard>,
}

impl<'com> Session<'com> {
    /// A requester for a non-component copy backup in the auto-release backup context.
    pub fn open(com: &'com ComGuard, budget: &Budget) -> Result<Self, Error> {
        let session = Self::with_context(com, VSS_CTX_BACKUP, budget)?;
        // SAFETY: a live requester on its owning thread.
        budget.call("SetBackupState", || unsafe {
            session
                .components
                .SetBackupState(false, false, VSS_BT_COPY, false)
        })?;
        Ok(session)
    }

    /// A requester that sees every snapshot, for asking whether one exists.
    #[cfg(test)]
    pub fn observer(com: &'com ComGuard, budget: &Budget) -> Result<Self, Error> {
        Self::with_context(com, VSS_CTX_ALL, budget)
    }

    fn with_context(
        _com: &'com ComGuard,
        context: VSS_SNAPSHOT_CONTEXT,
        budget: &Budget,
    ) -> Result<Self, Error> {
        const OP: &str = "CreateVssBackupComponentsInternal";
        let mut raw = std::ptr::null_mut();
        // SAFETY: valid out pointer.
        budget.call(OP, || unsafe {
            CreateVssBackupComponentsInternal(&mut raw)
        })?;
        if raw.is_null() {
            return Err(com_err(OP, E_POINTER));
        }
        // SAFETY: an owned, non-null IVssBackupComponents pointer from the constructor.
        let components = unsafe { IVssBackupComponents::from_raw(raw) };
        // SAFETY: a live requester on its owning thread.
        budget.call("InitializeForBackup", || unsafe {
            components.InitializeForBackup(&BSTR::new())
        })?;
        // SAFETY: as above.
        budget.call("SetContext", || unsafe { components.SetContext(context) })?;
        Ok(Session {
            components,
            set_id: GUID::zeroed(),
            snapshot_ids: Vec::new(),
            abort_owed: false,
            set_owed: SetOwed::Nothing,
            _com: PhantomData,
        })
    }

    /// Nil before [`start_set`](Self::start_set).
    pub fn set_id(&self) -> Guid {
        guid(&self.set_id)
    }

    pub fn snapshot_ids(&self) -> &[GUID] {
        &self.snapshot_ids
    }

    pub fn inventory(&self, budget: &Budget) -> Result<Vec<WriterIdentity>, Error> {
        status::inventory(&self.components, budget)
    }

    pub fn check_status(&self, budget: &Budget, phase: Phase) -> StatusReport {
        status::check_status(&self.components, budget, phase, self.set_id())
    }

    pub fn is_volume_supported(&self, volume: &[u16], budget: &Budget) -> Result<bool, Error> {
        let mut z = nul_terminated(volume);
        let mut supported = BOOL(0);
        // SAFETY: NUL-terminated volume name and writable out pointer.
        budget.call("IsVolumeSupported", || unsafe {
            self.components
                .IsVolumeSupported(GUID::zeroed(), z.as_mut_ptr(), &raw mut supported)
        })?;
        Ok(supported.as_bool())
    }

    /// (device path with one trailing `\`, creation timestamp ticks).
    pub fn snapshot_properties(
        &self,
        id: GUID,
        budget: Option<&Budget>,
    ) -> Result<(Vec<u16>, i64), Error> {
        snapshot_properties(&self.components, id, budget)
    }

    pub fn start_set(&mut self, budget: &Budget) -> Result<(), Error> {
        let mut set_id = GUID::zeroed();
        // SAFETY: live requester, valid out pointer.
        budget.call("StartSnapshotSet", || unsafe {
            self.components.StartSnapshotSet(&mut set_id)
        })?;
        self.set_id = set_id;
        // VSS requires AbortBackup if backup ends after StartSnapshotSet succeeds and
        // before DoSnapshotSet returns. The AbortBackup result and writer callbacks
        // when aborting before PrepareForBackup have not been verified on Windows.
        self.abort_owed = true;
        Ok(())
    }

    pub fn add_volume(&mut self, volume: &[u16], budget: &Budget) -> Result<(), Error> {
        let mut name = nul_terminated(volume);
        let mut id = GUID::zeroed();
        // SAFETY: NUL-terminated volume name, valid out pointer.
        budget.call("AddToSnapshotSet", || unsafe {
            self.components
                .AddToSnapshotSet(name.as_mut_ptr(), GUID::zeroed(), &mut id)
        })?;
        self.snapshot_ids.push(id);
        Ok(())
    }

    /// If writer preparation is unresolved, the owed abort ends the backup.
    pub fn prepare(&self, budget: &Budget) -> Result<(), Error> {
        const OP: &str = "PrepareForBackup";
        // SAFETY: live requester, valid out pointer.
        run_async(budget, OP, |p| unsafe {
            self.components.PrepareForBackup(p)
        })?
        .into_result(OP)
    }

    /// Owes deletion as soon as creation is attempted: even an initiating call error can
    /// leave a set behind. Only a definite operation failure or cancellation clears it.
    /// Cancel returning `S_OK` leaves creation unresolved.
    pub fn create_shadows(&mut self, budget: &Budget) -> Result<(), Error> {
        const OP: &str = "DoSnapshotSet";
        // The closure does not run when the budget is already spent.
        let outcome = run_async(budget, OP, |p| {
            self.set_owed = SetOwed::Unresolved;
            // SAFETY: live requester, valid out pointer.
            unsafe { self.components.DoSnapshotSet(p) }
        })?;
        self.set_owed = match outcome {
            WaitOutcome::Finished => SetOwed::Created,
            WaitOutcome::Failed(_)
            | WaitOutcome::Cancelled
            | WaitOutcome::TimedOut {
                cancel: CancelResult::AlreadyCancelled | CancelResult::OperationFailed(_),
            } => SetOwed::Nothing,
            WaitOutcome::TimedOut { .. } | WaitOutcome::Ambiguous { .. } => SetOwed::Unresolved,
        };
        // Before the checks that follow: they can stall until the process exits.
        if self.set_owed == SetOwed::Created {
            log::info!("{} created", self.label());
        }
        outcome.into_result(OP)
    }

    /// A confirmed BackupComplete permits diagnostic writer-status collection. The abort is
    /// disarmed directly before BackupComplete starts, so a panic after delivery never
    /// reaches AbortBackup, and is owed again only when the backup definitely did not
    /// complete: an expired deadline (the call never started), a failed initiating call, a
    /// definite operation failure, or confirmed cancellation. A timeout or an ambiguous
    /// result (including a missing async interface) leaves delivery uncertain: no abort, and
    /// no further writer calls. Deletion stays owed throughout and every outcome releases the
    /// requester. The caller's repository commit already happened and stands regardless of
    /// notification.
    pub fn complete(mut self, budget: &Budget) -> Completion {
        const OP: &str = "BackupComplete";
        let mut cleanup = Vec::new();
        let outcome = run_async(budget, OP, |p| {
            self.abort_owed = false;
            // SAFETY: live interface, valid out pointer.
            unsafe { self.components.BackupComplete(p) }
        });
        if matches!(
            &outcome,
            Err(_) | Ok(WaitOutcome::Failed(_) | WaitOutcome::Cancelled)
        ) {
            self.abort_owed = true;
            cleanup.extend(self.abort());
        }
        let notify = outcome.and_then(|outcome| outcome.into_result(OP));
        let writers = if notify.is_ok() {
            self.check_status(budget, Phase::Complete)
        } else {
            StatusReport::NotCollected
        };
        let (deleted, issue) = self.delete_set();
        cleanup.extend(issue);
        Completion {
            set_id: self.set_id(),
            notify,
            writers,
            deleted,
            cleanup,
        }
    }

    /// Settles what is owed and releases the requester, which backs up explicit deletion for
    /// auto-release sets.
    pub fn teardown(mut self) -> Vec<CleanupIssue> {
        self.settle()
    }

    fn settle(&mut self) -> Vec<CleanupIssue> {
        let mut issues = Vec::new();
        issues.extend(self.abort());
        issues.extend(self.delete_set().1);
        issues
    }

    fn abort(&mut self) -> Option<CleanupIssue> {
        if !std::mem::take(&mut self.abort_owed) {
            return None;
        }
        // SAFETY: live interface on its owning thread.
        let hr = unsafe { self.components.AbortBackup() };
        if hr.is_err() {
            return Some(self.issue(CleanupStep::Abort, hr));
        }
        log::info!("{}: backup aborted", self.label());
        None
    }

    fn label(&self) -> String {
        set_label(self.set_id())
    }

    fn issue(&self, step: CleanupStep, hr: HRESULT) -> CleanupIssue {
        let issue = CleanupIssue {
            set_id: self.set_id(),
            step,
            hr: hres(hr),
        };
        log::warn!("{issue}");
        issue
    }

    /// Deletes the whole set explicitly so that leftover shadows are reported. VSS deletes
    /// sequentially and can stop at the first failure even with forced deletion. Keep the
    /// count and first undeleted snapshot ID together with the HRESULT. Returns the count,
    /// zero if no deletion is owed.
    fn delete_set(&mut self) -> (i32, Option<CleanupIssue>) {
        let owed = std::mem::take(&mut self.set_owed);
        if owed == SetOwed::Nothing {
            return (0, None);
        }
        let mut deleted = 0i32;
        let mut nondeleted = GUID::zeroed();
        // SAFETY: writable out pointers. The binding currently coerces them to `*const`.
        let hr = unsafe {
            self.components.DeleteSnapshots(
                self.set_id,
                VSS_OBJECT_SNAPSHOT_SET,
                true,
                &raw mut deleted,
                &raw mut nondeleted,
            )
        };
        if hr.is_ok() {
            log::info!("{}: {deleted} shadow copies deleted", self.label());
            return (deleted, None);
        }
        // Abort can leave the set absent. A set-wide error can also stop at the
        // first missing member, so verify every ID before accepting it. An
        // unresolved creation might still publish snapshots after a lookup.
        if hr == VSS_E_OBJECT_NOT_FOUND
            && owed == SetOwed::Created
            && !self.snapshot_ids.is_empty()
            && self.snapshot_ids.iter().all(|&id| {
                matches!(
                    self.snapshot_properties(id, None),
                    Err(Error {
                        kind: ErrorKind::Com { hr, .. },
                        ..
                    }) if hr == hres(VSS_E_OBJECT_NOT_FOUND)
                )
            })
        {
            log::info!(
                "{}: {deleted} shadow copies deleted, all verified absent",
                self.label()
            );
            return (deleted, None);
        }
        let first = guid(&nondeleted);
        let step = CleanupStep::Delete {
            deleted,
            first_undeleted: (!first.is_nil()).then_some(first),
        };
        (deleted, Some(self.issue(step, hr)))
    }
}

/// An unwind after starting the set still reaches abort, deletion and release.
impl Drop for Session<'_> {
    fn drop(&mut self) {
        // Each outcome is logged where it is observed.
        self.settle();
    }
}

fn snapshot_properties(
    c: &IVssBackupComponents,
    id: GUID,
    budget: Option<&Budget>,
) -> Result<(Vec<u16>, i64), Error> {
    const OP: &str = "GetSnapshotProperties";
    struct Free(*mut VSS_SNAPSHOT_PROP);
    impl Drop for Free {
        fn drop(&mut self) {
            // SAFETY: properties filled by a successful GetSnapshotProperties.
            unsafe { VssFreeSnapshotPropertiesInternal(self.0) };
        }
    }
    let mut prop = VSS_SNAPSHOT_PROP::default();
    // SAFETY: valid out pointer.
    let mut get = || unsafe { c.GetSnapshotProperties(id, &mut prop) };
    // Creation is budgeted. The teardown absence probe must run even after expiry.
    match budget {
        Some(budget) => budget.call(OP, get)?,
        None => check(OP, get())?,
    }
    let free = Free(&raw mut prop);
    // SAFETY: `free.0` points at the filled struct; fields are read by value (packed).
    let (dev_ptr, ticks) = unsafe {
        (
            (*free.0).m_pwszSnapshotDeviceObject,
            (*free.0).m_tsCreationTimestamp,
        )
    };
    // SAFETY: VSS returns a NUL-terminated device name.
    let mut device = unsafe { from_pwstr(dev_ptr) };
    drop(free);
    if device.last() != Some(&(b'\\' as u16)) {
        device.push(u16::from(b'\\'));
    }
    // Refused before `verify_root` opens anything assembled from it: the walker and its
    // ancestor check recognise shadow reads by exactly this shape.
    if !crate::path::is_shadow_device(&device) {
        return Err(ErrorKind::BadDevice {
            device: lossy(&device),
        }
        .into());
    }
    Ok((device, ticks))
}
