//! Discovers source roots and creates a writer-coordinated shadow set.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use windows_core::{BSTR, GUID, Interface};

use super::com::{Budget, WaitOutcome, check, com_err, run_async};
use super::status::{self, guid};
use super::sys::*;
use super::volume::{self, LiveTopology, from_pwstr, lossy, nul_terminated, to_path};
use super::worker::{Creation, Session};
use crate::error::{Error, ErrorKind};
use crate::path::{BlockReason, ParsedPath, ShadowMap};
use crate::plan::{self, PlanError, SourceRoot};
use crate::retry;
use crate::types::{
    CancelResult, Guid, Phase, Snapshot, SnapshotOptions, StatusReport, WriterIdentity,
    WriterStatus, filetime_to_system_time,
};
use crate::writer::{WriterFinding, WriterPolicy, decide};

/// Plain-data result of a successful create, handed to the caller's thread.
#[derive(Debug)]
pub(crate) struct Created {
    pub set_id: Guid,
    pub snapshots: Vec<Snapshot>,
    pub skipped: Vec<(String, BlockReason)>,
    pub map: ShadowMap,
    pub inventory: Vec<WriterIdentity>,
    pub writers: Vec<WriterStatus>,
    pub writer_warnings: Vec<WriterFinding>,
    pub warnings: Vec<String>,
    pub attempts: u32,
    pub prior_failures: Vec<Error>,
}

/// Discovers roots once, then runs fresh requester attempts under the same soft budget
/// using [`retry::run`]. The budget was fixed by the caller before the worker thread
/// started, so worker and COM setup count against it.
///
/// The real clock, jitter and sleep are supplied here rather than taken as parameters:
/// the retry decisions are tested on Linux through `retry::run`'s closures, and no test
/// deliberately drives the live retry path (the Windows fault case injects a permanent
/// error). A test that does belongs on the `fault-injection` seam, with its own backoff.
pub(crate) fn create(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    mut warnings: Vec<String>,
) -> Result<(Session, Created), Error> {
    let sources = roots
        .iter()
        .map(|root| volume::discover(root, &budget))
        .collect::<Result<Vec<_>, _>>()?;
    let retried = retry::run(
        opts.retries(),
        || budget.remaining(),
        || retry::jittered_backoff(RandomState::new().build_hasher().finish()),
        |e, backoff| {
            // Debug only: the failure is returned in `prior_failures` and the caller
            // reports it, so it is logged once.
            log::debug!("VSS attempt failed ({e}); retrying in {backoff:?}");
            std::thread::sleep(backoff);
        },
        // `attempt` has fully torn down its requester before returning an error.
        || attempt(&sources, opts, &budget),
    )?;
    let (session, mut created) = retried.value;
    warnings.append(&mut created.warnings);
    created.warnings = warnings;
    created.attempts = retried.attempts;
    created.prior_failures = retried.prior;
    Ok((session, created))
}

fn attempt(
    sources: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
) -> Result<(Session, Created), Error> {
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
    let mut session = Session::new(components);
    match steps(&mut session, sources, opts, budget) {
        Ok(created) => Ok((session, created)),
        Err(mut e) => {
            e.cleanup.extend(session.teardown());
            Err(e)
        }
    }
}

fn apply_status(
    policy: &WriterPolicy,
    phase: Phase,
    inventory: &[WriterIdentity],
    report: StatusReport,
    writers: &mut Vec<WriterStatus>,
    warnings: &mut Vec<WriterFinding>,
) -> Result<(), Error> {
    let verdict = decide(policy, phase, inventory, &report);
    if let StatusReport::Collected(list) = report {
        writers.extend(list);
    }
    if !verdict.fatal.is_empty() {
        return Err(Error::new(ErrorKind::Writers {
            phase,
            findings: verdict.fatal,
        }));
    }
    warnings.extend(verdict.warnings);
    Ok(())
}

