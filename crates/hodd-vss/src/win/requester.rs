//! Discovers source roots and creates a writer-coordinated shadow set.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use super::com::{Budget, ComGuard};
use super::session::Session;
use super::status::guid;
use super::volume::{self, LiveTopology, lossy, to_path};
use crate::error::{AttemptError, CreateError, CreateHistory, Error, ErrorKind};
use crate::path::{ParsedPath, ShadowMap};
use crate::plan::{self, PlanError, SourceRoot};
use crate::retry;
use crate::types::{
    Created, Phase, Snapshot, SnapshotOptions, StatusReport, WriterIdentity, WriterStatus,
    filetime_to_system_time,
};
use crate::writer::{WriterFinding, WriterPolicy, decide};

// Retry contention and retryable writer failures within the same create budget.
const CREATE_RETRIES: u32 = 2;

#[cfg(all(test, feature = "fault-injection"))]
type AfterSnapshot<'a> = Option<&'a mut dyn FnMut(&Session<'_>) -> Result<(), Error>>;

/// Discovers roots once, then runs fresh requester attempts under the same soft budget
/// using [`retry::run`]. The budget was fixed by the caller before the worker thread
/// started, so worker and COM setup count against it. The caller fills in the COM part of the
/// history, on success and on failure.
pub(crate) fn create<'com>(
    com: &'com ComGuard,
    roots: &[ParsedPath],
    opts: &SnapshotOptions,
    budget: Budget,
    #[cfg(all(test, feature = "fault-injection"))] mut after_snapshot: AfterSnapshot<'_>,
) -> Result<(Session<'com>, Created), CreateError> {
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
        .collect::<Result<Vec<_>, Error>>()?;
    let (drives, mut drive_warnings) =
        plan::stable_drives(before, |drive| volume::discover(drive, &budget));
    let retried = retry::run(
        CREATE_RETRIES,
        || budget.remaining(),
        || retry::jittered_backoff(RandomState::new().build_hasher().finish()),
        |e, backoff| {
            // The failure is also returned in the history, but the process may end before
            // anything is returned.
            log::info!("VSS attempt failed ({e}); retrying in {backoff:?}");
            std::thread::sleep(backoff);
        },
        // `attempt` has fully torn down its requester before returning an error.
        || {
            attempt(
                com,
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
    drive_warnings.append(&mut created.drive_warnings);
    created.drive_warnings = drive_warnings;
    created.history.prior_failures = retried.prior;
    Ok((session, created))
}

fn attempt<'com>(
    com: &'com ComGuard,
    sources: &[SourceRoot],
    drives: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
    #[cfg(all(test, feature = "fault-injection"))] after_snapshot: &mut AfterSnapshot<'_>,
) -> Result<(Session<'com>, Created), Box<AttemptError>> {
    let mut session =
        Session::open(com, budget).map_err(|e| Box::new(AttemptError::new(e.kind)))?;
    let mut findings = Vec::new();
    let result = steps(&mut session, sources, drives, opts, budget, &mut findings);
    #[cfg(all(test, feature = "fault-injection"))]
    let result = result.and_then(|created| {
        if let Some(inject) = after_snapshot {
            inject(&session)?;
        }
        Ok(created)
    });
    match result {
        Ok(mut created) => {
            created.findings = findings;
            Ok((session, created))
        }
        Err(e) => Err(Box::new(AttemptError {
            set_id: Some(session.set_id()).filter(|id| !id.is_nil()),
            kind: e.kind,
            findings,
            cleanup: session.teardown(),
        })),
    }
}

/// Collects one phase's statuses and accepted findings, the latter also when a fatal finding
/// ends the attempt.
fn apply_status(
    policy: &WriterPolicy,
    phase: Phase,
    inventory: &[WriterIdentity],
    report: StatusReport,
    writers: &mut Vec<WriterStatus>,
    warnings: &mut Vec<WriterFinding>,
) -> Result<(), Error> {
    let verdict = decide(policy, phase, inventory, &report);
    if let StatusReport::Collected(list) | StatusReport::Incomplete(list, _) = report {
        writers.extend(list);
    }
    warnings.extend(verdict.warnings);
    if !verdict.fatal.is_empty() {
        return Err(Error::new(ErrorKind::Writers {
            phase,
            findings: verdict.fatal,
        }));
    }
    Ok(())
}

fn steps(
    session: &mut Session<'_>,
    sources: &[SourceRoot],
    drives: &[SourceRoot],
    opts: &SnapshotOptions,
    budget: &Budget,
    findings: &mut Vec<WriterFinding>,
) -> Result<Created, Error> {
    // Establish the required writer inventory before planning volumes.
    let inventory = session.inventory(budget)?;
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
    findings.extend(verdict.warnings);

    // Plan mount traversal and probe volume support before starting a set.
    let plan = plan::plan(sources, &mut LiveTopology { session, budget }).map_err(|e| match e {
        PlanError::Topology(e) => e,
        PlanError::Unsupported { volume } => Error::new(ErrorKind::VolumeNotSupported {
            volume: lossy(&volume),
        }),
        PlanError::MountCycle { volume } => Error::new(ErrorKind::MountCycle {
            volume: lossy(&volume),
        }),
    })?;
    session.start_set(budget)?;
    for v in &plan.volumes {
        session.add_volume(&v.name, budget)?;
    }
    session.prepare(budget)?;
    #[cfg(feature = "fault-injection")]
    if opts.fault_injection().fail_after_prepare {
        return Err(ErrorKind::Injected.into());
    }
    let mut writers = Vec::new();
    let report = session.check_status(budget, Phase::Prepare);
    apply_status(
        opts.writers(),
        Phase::Prepare,
        &inventory,
        report,
        &mut writers,
        findings,
    )?;

    session.create_shadows(budget)?;

    let report = session.check_status(budget, Phase::Snapshot);
    apply_status(
        opts.writers(),
        Phase::Snapshot,
        &inventory,
        report,
        &mut writers,
        findings,
    )?;

    // Read properties for the map. Teardown also uses the IDs to verify absence.
    let mut snapshots = Vec::with_capacity(plan.volumes.len());
    let mut devices = Vec::with_capacity(plan.volumes.len());
    for (v, &id) in plan.volumes.iter().zip(session.snapshot_ids()) {
        let (device, ticks) = session.snapshot_properties(id, Some(budget))?;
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
    let mut drive_warnings = Vec::new();
    let mut verified = Vec::new();
    for drive in drives {
        let Some(volume) = plan.captured(&drive.volume) else {
            continue;
        };
        match volume::verify_root(drive, &devices[volume], opts.below_partly_present(), budget) {
            Ok(()) => verified.push(drive.clone()),
            Err(e) => drive_warnings.push(plan::drive_warning(&drive.original, e.to_string())),
        }
    }
    let map = ShadowMap::from_plan(&plan, &verified, |i| std::mem::take(&mut devices[i]));

    let unverified = crate::writer::warned_instances(findings);
    // A failed phase leaves even writers first seen in the other phase unverified.
    let unavailable = findings
        .iter()
        .any(|finding| matches!(finding, WriterFinding::StatusUnavailable { .. }));
    for w in &mut writers {
        w.consistency_unverified = unavailable || unverified.contains(&w.identity.instance_id);
    }
    budget.finish_create()?;
    let set_id = session.set_id();
    Ok(Created {
        set_id,
        snapshots,
        map,
        inventory,
        writers,
        findings: Vec::new(),
        drive_warnings,
        history: CreateHistory::default(),
    })
}

#[cfg(all(test, feature = "fault-injection"))]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::win::com::{com_err, hres};
    use crate::win::sys::{VSS_E_OBJECT_NOT_FOUND, VSS_E_SNAPSHOT_SET_IN_PROGRESS};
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
        let com = ComGuard::init()?;
        let budget = Budget::until(Instant::now() + Duration::from_mins(10));
        // The portable retry tests assert the exact backoff passed to sleep,
        // the terminal attempt count and the shared budget. Elapsed time here
        // would include a teardown and another snapshot, hiding a missed sleep.
        let mut first_failure = None;
        let (session, created) = create(
            &com,
            &[root],
            &opts,
            budget,
            Some(&mut |attempt| {
                let Some(id) = first_failure else {
                    first_failure = Some(attempt.snapshot_ids()[0]);
                    return Err(com_err(
                        "injected after snapshot",
                        VSS_E_SNAPSHOT_SET_IN_PROGRESS,
                    ));
                };
                assert_ne!(attempt.snapshot_ids()[0], id);
                let error = attempt
                    .snapshot_properties(id, None)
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
        let [prior] = created.history.prior_failures.as_slice() else {
            panic!(
                "expected one prior failure: {:?}",
                created.history.prior_failures
            );
        };
        assert!(prior.cleanup.is_empty(), "{:?}", prior.cleanup);
        // The supervisor puts these details in status even though creation succeeded.
        assert!(created.details().any(|detail| {
            detail.starts_with("VSS attempt 1 failed and was retried: injected after snapshot")
        }));
        assert!(matches!(
            prior.kind,
            ErrorKind::Com { op: "injected after snapshot", hr }
                if hr == hres(VSS_E_SNAPSHOT_SET_IN_PROGRESS)
        ));
        Ok(())
    }
}
