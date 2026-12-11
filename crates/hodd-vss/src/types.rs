//! Portable data types: GUIDs, phases, writer states and statuses, options, results.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use crate::error::{CleanupIssue, Error, HResult};
use crate::writer::WriterPolicy;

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
    pub fn to_bytes_le(&self) -> [u8; 16] {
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
    /// Set when a finding about this writer was only a warning under the policy: the set
    /// was returned degraded and this writer's data may not be application-consistent.
    pub consistency_unverified: bool,
}

/// Result of `IVssAsync::Cancel` after a phase timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelResult {
    /// `S_OK`.
    Cancelled,
    /// `VSS_S_ASYNC_CANCELLED`.
    AlreadyCancelled,
    /// `VSS_S_ASYNC_FINISHED` (only reported when contradictory; a clean race win is not a
    /// timeout).
    Finished,
    /// A VSS operation error.
    OperationFailed(HResult),
    Unknown(HResult),
}

impl fmt::Display for CancelResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::AlreadyCancelled => f.write_str("already cancelled"),
            Self::Finished => f.write_str("operation already finished"),
            Self::OperationFailed(hr) => write!(f, "operation failed: {hr}"),
            Self::Unknown(hr) => write!(f, "unexpected result: {hr}"),
        }
    }
}

/// How the process-wide COM security is set up (§3). No default: the caller must choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComSecurity {
    /// The crate calls `CoInitializeSecurity` with Microsoft's local-requester profile
    /// (`RPC_C_AUTHN_LEVEL_PKT_PRIVACY`, `RPC_C_IMP_LEVEL_IDENTIFY`, `EOAC_NONE`), at most
    /// once per process.
    LocalRequester,
    /// The host has already called `CoInitializeSecurity`.
    HostManaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnsupportedVolume {
    #[default]
    Fail,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MountPolicy {
    #[default]
    Include,
    Block,
}

#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    com: ComSecurity,
    writers: WriterPolicy,
    /// Soft budget for the whole create, retries included. Default 600 s.
    timeout: Duration,
    /// Requested limit for one async VSS operation. Default 180 s.
    phase_timeout: Duration,
    /// Retries after the first attempt. Default 2.
    retries: u32,
    unsupported: UnsupportedVolume,
    mounts: MountPolicy,
    /// Test hooks for this snapshot request, including retries.
    #[cfg(feature = "fault-injection")]
    fault_injection: crate::fault::FaultInjection,
}

impl SnapshotOptions {
    pub fn new(com: ComSecurity, writers: WriterPolicy) -> Self {
        SnapshotOptions {
            com,
            writers,
            timeout: Duration::from_secs(600),
            phase_timeout: Duration::from_secs(180),
            retries: 2,
            unsupported: UnsupportedVolume::Fail,
            mounts: MountPolicy::Include,
            #[cfg(feature = "fault-injection")]
            fault_injection: crate::fault::FaultInjection::default(),
        }
    }

    /// Shortens the whole-create budget, including retries.
    pub fn with_timeout_cap(mut self, cap: Duration) -> Self {
        self.timeout = self.timeout.min(cap);
        self
    }

    /// Sets the whole-create budget, including retries.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the per-operation limit. The effective value is capped by the create budget.
    pub fn with_phase_timeout(mut self, phase_timeout: Duration) -> Self {
        self.phase_timeout = phase_timeout;
        self
    }

    pub fn with_retries(mut self, retries: u32) -> Self {
        // The reported attempt count includes the first attempt.
        self.retries = retries.min(u32::MAX - 1);
        self
    }

    pub fn with_unsupported(mut self, unsupported: UnsupportedVolume) -> Self {
        self.unsupported = unsupported;
        self
    }

    pub fn with_mounts(mut self, mounts: MountPolicy) -> Self {
        self.mounts = mounts;
        self
    }