fn steps(
    session: &mut Session,
    sources: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
) -> Result<Created, Error> {
    let c = session.components();
    // Use the auto-release backup context and declare a non-component copy backup.
    // SAFETY (all calls below): `c` is a live requester on its owning thread; out pointers are
    // valid for the duration of each call.
    budget.call("InitializeForBackup", || unsafe {
        c.InitializeForBackup(&BSTR::new())
    })?;
    budget.call("SetContext", || unsafe { c.SetContext(VSS_CTX_BACKUP) })?;
    budget.call("SetBackupState", || unsafe {
        c.SetBackupState(false, false, VSS_BT_COPY, false)
    })?;

    // Establish the required writer inventory before planning volumes.
    let inventory = status::inventory(&c, budget)?;
    let verdict = decide(
        opts.writers(),
        Phase::Inventory,
        &inventory,
        &StatusReport::NotCollected,
    );
    if !verdict.fatal.is_empty() {
        return Err(Error::new(ErrorKind::Writers {
            phase: Phase::Inventory,
            findings: verdict.fatal,
        }));
    }
    let mut writer_warnings = verdict.warnings;

    // Plan mount traversal and probe volume support before starting a set.
    let plan = plan::plan(
        sources,
        opts.mounts(),
        opts.unsupported(),
        &mut LiveTopology {
            components: &c,
            budget,
        },
    )
    .map_err(|e| match e {
        PlanError::Topology(e) => e,
        PlanError::Unsupported { volume } => Error::new(ErrorKind::VolumeNotSupported {
            volume: lossy(&volume),
        }),
        PlanError::MountCycle { volume } => Error::new(ErrorKind::MountCycle {
            volume: lossy(&volume),
        }),
        PlanError::OverlappingMounts {
            volume,
            outer,
            inner,
        } => Error::new(ErrorKind::OverlappingMounts {
            volume: lossy(&volume),
            folders: Box::new((
                lossy(&outer.join(&crate::path::BACKSLASH)),
                lossy(&inner.join(&crate::path::BACKSLASH)),
            )),
        }),
    })?;
    let volumes = plan.snapshot_volumes();
    if volumes.is_empty() {
        return Err(Error::new(ErrorKind::NothingToSnapshot));
    }

    let mut set_id = GUID::zeroed();
    budget.call("StartSnapshotSet", || unsafe {
        c.StartSnapshotSet(&mut set_id)
    })?;
    session.set_id = set_id;
    // VSS requires AbortBackup if backup ends after StartSnapshotSet succeeds and
    // before DoSnapshotSet returns. The AbortBackup result and writer callbacks
    // when aborting before PrepareForBackup have not been verified on Windows.
    session.abort_armed = true;

    let mut snap_ids = Vec::with_capacity(volumes.len());
    for &v in &volumes {
        let mut name = nul_terminated(&plan.volumes[v].name);
        let mut id = GUID::zeroed();
        budget.call("AddToSnapshotSet", || unsafe {
            c.AddToSnapshotSet(name.as_mut_ptr(), GUID::zeroed(), &mut id)
        })?;
        session.snapshot_ids.push(id);
        snap_ids.push((v, id));
    }
    // If writer preparation is unresolved, end the backup through the armed abort.
    run_async(budget, "PrepareForBackup", |p| unsafe {
        c.PrepareForBackup(p)
    })?
    .into_result("PrepareForBackup")?;
    #[cfg(feature = "fault-injection")]
    if opts.fault_injection().fail_after_prepare {
        return Err(ErrorKind::Injected.into());
    }
    let mut writers = Vec::new();
    let report = status::check_status(&c, budget, Phase::Prepare);
    apply_status(
        opts.writers(),
        Phase::Prepare,
        &inventory,
        report,
        &mut writers,
        &mut writer_warnings,
    )?;

    // Arm deletion as soon as creation is attempted. Even an initiating call error
    // can leave a set behind. Skip explicit deletion only on a definite operation
    // failure or cancellation. Cancel returning S_OK leaves creation unresolved.
    let outcome = run_async(budget, "DoSnapshotSet", |p| {
        session.creation = Creation::Unresolved;
        unsafe { c.DoSnapshotSet(p) }
    })?;
    session.creation = match outcome {
        WaitOutcome::Finished => Creation::Succeeded,
        WaitOutcome::Failed(_)
        | WaitOutcome::Cancelled
        | WaitOutcome::TimedOut {
            cancel: CancelResult::AlreadyCancelled | CancelResult::OperationFailed(_),
        } => Creation::Failed,
        WaitOutcome::TimedOut { .. } | WaitOutcome::Ambiguous { .. } => Creation::Unresolved,
    };
    outcome.into_result("DoSnapshotSet")?;

    let report = status::check_status(&c, budget, Phase::Snapshot);
    apply_status(
        opts.writers(),
        Phase::Snapshot,
        &inventory,
        report,
        &mut writers,
        &mut writer_warnings,
    )?;

    // Read properties for the map. Teardown also uses the IDs to verify absence.
    let mut snapshots = Vec::with_capacity(snap_ids.len());
    let mut devices: Vec<Option<Vec<u16>>> = vec![None; plan.volumes.len()];
    for (v, id) in snap_ids {
        let (device, ticks) = snapshot_properties(&c, id, Some(budget))?;
        let created = filetime_to_system_time(ticks).ok_or(ErrorKind::BadTimestamp { ticks })?;
        snapshots.push(Snapshot {
            volume: lossy(&plan.volumes[v].name),
            snapshot_id: guid(&id),
            device: to_path(&device),
            created,
        });
        devices[v] = Some(device);
    }
    let mut map = ShadowMap::from_plan(&plan, |i| devices[i].clone());
    let mut warnings = Vec::new();
    volume::verify_edges(&mut map, &mut warnings, budget)?;

    let unverified = crate::writer::warned_instances(&writer_warnings);
    // A failed phase leaves even writers first seen in the other phase unverified.
    let unavailable = writer_warnings
        .iter()
        .any(|finding| matches!(finding, WriterFinding::StatusUnavailable { .. }));
    for w in &mut writers {
        w.consistency_unverified = unavailable || unverified.contains(&w.identity.instance_id);
    }
    // Keep the final deadline checkpoint even when there were no mount edges to verify.
    budget.check("FinishCreate")?;
    Ok(Created {
        set_id: guid(&session.set_id),
        snapshots,
        skipped: plan
            .skipped()
            .into_iter()
            .map(|(n, r)| (lossy(&n), r))
            .collect(),
        map,
        inventory,
        writers,
        writer_warnings,
        warnings,
        attempts: 1,
        prior_failures: Vec::new(),
    })
}

/// (device path with one trailing `\`, creation timestamp ticks).
pub(crate) fn snapshot_properties(
    c: &IVssBackupComponents,
    id: GUID,
    budget: Option<&Budget>,
) -> Result<(Vec<u16>, i64), Error> {
    const OP: &str = "GetSnapshotProperties";
    // Creation is budgeted. The teardown absence probe must run even after expiry.
    if let Some(budget) = budget {
        budget.check(OP)?;
    }
    struct Free(*mut VSS_SNAPSHOT_PROP);
    impl Drop for Free {
        fn drop(&mut self) {
            // SAFETY: properties filled by a successful GetSnapshotProperties.
            unsafe { VssFreeSnapshotPropertiesInternal(self.0) };
        }
    }
    let mut prop = VSS_SNAPSHOT_PROP::default();
    // SAFETY: valid out pointer.
    check(OP, unsafe { c.GetSnapshotProperties(id, &mut prop) })?;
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
    // Refused before `verify_edges` opens anything assembled from it: the walker and its
    // ancestor check recognise shadow reads by exactly this shape.
    if !crate::path::is_shadow_device(&device) {
        return Err(ErrorKind::BadDevice {
            device: lossy(&device),
        }
        .into());
    }
    Ok((device, ticks))
}
