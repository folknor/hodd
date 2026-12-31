//! Portable data types: GUIDs, phases, writer states and statuses, options, results.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use crate::error::{CleanupIssue, CreateHistory, Error, HResult, set_label};
use crate::path::ShadowMap;
use crate::writer::{self, WriterFinding, WriterPolicy};

/// GUID in Windows memory layout (Data1..3 little-endian in [`Guid::to_bytes_le`]).
/// `Display` is the canonical lowercase `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`; `FromStr`
/// accepts it with or without braces, in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const NIL: Guid = Guid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };

    pub fn is_nil(&self) -> bool {
        *self == Self::NIL
    }

    /// The 16 bytes as Windows lays out a `GUID` in memory.
    pub fn to_bytes_le(self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&self.data1.to_le_bytes());
        b[4..6].copy_from_slice(&self.data2.to_le_bytes());
        b[6..8].copy_from_slice(&self.data3.to_le_bytes());
        b[8..].copy_from_slice(&self.data4);
        b
    }

    pub fn from_bytes_le(b: [u8; 16]) -> Self {
        Guid {
            data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            data2: u16::from_le_bytes([b[4], b[5]]),
            data3: u16::from_le_bytes([b[6], b[7]]),
            data4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
        }
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = &self.data4;
        write!(
            f,
            "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            self.data1, self.data2, self.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid GUID syntax")]
pub struct GuidParseError;

impl FromStr for Guid {
    type Err = GuidParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = match (s.strip_prefix('{'), s.strip_suffix('}')) {
            (Some(_), Some(_)) => &s[1..s.len() - 1],
            (None, None) => s,
            _ => return Err(GuidParseError),
        };
        let parts: Vec<&str> = s.split('-').collect();
        let lens = [8, 4, 4, 4, 12];
        if parts.len() != 5
            || parts
                .iter()
                .zip(lens)
                .any(|(p, l)| p.len() != l || !p.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(GuidParseError);
        }
        let hex = |p: &str| u64::from_str_radix(p, 16).map_err(|_| GuidParseError);
        let tail = hex(parts[3])? << 48 | hex(parts[4])?;
        Ok(Guid {
            data1: u32::try_from(hex(parts[0])?).map_err(|_| GuidParseError)?,
            data2: u16::try_from(hex(parts[1])?).map_err(|_| GuidParseError)?,
            data3: u16::try_from(hex(parts[2])?).map_err(|_| GuidParseError)?,
            data4: tail.to_be_bytes(),
        })
    }
}

/// Point in the requester sequence a writer check belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    Inventory,
    Prepare,
    Snapshot,
    Complete,
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Phase::Inventory => "inventory",
            Phase::Prepare => "prepare",
            Phase::Snapshot => "snapshot",
            Phase::Complete => "complete",
        })
    }
}

/// `VSS_WRITER_STATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriterState {
    Unknown,
    Stable,
    WaitingForFreeze,
    WaitingForThaw,
    WaitingForPostSnapshot,
    WaitingForBackupComplete,
    FailedAtIdentify,
    FailedAtPrepareBackup,
    FailedAtPrepareSnapshot,
    FailedAtFreeze,
    FailedAtThaw,
    FailedAtPostSnapshot,
    FailedAtBackupComplete,
    FailedAtPreRestore,
    FailedAtPostRestore,
    FailedAtBackupShutdown,
    Other(i32),
}

impl WriterState {
    /// From the raw `VSS_WRITER_STATE` value.
    pub fn from_raw(v: i32) -> Self {
        use crate::hresult_names::*;
        use WriterState::*;
        match v {
            VSS_WS_UNKNOWN => Unknown,
            VSS_WS_STABLE => Stable,
            VSS_WS_WAITING_FOR_FREEZE => WaitingForFreeze,
            VSS_WS_WAITING_FOR_THAW => WaitingForThaw,
            VSS_WS_WAITING_FOR_POST_SNAPSHOT => WaitingForPostSnapshot,
            VSS_WS_WAITING_FOR_BACKUP_COMPLETE => WaitingForBackupComplete,
            VSS_WS_FAILED_AT_IDENTIFY => FailedAtIdentify,
            VSS_WS_FAILED_AT_PREPARE_BACKUP => FailedAtPrepareBackup,
            VSS_WS_FAILED_AT_PREPARE_SNAPSHOT => FailedAtPrepareSnapshot,
            VSS_WS_FAILED_AT_FREEZE => FailedAtFreeze,
            VSS_WS_FAILED_AT_THAW => FailedAtThaw,
            VSS_WS_FAILED_AT_POST_SNAPSHOT => FailedAtPostSnapshot,
            VSS_WS_FAILED_AT_BACKUP_COMPLETE => FailedAtBackupComplete,
            VSS_WS_FAILED_AT_PRE_RESTORE => FailedAtPreRestore,
            VSS_WS_FAILED_AT_POST_RESTORE => FailedAtPostRestore,
            VSS_WS_FAILED_AT_BACKUPSHUTDOWN => FailedAtBackupShutdown,
            other => Other(other),
        }
    }
}