    #[cfg(feature = "fault-injection")]
    pub fn with_fault_injection(mut self, fault_injection: crate::fault::FaultInjection) -> Self {
        self.fault_injection = fault_injection;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn phase_timeout(&self) -> Duration {
        self.phase_timeout.min(self.timeout)
    }

    /// Shared soft budget for notification and writer status after the finish command.
    /// Synchronous COM calls, cancellation and teardown can outlast this budget.
    pub fn completion_budget(&self) -> Duration {
        self.phase_timeout()
    }

    pub fn com(&self) -> ComSecurity {
        self.com
    }

    pub fn writers(&self) -> &WriterPolicy {
        &self.writers
    }

    pub fn retries(&self) -> u32 {
        self.retries
    }

    pub fn unsupported(&self) -> UnsupportedVolume {
        self.unsupported
    }

    pub fn mounts(&self) -> MountPolicy {
        self.mounts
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

/// Writer statuses gathered after `BackupComplete`.
#[derive(Debug)]
pub enum StatusReport {
    NotCollected,
    Collected(Vec<WriterStatus>),
    Unavailable(Error),
}

impl fmt::Display for StatusReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotCollected => f.write_str("writer status not collected"),
            Self::Collected(statuses) => {
                write!(f, "collected {} writer status record(s)", statuses.len())
            }
            Self::Unavailable(error) => write!(f, "writer status unavailable: {error}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletionOutcome {
    Deleted {
        deleted: i32,
    },
    Partial {
        hr: HResult,
        deleted: i32,
        first_undeleted: Option<Guid>,
    },
    /// e.g. the worker was lost or panicked before deleting.
    NotAttempted,
}

impl fmt::Display for DeletionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deleted { deleted } => write!(f, "deleted {deleted} shadow copy/copies"),
            Self::Partial {
                hr,
                deleted,
                first_undeleted,
            } => {
                write!(
                    f,
                    "shadow copy deletion incomplete: {hr} (deleted {deleted})"
                )?;
                if let Some(id) = first_undeleted {
                    write!(f, ", first undeleted {id}")?;
                }
                Ok(())
            }
            Self::NotAttempted => f.write_str("shadow copy deletion not attempted"),
        }
    }
}

/// Outcome of [`SnapshotSet::complete`](crate::SnapshotSet).
#[derive(Debug)]
pub struct Completion {
    /// `BackupComplete` call and wait.
    pub notify: Result<(), Error>,
    /// Writer statuses for [`Phase::Complete`] (diagnostics only).
    pub writers: StatusReport,
    pub deletion: DeletionOutcome,
    pub cleanup: Vec<CleanupIssue>,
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
    fn completion_and_phase_budgets_respect_create_cap() {
        let options = || {
            SnapshotOptions::new(
                ComSecurity::HostManaged,
                WriterPolicy {
                    required: Vec::new(),
                    others: crate::OtherWriters::Fail,
                },
            )
        };
        let short = Duration::from_secs(30);
        let phase = Duration::from_secs(90);
        let opts = options().with_timeout_cap(short).with_phase_timeout(phase);
        assert_eq!(opts.timeout(), short);
        assert_eq!(opts.phase_timeout(), short);
        assert_eq!(opts.completion_budget(), short);
        assert_eq!(
            options()
                .with_phase_timeout(phase)
                .with_timeout_cap(short)
                .completion_budget(),
            short
        );
        assert_eq!(
            options().with_phase_timeout(phase).completion_budget(),
            phase
        );
        assert_eq!(
            options()
                .with_timeout_cap(Duration::ZERO)
                .completion_budget(),
            Duration::ZERO
        );
    }

    #[test]
    fn guid_layout_format_parse() {
        let g: Guid = "{6B5C7A4E-1234-5678-9ABC-DEF012345678}".parse().unwrap();
        assert_eq!(g.data1, 0x6b5c7a4e);
        assert_eq!(g.data2, 0x1234);
        assert_eq!(g.data3, 0x5678);
        assert_eq!(g.data4, [0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78]);
        assert_eq!(g.to_string(), "{6b5c7a4e-1234-5678-9abc-def012345678}");
        assert_eq!(
            "6b5c7a4e-1234-5678-9abc-def012345678"
                .parse::<Guid>()
                .unwrap(),
            g
        );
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
    }

    #[test]
    fn filetime_edges() {
        let epoch_ticks = (FILETIME_UNIX_DIFF_SECS * 10_000_000) as i64;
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
