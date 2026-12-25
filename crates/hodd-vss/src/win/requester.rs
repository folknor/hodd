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
use crate::path::{ParsedPath, ShadowMap};
use crate::plan::{self, PlanError, SourceRoot};
use crate::retry;
use crate::types::{
    CancelResult, Guid, Phase, Snapshot, SnapshotOptions, StatusReport, WriterIdentity,
    WriterStatus, filetime_to_system_time,
};
use crate::writer::{WriterFinding, WriterPolicy, decide};

// Retry contention and retryable writer failures within the same create budget.
const CREATE_RETRIES: u32 = 2;

#[cfg(all(test, feature = "fault-injection"))]
type AfterSnapshot<'a> = Option<&'a mut dyn FnMut(&Session) -> Result<(), Error>>;

/// Plain-data result of a successful create, handed to the caller's thread.
#[derive(Debug)]
pub(crate) struct Created {
    pub set_id: Guid,
    pub snapshots: Vec<Snapshot>,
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
pub(crate) fn create(
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    warnings: Vec<String>,
    #[cfg(all(test, feature = "fault-injection"))] mut after_snapshot: AfterSnapshot<'_>,
) -> Result<(Session, Created), Error> {
    // The drives' own directories, for the metadata of what lies above a root. Failing to
    // find one only costs that metadata. The lookups do share the budget, so with little of
    // it left they can still be what makes a later mandatory step run out.
    let mut letters = Vec::new();
    for root in roots {
        let drive = root.drive_path();
        if !letters.contains(&drive) {
            letters.push(drive);
        }
    }
    let before = letters
        .into_iter()
        .map(|drive| {
            let found = volume::discover(&drive, &budget);
            (drive, found)
        })
        .collect();
    let sources = roots
        .iter()
        .map(|root| volume::discover(root, &budget))
        .collect::<Result<Vec<_>, _>>()?;
    let (drives, drive_warnings) =
        plan::stable_drives(before, |drive| volume::discover(drive, &budget));
    let retried = retry::run(
        CREATE_RETRIES,
        || budget.remaining(),
        || retry::jittered_backoff(RandomState::new().build_hasher().finish()),
        |e, backoff| {
            // Debug only: the failure is returned in `prior_failures` and the caller
            // reports it, so it is logged once.
            log::debug!("VSS attempt failed ({e}); retrying in {backoff:?}");
            std::thread::sleep(backoff);
        },
        // `attempt` has fully torn down its requester before returning an error.
        || {
            attempt(
                &sources,
                &drives,
                opts,
                &budget,
                #[cfg(all(test, feature = "fault-injection"))]
                &mut after_snapshot,
            )
        },
    )?;
    let (session, mut created) = retried.value;
    created
        .warnings
        .splice(0..0, warnings.into_iter().chain(drive_warnings));
    created.attempts = retried.attempts;
    created.prior_failures = retried.prior;
    Ok((session, created))
}

/// A requester on this thread, initialized for backup. The caller sets its context.
pub(crate) fn new_components(budget: &Budget) -> Result<IVssBackupComponents, Error> {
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
    Ok(components)
}

fn attempt(
    sources: &[SourceRoot],
    drives: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
    #[cfg(all(test, feature = "fault-injection"))] after_snapshot: &mut AfterSnapshot<'_>,
) -> Result<(Session, Created), Error> {
    // An initialized requester has nothing to clean up yet beyond its release.
    let mut session = Session::new(new_components(budget)?);
    let result = steps(&mut session, sources, drives, opts, budget);
    #[cfg(all(test, feature = "fault-injection"))]
    let result = result.and_then(|created| {
        if let Some(inject) = after_snapshot {
            inject(&session)?;
        }
        Ok(created)
    });
    match result {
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
    drives: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
) -> Result<Created, Error> {
    let c = session.components();
    // Use the auto-release backup context and declare a non-component copy backup.
    // SAFETY (all calls below): `c` is a live requester on its owning thread; out pointers are
    // valid for the duration of each call.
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
    let mut set_id = GUID::zeroed();
    budget.call("StartSnapshotSet", || unsafe {
        c.StartSnapshotSet(&mut set_id)
    })?;
    session.set_id = set_id;
    // VSS requires AbortBackup if backup ends after StartSnapshotSet succeeds and
    // before DoSnapshotSet returns. The AbortBackup result and writer callbacks
    // when aborting before PrepareForBackup have not been verified on Windows.
    session.abort_armed = true;

    for v in &plan.volumes {
        let mut name = nul_terminated(&v.name);
        let mut id = GUID::zeroed();
        budget.call("AddToSnapshotSet", || unsafe {
            c.AddToSnapshotSet(name.as_mut_ptr(), GUID::zeroed(), &mut id)
        })?;
        session.snapshot_ids.push(id);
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
    let mut snapshots = Vec::with_capacity(plan.volumes.len());
    let mut devices = Vec::with_capacity(plan.volumes.len());
    for (v, &id) in plan.volumes.iter().zip(&session.snapshot_ids) {
        let (device, ticks) = snapshot_properties(&c, id, Some(budget))?;
        let created = filetime_to_system_time(ticks).ok_or(ErrorKind::BadTimestamp { ticks })?;
        snapshots.push(Snapshot {
            volume: lossy(&v.name),
            snapshot_id: guid(&id),
            device: to_path(&device),
            created,
        });
        devices.push(device);
    }
    for (source, root) in sources.iter().zip(&plan.roots) {
        volume::verify_root(
            source,
            &devices[root.volume],
            opts.below_partly_present(),
            budget,
        )?;
    }
    // A drive must lead to the same directory in the shadow, like a root, but only its
    // ancestors' metadata depends on it.
    let mut warnings = Vec::new();
    let mut verified = Vec::new();
    for drive in drives {
        let Some(volume) = plan.captured(&drive.volume) else {
            continue;
        };
        match volume::verify_root(drive, &devices[volume], opts.below_partly_present(), budget) {
            Ok(()) => verified.push(drive.clone()),
            Err(e) => warnings.push(plan::drive_warning(&drive.original, &e.to_string())),
        }
    }
    let map = ShadowMap::from_plan(&plan, &verified, |i| std::mem::take(&mut devices[i]));

    let unverified = crate::writer::warned_instances(&writer_warnings);
    // A failed phase leaves even writers first seen in the other phase unverified.
    let unavailable = writer_warnings
        .iter()
        .any(|finding| matches!(finding, WriterFinding::StatusUnavailable { .. }));
    for w in &mut writers {
        w.consistency_unverified = unavailable || unverified.contains(&w.identity.instance_id);
    }
    budget.check("FinishCreate")?;
    Ok(Created {
        set_id: guid(&session.set_id),
        snapshots,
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

#[cfg(all(test, feature = "fault-injection"))]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::win::com::{ComGuard, hres, security};
    use crate::writer::OtherWriters;

    #[test]
    #[ignore = "needs an elevated Windows VM"]
    fn create_retries_after_deleting_the_failed_snapshot() -> anyhow::Result<()> {
        let exe = std::env::current_exe()?;
        let root = exe.parent().expect("the executable has a parent directory");
        let root = crate::path::parse(&root.as_os_str().encode_wide().collect::<Vec<_>>())?;
        let opts = SnapshotOptions::new(WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Warn,
        });
        let _com = ComGuard::init()?;
        let warnings = security()?.into_iter().collect();
        let budget = Budget::until(Instant::now() + Duration::from_mins(10));
        let mut first_failure = None;
        let (mut session, created) = create(
            &[root],
            &opts,
            budget,
            warnings,
            Some(&mut |attempt| {
                let Some((id, failed_at)) = first_failure else {
                    first_failure = Some((attempt.snapshot_ids[0], Instant::now()));
                    return Err(com_err(
                        "injected after snapshot",
                        VSS_E_SNAPSHOT_SET_IN_PROGRESS,
                    ));
                };
                assert!(failed_at.elapsed() >= retry::jittered_backoff(0));
                assert_ne!(attempt.snapshot_ids[0], id);
                let error = snapshot_properties(&attempt.components(), id, None)
                    .expect_err("the previous attempt's snapshot must already be gone");
                assert!(matches!(
                    error.kind,
                    ErrorKind::Com { hr, .. } if hr == hres(VSS_E_OBJECT_NOT_FOUND)
                ));
                Ok(())
            }),
        )?;
        let cleanup = session.teardown();
        assert!(cleanup.is_empty(), "{cleanup:?}");
        assert_eq!(created.attempts, 2);
        let [prior] = created.prior_failures.as_slice() else {
            panic!("expected one prior failure: {:?}", created.prior_failures);
        };
        assert!(prior.cleanup.is_empty(), "{:?}", prior.cleanup);
        assert!(matches!(
            prior.kind,
            ErrorKind::Com { op: "injected after snapshot", hr }
                if hr == hres(VSS_E_SNAPSHOT_SET_IN_PROGRESS)
        ));
        Ok(())
    }
}
