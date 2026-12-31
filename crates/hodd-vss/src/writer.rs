//! Writer policy and its evaluation. Portable and pure.

use std::fmt;

use crate::types::{Guid, Phase, WriterIdentity, WriterState, WriterStatus};

#[cfg(any(windows, test))]
use crate::types::StatusReport;

/// Which writers matter. No default: the caller decides per host before the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterPolicy {
    pub required: Vec<WriterSelector>,
    pub others: OtherWriters,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterSelector {
    /// Writer class id (e.g. SQL Writer's).
    Class(Guid),
    /// Exact writer name (e.g. `"NTDS"`).
    Name(String),
}

impl fmt::Display for WriterSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Class(id) => write!(f, "class {id}"),
            Self::Name(name) => write!(f, "`{name}`"),
        }
    }
}

impl WriterSelector {
    pub fn matches(&self, id: &WriterIdentity) -> bool {
        match self {
            WriterSelector::Class(g) => id.class_id == *g,
            WriterSelector::Name(n) => id.name == *n,
        }
    }
}

/// Treatment of writers not named by any required selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherWriters {
    Fail,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterFinding {
    /// A required selector matched no writer in the inventory.
    MissingSelector(WriterSelector),
    /// Inventoried, but absent from a phase's status.
    MissingInstance {
        identity: WriterIdentity,
        phase: Phase,
    },
    /// Failed/unknown state or a failure HRESULT.
    Failed(WriterStatus),
    /// `GatherWriterStatus` (or reading its records) failed: health unknown.
    StatusUnavailable {
        phase: Phase,
        error: String,
        /// Inventory instances whose status could not be verified in this phase.
        instances: Box<[Guid]>,
    },
}

impl fmt::Display for WriterFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSelector(selector) => write!(f, "required writer {selector} not present"),
            Self::MissingInstance { identity, phase } => {
                write!(
                    f,
                    "writer `{}` missing from the {phase} status",
                    identity.name
                )
            }
            Self::Failed(status) => write!(
                f,
                "writer `{}` {} in the {} status (failure {})",
                status.identity.name, status.state, status.phase, status.failure
            ),
            Self::StatusUnavailable { phase, error, .. } => {
                write!(f, "writer status unavailable at {phase}: {error}")
            }
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub fatal: Vec<WriterFinding>,
    pub warnings: Vec<WriterFinding>,
}

#[cfg(any(windows, test))]
pub(crate) fn warned_instances(warnings: &[WriterFinding]) -> Vec<Guid> {
    let mut instances = Vec::new();
    for finding in warnings {
        match finding {
            WriterFinding::MissingInstance { identity, .. } => instances.push(identity.instance_id),
            WriterFinding::Failed(status) => instances.push(status.identity.instance_id),
            WriterFinding::StatusUnavailable {
                instances: affected,
                ..
            } => {
                instances.extend_from_slice(affected);
            }
            WriterFinding::MissingSelector(_) => {}
        }
    }
    instances
}

/// Whether a status is a good one in the phase it was gathered for. At `Phase::Complete` a
/// writer may still show as waiting: VSS documents no state that it must have reached, and
/// waiting without a failure code is no failure.
fn healthy(s: &WriterStatus) -> bool {
    if s.failure.0 != 0 {
        return false;
    }
    let phase = s.phase;
    match s.state {
        WriterState::Stable => true,
        WriterState::WaitingForFreeze => phase == Phase::Prepare,
        WriterState::WaitingForBackupComplete => {
            matches!(phase, Phase::Snapshot | Phase::Complete)
        }
        _ => false,
    }
}

/// One [`WriterFinding::Failed`] for each unhealthy writer.
pub(crate) fn failed(statuses: &[WriterStatus]) -> impl Iterator<Item = WriterFinding> {
    statuses
        .iter()
        .filter(|s| !healthy(s))
        .map(|s| WriterFinding::Failed(s.clone()))
}