// These spellings are used in hodd's status.json.
impl fmt::Display for WriterState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown",
            Self::Stable => "stable",
            Self::WaitingForFreeze => "waiting-for-freeze",
            Self::WaitingForThaw => "waiting-for-thaw",
            Self::WaitingForPostSnapshot => "waiting-for-post-snapshot",
            Self::WaitingForBackupComplete => "waiting-for-backup-complete",
            Self::FailedAtIdentify => "failed-at-identify",
            Self::FailedAtPrepareBackup => "failed-at-prepare-backup",
            Self::FailedAtPrepareSnapshot => "failed-at-prepare-snapshot",
            Self::FailedAtFreeze => "failed-at-freeze",
            Self::FailedAtThaw => "failed-at-thaw",
            Self::FailedAtPostSnapshot => "failed-at-post-snapshot",
            Self::FailedAtBackupComplete => "failed-at-backup-complete",
            Self::FailedAtPreRestore => "failed-at-pre-restore",
            Self::FailedAtPostRestore => "failed-at-post-restore",
            Self::FailedAtBackupShutdown => "failed-at-backup-shutdown",
            Self::Other(raw) => return write!(f, "other({raw})"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterIdentity {
    pub instance_id: Guid,
    pub class_id: Guid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterStatus {
    pub phase: Phase,
    pub identity: WriterIdentity,
    pub state: WriterState,
    pub raw_state: i32,
    pub failure: HResult,
    /// Set by the create when a finding about this writer was only a warning under the
    /// policy: the set was returned degraded and this writer's data may not be
    /// application-consistent. Always false on a [`Phase::Complete`] status, where it says
    /// nothing about the data.
    pub consistency_unverified: bool,
}

/// Result of `IVssAsync::Cancel` after a phase timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelResult {
    /// `S_OK`.
    Cancelled,
    /// `VSS_S_ASYNC_CANCELLED`.
    AlreadyCancelled,
    /// A VSS operation error.
    OperationFailed(HResult),
    Unknown(HResult),
}

impl fmt::Display for CancelResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::AlreadyCancelled => f.write_str("already cancelled"),
            Self::OperationFailed(hr) => write!(f, "operation failed: {hr}"),
            Self::Unknown(hr) => write!(f, "unexpected result: {hr}"),
        }
    }
}

/// What a create does about a source root that lies below a partly present cloud directory in
/// the shadow ([`crate::path::Ancestor::PartlyPresent`]). The walker cannot read such a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BelowPartlyPresent {
    /// Hand out the set. The walker reports the root as an error and reads the others.
    #[default]
    Accept,
    /// Fail the set, for a caller that can then read the roots live.
    Refuse,
}

#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    writers: WriterPolicy,
    below_partly_present: BelowPartlyPresent,
    /// Test hooks for this snapshot request, including retries.
    #[cfg(feature = "fault-injection")]
    fault_injection: crate::fault::FaultInjection,
}

impl SnapshotOptions {
    pub fn new(writers: WriterPolicy) -> Self {
        SnapshotOptions {
            writers,
            below_partly_present: BelowPartlyPresent::default(),
            #[cfg(feature = "fault-injection")]
            fault_injection: crate::fault::FaultInjection::default(),
        }
    }

    #[must_use]
    pub fn with_below_partly_present(mut self, below: BelowPartlyPresent) -> Self {
        self.below_partly_present = below;
        self
    }

    pub fn below_partly_present(&self) -> BelowPartlyPresent {
        self.below_partly_present
    }

    #[cfg(feature = "fault-injection")]
    pub fn with_fault_injection(mut self, fault_injection: crate::fault::FaultInjection) -> Self {
        self.fault_injection = fault_injection;
        self
    }

    pub fn writers(&self) -> &WriterPolicy {
        &self.writers
    }