/// Evaluates writer health for one phase of a create. At `Phase::Inventory`, `statuses`
/// is ignored and only the required selectors are checked against the inventory. Later phases
/// track every matching instance by ID, including multiple instances of one class.
/// A missing or unhealthy required instance blocks creation. Other instances
/// follow [`OtherWriters`]. Unavailable status is fatal under [`OtherWriters::Fail`]
/// even with an empty inventory, or if any required writer matched. Otherwise it is
/// a warning. The requester still treats failed backup operations such as
/// PrepareForBackup as errors under any writer policy.
///
/// Not for `Phase::Complete`: the data is committed by then, so a policy has nothing left to
/// refuse. [`Completion::findings`](crate::Completion::findings) judges those statuses.
#[cfg(any(windows, test))]
pub(crate) fn decide(
    policy: &WriterPolicy,
    phase: Phase,
    inventory: &[WriterIdentity],
    statuses: &StatusReport,
) -> Verdict {
    let mut v = Verdict::default();
    let mut required_ids: Vec<Guid> = Vec::new();
    for sel in &policy.required {
        let matched: Vec<_> = inventory.iter().filter(|i| sel.matches(i)).collect();
        if matched.is_empty() {
            v.fatal.push(WriterFinding::MissingSelector(sel.clone()));
        }
        required_ids.extend(matched.iter().map(|i| i.instance_id));
    }
    if phase == Phase::Inventory {
        return v;
    }
    let other_fatal = policy.others == OtherWriters::Fail;
    let push = |v: &mut Verdict, required: bool, f: WriterFinding| {
        if required || other_fatal {
            v.fatal.push(f);
        } else {
            v.warnings.push(f);
        }
    };
    if let StatusReport::Collected(list) = statuses {
        for id in inventory {
            if !list
                .iter()
                .any(|s| s.identity.instance_id == id.instance_id)
            {
                let required = required_ids.contains(&id.instance_id);
                push(
                    &mut v,
                    required,
                    WriterFinding::MissingInstance {
                        identity: id.clone(),
                        phase,
                    },
                );
            }
        }
    } else {
        // A prefix can establish failure, never health. Keep the same policy
        // and consistency flags as a gather that returned no rows.
        let error = match statuses {
            StatusReport::Unavailable(e) | StatusReport::Incomplete(_, e) => e.to_string(),
            _ => "not collected".into(),
        };
        push(
            &mut v,
            !required_ids.is_empty(),
            WriterFinding::StatusUnavailable {
                phase,
                error,
                instances: inventory.iter().map(|id| id.instance_id).collect(),
            },
        );
    }
    for s in statuses.rows() {
        if !healthy(s) {
            let required = required_ids.contains(&s.identity.instance_id);
            push(&mut v, required, WriterFinding::Failed(s.clone()));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Error, ErrorKind, HResult};

    fn g(n: u32) -> Guid {
        Guid {
            data1: n,
            ..Guid::NIL
        }
    }

    fn ident(inst: u32, class: u32, name: &str) -> WriterIdentity {
        WriterIdentity {
            instance_id: g(inst),
            class_id: g(class),
            name: name.into(),
        }
    }

    fn status(id: &WriterIdentity, phase: Phase, state: WriterState, failure: i32) -> WriterStatus {
        WriterStatus {
            phase,
            identity: id.clone(),
            state,
            raw_state: 0,
            failure: HResult(failure),
            consistency_unverified: false,
        }
    }

    fn policy(required: Vec<WriterSelector>, others: OtherWriters) -> WriterPolicy {
        WriterPolicy { required, others }
    }

    #[test]
    fn healthy_states_per_phase() {
        let a = ident(1, 10, "A");
        let inv = vec![a.clone()];
        let p = policy(vec![WriterSelector::Name("A".into())], OtherWriters::Fail);
        let cases = [
            (Phase::Prepare, WriterState::Stable, true),
            (Phase::Prepare, WriterState::WaitingForFreeze, true),
            (Phase::Prepare, WriterState::WaitingForBackupComplete, false),
            (Phase::Snapshot, WriterState::WaitingForBackupComplete, true),
            (Phase::Snapshot, WriterState::WaitingForFreeze, false),
            (Phase::Snapshot, WriterState::Unknown, false),
            (Phase::Snapshot, WriterState::FailedAtFreeze, false),
        ];
        for (phase, state, ok) in cases {
            let r = StatusReport::Collected(vec![status(&a, phase, state, 0)]);
            let v = decide(&p, phase, &inv, &r);
            assert_eq!(v.fatal.is_empty(), ok, "{phase:?} {state:?}");
        }
        let r = StatusReport::Collected(vec![status(&a, Phase::Prepare, WriterState::Stable, 1)]);
        assert_eq!(decide(&p, Phase::Prepare, &inv, &r).fatal.len(), 1);
    }

    /// Either the state or the failure code is enough. Inject both reports here.
    /// Forcing a real installed writer to fail could disrupt other requesters,
    /// and such a failure need not exercise both forms of the report.
    #[test]
    fn failed_after_backup_complete() {
        let a = ident(1, 10, "A");
        for (state, failure, bad) in [
            (WriterState::Stable, 0, false),
            (WriterState::WaitingForBackupComplete, 0, false),
            (WriterState::Stable, -1, true),
            (WriterState::WaitingForBackupComplete, -1, true),
            (WriterState::FailedAtBackupComplete, 0, true),
            (WriterState::FailedAtFreeze, 0, true),
            (WriterState::Unknown, 0, true),
        ] {
            let s = status(&a, Phase::Complete, state, failure);
            let expected = bad.then(|| WriterFinding::Failed(s.clone()));
            let found: Vec<_> = failed(std::slice::from_ref(&s)).collect();
            assert_eq!(found, Vec::from_iter(expected), "{state:?} {failure}");
        }
    }

    #[test]
    fn required_missing_at_inventory() {
        let p = policy(
            vec![
                WriterSelector::Name("NTDS".into()),
                WriterSelector::Class(g(10)),
            ],
            OtherWriters::Warn,
        );
        let v = decide(
            &p,
            Phase::Inventory,
            &[ident(1, 10, "SqlServerWriter")],
            &StatusReport::NotCollected,
        );
        assert_eq!(
            v.fatal,
            vec![WriterFinding::MissingSelector(WriterSelector::Name(
                "NTDS".into()
            ))]
        );
    }

    #[test]
    fn required_missing_from_phase_status() {
        let a = ident(1, 10, "A");
        let b = ident(2, 20, "B");
        let p = policy(vec![WriterSelector::Class(g(10))], OtherWriters::Warn);
        let r = StatusReport::Collected(vec![status(&b, Phase::Prepare, WriterState::Stable, 0)]);
        let v = decide(&p, Phase::Prepare, &[a.clone(), b], &r);
        assert_eq!(
            v.fatal,
            vec![WriterFinding::MissingInstance {
                identity: a,
                phase: Phase::Prepare
            }]
        );
    }

    #[test]
    fn multi_instance_class() {
        let a1 = ident(1, 10, "SqlServerWriter");
        let a2 = ident(2, 10, "SqlServerWriter");
        let p = policy(vec![WriterSelector::Class(g(10))], OtherWriters::Warn);
        let r = StatusReport::Collected(vec![
            status(
                &a1,
                Phase::Snapshot,
                WriterState::WaitingForBackupComplete,
                0,
            ),
            status(&a2, Phase::Snapshot, WriterState::FailedAtFreeze, 0),
        ]);
        let v = decide(&p, Phase::Snapshot, &[a1, a2.clone()], &r);
        assert_eq!(v.fatal.len(), 1);
        assert!(matches!(&v.fatal[0], WriterFinding::Failed(s) if s.identity == a2));
    }

    #[test]
    fn others_fail_vs_warn() {
        let a = ident(1, 10, "A");
        let r = StatusReport::Collected(vec![status(
            &a,
            Phase::Prepare,
            WriterState::FailedAtPrepareBackup,
            0,
        )]);
        let fail = decide(
            &policy(vec![], OtherWriters::Fail),
            Phase::Prepare,
            std::slice::from_ref(&a),
            &r,
        );
        assert_eq!(fail.fatal.len(), 1);
        let warn = decide(
            &policy(vec![], OtherWriters::Warn),
            Phase::Prepare,
            std::slice::from_ref(&a),
            &r,
        );
        assert!(warn.fatal.is_empty());
        assert_eq!(warn.warnings.len(), 1);
        assert_eq!(warned_instances(&warn.warnings), vec![g(1)]);
    }

    #[test]
    fn failed_row_before_an_incomplete_gather() {
        let inventory = [ident(1, 10, "A"), ident(2, 20, "B")];
        for phase in [Phase::Prepare, Phase::Snapshot] {
            let row = status(&inventory[0], phase, WriterState::Stable, 1);
            let report = StatusReport::Incomplete(vec![row.clone()], ErrorKind::NoRoots.into());
            for others in [OtherWriters::Warn, OtherWriters::Fail] {
                let v = decide(&policy(vec![], others), phase, &inventory, &report);
                let findings = if others == OtherWriters::Fail {
                    assert!(v.warnings.is_empty());
                    v.fatal
                } else {
                    assert!(v.fatal.is_empty());
                    v.warnings
                };
                assert!(matches!(findings.as_slice(), [
                    WriterFinding::StatusUnavailable { .. }, WriterFinding::Failed(s)
                ] if *s == row));
            }
            let required = policy(vec![WriterSelector::Name("B".into())], OtherWriters::Warn);
            let v = decide(&required, phase, &inventory, &report);
            assert!(matches!(
                v.fatal.as_slice(),
                [WriterFinding::StatusUnavailable { .. }]
            ));
            assert_eq!(v.warnings, [WriterFinding::Failed(row)]);
        }
    }

    #[test]
    fn unknown_status() {
        let a = ident(1, 10, "A");
        let unavailable = || {
            StatusReport::Unavailable(Error::new(ErrorKind::Com {
                op: "GatherWriterStatus",
                hr: HResult(0x8004_2409_u32.cast_signed()),
            }))
        };
        let req = policy(vec![WriterSelector::Name("A".into())], OtherWriters::Warn);
        let v = decide(
            &req,
            Phase::Prepare,
            std::slice::from_ref(&a),
            &unavailable(),
        );
        assert_eq!(v.fatal.len(), 1);
        assert!(matches!(
            v.fatal[0],
            WriterFinding::StatusUnavailable {
                phase: Phase::Prepare,
                ..
            }
        ));
        let none_warn = policy(vec![], OtherWriters::Warn);
        let v = decide(
            &none_warn,
            Phase::Prepare,
            std::slice::from_ref(&a),
            &unavailable(),
        );
        assert!(v.fatal.is_empty());
        assert_eq!(v.warnings.len(), 1);
        assert_eq!(warned_instances(&v.warnings), vec![a.instance_id]);
        let none_fail = policy(vec![], OtherWriters::Fail);
        for phase in [Phase::Prepare, Phase::Snapshot] {
            for inventory in [&[][..], std::slice::from_ref(&a)] {
                for report in [unavailable(), StatusReport::NotCollected] {
                    let v = decide(&none_fail, phase, inventory, &report);
                    assert!(matches!(
                        v.fatal.as_slice(),
                        [WriterFinding::StatusUnavailable { phase: found, .. }] if *found == phase
                    ));
                    assert!(v.warnings.is_empty());
                }
            }
        }
    }
}