    #[cfg(feature = "fault-injection")]
    pub fn fault_injection(&self) -> &crate::fault::FaultInjection {
        &self.fault_injection
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `\\?\Volume{...}\`.
    pub volume: String,
    pub snapshot_id: Guid,
    /// `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\`. Valid while the set lives.
    pub device: PathBuf,
    pub created: SystemTime,
}

/// Writer statuses for one phase.
#[derive(Debug)]
pub enum StatusReport {
    NotCollected,
    Collected(Vec<WriterStatus>),
    Unavailable(Error),
    /// A later row failed. Keep the evidence already read without treating the
    /// unread tail as missing writers or the gather as a successful health check.
    Incomplete(Vec<WriterStatus>, Error),
}

impl StatusReport {
    /// Rows read successfully, even if the gather failed partway through.
    pub fn rows(&self) -> &[WriterStatus] {
        match self {
            Self::Collected(rows) | Self::Incomplete(rows, _) => rows,
            Self::NotCollected | Self::Unavailable(_) => &[],
        }
    }
}

/// A drive whose directories above the backup roots will not be read from the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveWarning {
    /// `C:\`.
    pub drive: String,
    pub why: String,
}

impl fmt::Display for DriveWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "directories above the backup roots on {} are recorded without their metadata: {}",
            self.drive, self.why
        )
    }
}

/// A created set, as plain data.
#[derive(Debug)]
pub struct Created {
    pub set_id: Guid,
    pub snapshots: Vec<Snapshot>,
    pub map: ShadowMap,
    pub inventory: Vec<WriterIdentity>,
    /// Prepare and Snapshot statuses.
    pub writers: Vec<WriterStatus>,
    /// Writer findings the policy accepted.
    pub findings: Vec<WriterFinding>,
    /// Only a set has these: without one nothing is recorded from it, so the consequence
    /// they state would be false of a failed create.
    pub drive_warnings: Vec<DriveWarning>,
    pub history: CreateHistory,
}

impl Created {
    pub fn label(&self) -> String {
        set_label(self.set_id)
    }

    /// Warnings other than [`findings`](Self::findings), one line each.
    pub fn details(&self) -> impl Iterator<Item = String> {
        self.history
            .details()
            .chain(self.drive_warnings.iter().map(ToString::to_string))
    }
}

/// Outcome of [`SnapshotSet::complete`](crate::SnapshotSet).
#[derive(Debug)]
pub struct Completion {
    pub set_id: Guid,
    /// `BackupComplete` call and wait.
    pub notify: Result<(), Error>,
    /// Writer statuses for [`Phase::Complete`], judged by [`findings`](Self::findings).
    pub writers: StatusReport,
    /// Shadow copies VSS counted as deleted.
    pub deleted: i32,
    /// Includes a deletion that did not finish.
    pub cleanup: Vec<CleanupIssue>,
}

impl Completion {
    /// The writers were told and the set is gone. Whether the writers' status could be read
    /// afterwards says nothing about either.
    pub fn ok(&self) -> bool {
        self.notify.is_ok() && self.cleanup.is_empty()
    }

    /// Writers with an unhealthy status after `BackupComplete`, whenever they failed. They take
    /// nothing from [`ok`](Self::ok), which is about the release. An inventoried writer without a
    /// status is no finding, unlike in a create. Its service may have stopped during a backup
    /// of hours, and the backup no longer depends on it.
    pub fn findings(&self) -> Vec<WriterFinding> {
        writer::failed(self.writers.rows()).collect()
    }

    /// What went wrong other than [`findings`](Self::findings), one line each. There can be
    /// some while [`ok`](Self::ok).
    pub fn problems(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Err(e) = &self.notify {
            lines.push(format!("BackupComplete: {e}"));
        }
        if let StatusReport::Unavailable(e) | StatusReport::Incomplete(_, e) = &self.writers {
            lines.push(format!(
                "after BackupComplete: writer status unavailable: {e}"
            ));
        }
        lines.extend(self.cleanup.iter().map(|issue| format!("cleanup: {issue}")));
        lines
    }
}

const FILETIME_UNIX_DIFF_SECS: u64 = 11_644_473_600;

/// Converts a FILETIME / `VSS_TIMESTAMP` (100 ns ticks since 1601-01-01 UTC) into a
/// `SystemTime`. `None` for negative ticks or a value the platform cannot represent.
pub fn filetime_to_system_time(ticks: i64) -> Option<SystemTime> {
    let ticks = u64::try_from(ticks).ok()?;
    let secs = ticks / 10_000_000;
    let nanos = u32::try_from((ticks % 10_000_000) * 100).ok()?;
    let since_1601 = Duration::new(secs, nanos);
    let diff = Duration::from_secs(FILETIME_UNIX_DIFF_SECS);
    if since_1601 >= diff {
        SystemTime::UNIX_EPOCH.checked_add(since_1601 - diff)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(diff - since_1601)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_layout_format_parse() -> Result<(), GuidParseError> {
        let g: Guid = "{6B5C7A4E-1234-5678-9ABC-DEF012345678}".parse()?;
        assert_eq!(g.data1, 0x6b5c7a4e);
        assert_eq!(g.data2, 0x1234);
        assert_eq!(g.data3, 0x5678);
        assert_eq!(g.data4, [0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78]);
        assert_eq!(g.to_string(), "{6b5c7a4e-1234-5678-9abc-def012345678}");
        assert_eq!("6b5c7a4e-1234-5678-9abc-def012345678".parse::<Guid>()?, g);
        assert_eq!(
            g.to_bytes_le(),
            [
                0x4e, 0x7a, 0x5c, 0x6b, 0x34, 0x12, 0x78, 0x56, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34,
                0x56, 0x78
            ]
        );
        assert_eq!(Guid::from_bytes_le(g.to_bytes_le()), g);
        for bad in [
            "",
            "{6b5c7a4e-1234-5678-9abc-def012345678",
            "6b5c7a4e-1234-5678-9abc-def01234567",
            "6b5c7a4e-1234-5678-9abc-def01234567g",
            "6b5c7a4e+1234-5678-9abc-def012345678",
            "6b5c7a4e-1234-5678-9abcdef012345678",
        ] {
            assert!(bad.parse::<Guid>().is_err(), "{bad}");
        }
        assert!(Guid::NIL.is_nil());
        Ok(())
    }

    #[test]
    fn filetime_edges() {
        let epoch_ticks = (FILETIME_UNIX_DIFF_SECS * 10_000_000).cast_signed();
        assert_eq!(
            filetime_to_system_time(epoch_ticks),
            Some(SystemTime::UNIX_EPOCH)
        );
        assert_eq!(
            filetime_to_system_time(epoch_ticks + 15),
            Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(1500))
        );
        assert_eq!(
            filetime_to_system_time(epoch_ticks - 10_000_000),
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(1))
        );
        assert_eq!(filetime_to_system_time(-1), None);
        // 1601 itself and i64::MAX must not panic
        let _ = filetime_to_system_time(0);
        let _ = filetime_to_system_time(i64::MAX);
    }

    /// Only the notification and the cleanup decide `ok`; an unreadable writer status is
    /// reported all the same.
    #[test]
    fn completion_problems_and_ok() {
        use crate::error::{CleanupStep, ErrorKind};

        let mut done = Completion {
            set_id: Guid::NIL,
            notify: Ok(()),
            writers: StatusReport::NotCollected,
            deleted: 1,
            cleanup: Vec::new(),
        };
        assert!(done.ok() && done.problems().is_empty());
        assert!(done.findings().is_empty());

        done.writers = StatusReport::Collected(Vec::new());
        assert!(done.findings().is_empty());

        done.writers = StatusReport::Collected(vec![WriterStatus {
            phase: Phase::Complete,
            identity: WriterIdentity {
                instance_id: Guid::NIL,
                class_id: Guid::NIL,
                name: "A".into(),
            },
            state: WriterState::FailedAtBackupComplete,
            raw_state: 0,
            failure: HResult::S_OK,
            consistency_unverified: false,
        }]);
        assert!(done.ok() && done.problems().is_empty());
        let findings: Vec<_> = done.findings().iter().map(ToString::to_string).collect();
        assert_eq!(findings.len(), 1);
        assert!(
            findings[0].starts_with("writer `A` failed-at-backup-complete in the complete status"),
            "{findings:?}"
        );

        done.writers =
            StatusReport::Incomplete(done.writers.rows().to_vec(), ErrorKind::NoRoots.into());
        assert!(done.ok());
        assert_eq!(done.findings().len(), 1);
        assert_eq!(done.problems().len(), 1);

        done.writers = StatusReport::Unavailable(ErrorKind::NoRoots.into());
        assert!(done.ok() && done.findings().is_empty());
        assert_eq!(
            done.problems(),
            [
                "after BackupComplete: writer status unavailable: at least one source root is required"
            ]
        );

        done.writers = StatusReport::NotCollected;
        done.cleanup.push(CleanupIssue {
            set_id: Guid::NIL,
            step: CleanupStep::Delete {
                deleted: 1,
                first_undeleted: None,
            },
            hr: HResult(-1),
        });
        assert!(!done.ok());
        assert_eq!(
            done.problems(),
            [format!(
                "cleanup: DeleteSnapshots failed for VSS snapshot set {}: 0xFFFFFFFF \
                 (deleted 1, first undeleted unknown)",
                Guid::NIL
            )]
        );

        done.cleanup.clear();
        done.notify = Err(ErrorKind::NoRoots.into());
        assert!(!done.ok());
        assert_eq!(
            done.problems(),
            ["BackupComplete: at least one source root is required"]
        );
    }

    #[test]
    fn writer_state_raw() {
        assert_eq!(WriterState::from_raw(1), WriterState::Stable);
        assert_eq!(
            WriterState::from_raw(15),
            WriterState::FailedAtBackupShutdown
        );
        assert_eq!(WriterState::from_raw(99), WriterState::Other(99));
    }
}
