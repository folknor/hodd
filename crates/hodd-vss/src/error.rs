//! Errors and HRESULT display. Portable.

use std::fmt::{self, Write as _};
use std::io;
use std::path::PathBuf;

use crate::hresult_names::{
    NAMES, S_OK, VSS_E_SNAPSHOT_SET_IN_PROGRESS, VSS_E_WRITERERROR_RETRYABLE,
};
use crate::path::PathError;
use crate::types::{CancelResult, Guid, Phase};
use crate::writer::WriterFinding;

/// An `HRESULT`. `Display`: `VSS_E_BAD_STATE (0x80042301)`; unknown values are hex only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HResult(pub i32);

impl HResult {
    pub const S_OK: HResult = HResult(S_OK);

    pub fn is_ok(self) -> bool {
        self.0 >= 0
    }

    pub fn name(self) -> Option<&'static str> {
        NAMES.iter().find(|(v, _)| *v == self.0).map(|(_, n)| *n)
    }

    /// `0x800423xx`/`0x800424xx`: VSS's own error range (`VSS_E_*`).
    pub fn is_vss_error(self) -> bool {
        const VSS_ERROR_START: u32 = 0x8004_2300;
        const VSS_ERROR_END_EXCLUSIVE: u32 = 0x8004_2500;
        (VSS_ERROR_START..VSS_ERROR_END_EXCLUSIVE).contains(&self.0.cast_unsigned())
    }
}

impl fmt::Display for HResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = self.0.cast_unsigned();
        match self.name() {
            Some(n) => write!(f, "{n} (0x{hex:08X})"),
            None => write!(f, "0x{hex:08X}"),
        }
    }
}

/// How a snapshot set is named in text, with the id `vssadmin delete shadows` works from.
pub(crate) fn set_label(set_id: Guid) -> String {
    format!("VSS snapshot set {set_id}")
}

/// The teardown call that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupStep {
    /// `AbortBackup`.
    Abort,
    /// `DeleteSnapshots` on the whole set, which can stop partway.
    Delete {
        deleted: i32,
        first_undeleted: Option<Guid>,
    },
}

/// A problem during teardown. Attached to the primary result; never replaces it. Nothing is
/// torn down before the set was started, so there is always a set to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupIssue {
    pub set_id: Guid,
    pub step: CleanupStep,
    pub hr: HResult,
}

impl fmt::Display for CleanupIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set = set_label(self.set_id);
        match self.step {
            CleanupStep::Abort => write!(f, "AbortBackup failed for {set}: {}", self.hr),
            CleanupStep::Delete {
                deleted,
                first_undeleted,
            } => {
                write!(
                    f,
                    "DeleteSnapshots failed for {set}: {} (deleted {deleted}, first undeleted ",
                    self.hr
                )?;
                match first_undeleted {
                    Some(id) => write!(f, "{id})"),
                    None => f.write_str("unknown)"),
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ErrorKind {
    #[error(
        "{op} failed: access denied (VSS requester requires Administrator or Backup Operator privileges)"
    )]
    AccessDenied { op: &'static str },
    #[cfg(feature = "fault-injection")]
    #[error("injected failure after PrepareForBackup")]
    Injected,
    #[error("process is not native (running under WOW64 or emulation); refused by policy")]
    NotNative,
    #[error("at least one source root is required")]
    NoRoots,
    #[error("invalid path: {0}")]
    InvalidPath(#[source] PathError),
    #[error(
        "source root {} has a reparse tag hodd does not follow ({tag:#010x}); if it is a link, name its target instead",
        root.display()
    )]
    RootIsReparsePoint { root: PathBuf, tag: u32 },
    #[error("source root {} changed before the snapshot (shadow path {})", root.display(), shadow.display())]
    ShadowRootChanged { root: PathBuf, shadow: PathBuf },
    #[error(
        "source root {} is below a cloud directory that is not fully local, and hodd does not look names up in one on a shadow copy ({})",
        paths.0.display(),
        paths.1.display()
    )]
    RootBelowPartlyPresent {
        /// The root and the cloud directory's shadow path, boxed to keep `ErrorKind` small.
        paths: Box<(PathBuf, PathBuf)>,
    },
    #[error("source root {} is not on a local volume", root.display())]
    NotLocal { root: PathBuf },
    #[error("mount cycle through volume {volume}")]
    MountCycle { volume: String },
    #[error(
        "mount folders {} and {} on volume {volume} overlap (did the mount topology change during planning?)",
        folders.0, folders.1
    )]
    OverlappingMounts {
        volume: String,
        /// The outer folder and the one below it, boxed to keep `ErrorKind` small.
        folders: Box<(String, String)>,
    },
    #[error("{op} failed{}: {source}", path.as_ref().map(|p| format!(" for {}", p.display())).unwrap_or_default())]
    Win32 {
        op: &'static str,
        path: Option<PathBuf>,
        #[source]
        source: io::Error,
    },
    #[error("volume {volume} is not supported by VSS")]
    VolumeNotSupported { volume: String },
    #[error("{op} failed: {hr}")]
    Com { op: &'static str, hr: HResult },
    #[error("{op}: {call} failed: {hr}")]
    Async {
        op: &'static str,
        call: &'static str,
        hr: HResult,
    },
    #[error("{op} timed out{}", cancel_detail(.cancel))]
    Timeout {
        op: &'static str,
        cancel: Option<CancelResult>,
    },
    #[error("{op} was cancelled")]
    Cancelled { op: &'static str },
    #[error("writer check failed at {phase}: {}", writer_findings(.findings))]
    Writers {
        phase: Phase,
        findings: Vec<WriterFinding>,
    },
    #[error("VSS returned an unsupported shadow device name `{device}`")]
    BadDevice { device: String },
    #[error("snapshot creation timestamp {ticks} is out of range")]
    BadTimestamp { ticks: i64 },
    #[error("could not spawn the VSS worker thread: {0}")]
    WorkerSpawn(#[source] io::Error),
    #[error("the VSS worker thread exited without a result")]
    WorkerLost,
    #[error("the VSS worker thread panicked: {message}")]
    WorkerPanicked { message: String },
}

fn cancel_detail(cancel: &Option<CancelResult>) -> String {
    cancel.map_or_else(String::new, |result| format!(" (cancel: {result})"))
}

fn writer_findings(findings: &[WriterFinding]) -> String {
    let mut text = format!("{} finding(s)", findings.len());
    for finding in findings {
        let _ = write!(text, "; {finding}");
    }
    text
}

impl ErrorKind {
    /// Retries set contention (another requester is building a set), or a writer
    /// error whose blocking findings all explicitly request a retry.
    pub fn is_retryable(&self) -> bool {
        match self {
            ErrorKind::Com { hr, .. } | ErrorKind::Async { hr, .. } => {
                hr.0 == VSS_E_SNAPSHOT_SET_IN_PROGRESS
            }
            ErrorKind::Writers { findings, .. } => {
                !findings.is_empty()
                    && findings.iter().all(|f| match f {
                        WriterFinding::Failed(s) => s.failure.0 == VSS_E_WRITERERROR_RETRYABLE,
                        _ => false,
                    })
            }
            _ => false,
        }
    }
}

/// One failed operation. A create that failed is a [`CreateError`].
#[derive(Debug)]
pub struct Error {
    pub kind: ErrorKind,
}

impl Error {
    pub fn new(kind: ErrorKind) -> Self {
        Error { kind }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Error::new(kind)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.kind)
    }
}

/// One requester attempt that failed, after its teardown. `Display` is the cause, the set
/// and a count of cleanup issues; [`details`](Self::details) has what is counted.
#[derive(Debug)]
pub struct AttemptError {
    /// `None` if the attempt failed before it started a set.
    pub set_id: Option<Guid>,
    pub kind: ErrorKind,
    /// Writer findings that did not fail the attempt.
    pub findings: Vec<WriterFinding>,
    pub cleanup: Vec<CleanupIssue>,
}

impl AttemptError {
    pub fn new(kind: ErrorKind) -> Self {
        Self {
            set_id: None,
            kind,
            findings: Vec::new(),
            cleanup: Vec::new(),
        }
    }

    /// What `Display` leaves out, one line each.
    pub fn details(&self) -> impl Iterator<Item = String> {
        self.findings
            .iter()
            .map(|finding| format!("seen before the failure: {finding}"))
            .chain(self.cleanup.iter().map(|issue| format!("cleanup: {issue}")))
    }
}

impl fmt::Display for AttemptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if let Some(id) = self.set_id {
            write!(f, " ({})", set_label(id))?;
        }
        if !self.cleanup.is_empty() {
            write!(f, "; {} cleanup issue(s)", self.cleanup.len())?;
        }
        Ok(())
    }
}

/// What a create went through before its outcome. A set and a failure both carry it, so
/// neither can be returned without it.
#[derive(Debug, Default)]
pub struct CreateHistory {
    /// The process had fixed its COM security before the requester could, so its policy is
    /// unknown.
    pub com_security_fixed: bool,
    /// Failed attempts that were retried, oldest first.
    pub prior_failures: Vec<AttemptError>,
}

impl CreateHistory {
    /// One line for each thing worth telling an operator.
    pub fn details(&self) -> impl Iterator<Item = String> {
        self.com_security_fixed
            .then(|| COM_SECURITY_FIXED.to_owned())
            .into_iter()
            .chain(self.prior_failures.iter().zip(1..).flat_map(|(e, n)| {
                std::iter::once(format!("VSS attempt {n} failed and was retried: {e}")).chain(
                    e.details()
                        .map(move |detail| format!("VSS attempt {n}: {detail}")),
                )
            }))
    }
}

pub(crate) const COM_SECURITY_FIXED: &str = "COM security already fixed by the process; policy unknown \
     (writer callbacks may fail with access-denied events)";

/// Why no set came back.
#[derive(Debug)]
pub enum CreateCause {
    /// The last attempt failed.
    Attempt {
        failure: Box<AttemptError>,
        /// An eligible retry was skipped because its backoff would exhaust the remaining
        /// budget, or because the budget ran out during the backoff.
        retry_skipped_for_budget: bool,
    },
    /// It failed outside any attempt: setup, root discovery, a wait that expired, or a lost
    /// worker. What the attempts were doing is then not known here.
    Other(Error),
}

/// A create that failed. `Display` is the cause; [`details`](Self::details) has the rest.
#[derive(Debug)]
pub struct CreateError {
    pub cause: CreateCause,
    pub history: CreateHistory,
}

impl CreateError {
    pub fn kind(&self) -> &ErrorKind {
        match &self.cause {
            CreateCause::Attempt { failure, .. } => &failure.kind,
            CreateCause::Other(e) => &e.kind,
        }
    }

    /// The writer findings that failed it, if that was the reason.
    pub fn findings(&self) -> &[WriterFinding] {
        match self.kind() {
            ErrorKind::Writers { findings, .. } => findings,
            _ => &[],
        }
    }

    /// What `Display` leaves out, one line each.
    pub fn details(&self) -> impl Iterator<Item = String> {
        let attempt = match &self.cause {
            CreateCause::Attempt { failure, .. } => Some(failure),
            CreateCause::Other(_) => None,
        };
        attempt
            .into_iter()
            .flat_map(|failure| failure.details())
            .chain(self.history.details())
    }
}

impl From<AttemptError> for CreateError {
    fn from(failure: AttemptError) -> Self {
        Self {
            cause: CreateCause::Attempt {
                failure: Box::new(failure),
                retry_skipped_for_budget: false,
            },
            history: CreateHistory::default(),
        }
    }
}

impl From<Error> for CreateError {
    fn from(e: Error) -> Self {
        Self {
            cause: CreateCause::Other(e),
            history: CreateHistory::default(),
        }
    }
}

impl From<ErrorKind> for CreateError {
    fn from(kind: ErrorKind) -> Self {
        Error::new(kind).into()
    }
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            CreateCause::Attempt {
                failure,
                retry_skipped_for_budget,
            } => {
                failure.fmt(f)?;
                let prior = self.history.prior_failures.len();
                if prior > 0 {
                    write!(f, " (after {} attempts)", prior + 1)?;
                }
                if *retry_skipped_for_budget {
                    f.write_str(
                        "; retry skipped because the snapshot budget could not cover the backoff",
                    )?;
                }
                Ok(())
            }
            CreateCause::Other(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CreateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(self.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::WriterSelector;

    #[test]
    fn display_and_fallback() {
        assert_eq!(
            HResult(0x8004_2301_u32.cast_signed()).to_string(),
            "VSS_E_BAD_STATE (0x80042301)"
        );
        assert_eq!(HResult::S_OK.to_string(), "S_OK (0x00000000)");
        assert_eq!(
            HResult(0x8000_4003_u32.cast_signed()).to_string(),
            "E_POINTER (0x80004003)"
        );
        assert_eq!(
            HResult(0x8000_4005_u32.cast_signed()).to_string(),
            "E_FAIL (0x80004005)"
        );
        assert_eq!(HResult(0x1234_5678).to_string(), "0x12345678");
        assert_eq!(HResult(-1).to_string(), "0xFFFFFFFF");
    }

    #[test]
    fn vss_error_range_includes_codes_missing_from_the_name_table() {
        assert!(HResult(VSS_E_WRITERERROR_RETRYABLE).is_vss_error());
        assert!(HResult(0x8004_24FF_u32.cast_signed()).is_vss_error());
        assert!(!HResult(0x8004_22FF_u32.cast_signed()).is_vss_error());
        assert!(!HResult(0x8004_2500_u32.cast_signed()).is_vss_error());
    }

    /// A failure names its cause alone. Everything else is a line of its own, so a bounded
    /// status entry cannot cut the cleanup issues off.
    #[test]
    fn a_create_error_lists_its_history_apart_from_its_cause() {
        let set = |n| Guid {
            data1: n,
            ..Guid::NIL
        };
        let hr = HResult(0x8000_4005_u32.cast_signed());
        let mut first = AttemptError::new(ErrorKind::NoRoots);
        first.set_id = Some(set(1));
        first.cleanup.push(CleanupIssue {
            set_id: set(1),
            step: CleanupStep::Abort,
            hr,
        });
        let mut last = AttemptError::new(ErrorKind::NotNative);
        last.set_id = Some(set(2));
        last.findings
            .push(WriterFinding::MissingSelector(WriterSelector::Name(
                "NTDS".into(),
            )));
        last.cleanup.push(CleanupIssue {
            set_id: set(2),
            step: CleanupStep::Delete {
                deleted: 1,
                first_undeleted: Some(set(3)),
            },
            hr,
        });
        let mut e = CreateError::from(last);
        e.history = CreateHistory {
            com_security_fixed: true,
            prior_failures: vec![first],
        };
        assert_eq!(
            e.to_string(),
            "process is not native (running under WOW64 or emulation); refused by policy \
             (VSS snapshot set {00000002-0000-0000-0000-000000000000}); 1 cleanup issue(s) \
             (after 2 attempts)"
        );
        assert_eq!(
            e.details().collect::<Vec<_>>(),
            [
                "seen before the failure: required writer `NTDS` not present",
                "cleanup: DeleteSnapshots failed for VSS snapshot set \
                 {00000002-0000-0000-0000-000000000000}: E_FAIL (0x80004005) (deleted 1, first \
                 undeleted {00000003-0000-0000-0000-000000000000})",
                COM_SECURITY_FIXED,
                "VSS attempt 1 failed and was retried: at least one source root is required \
                 (VSS snapshot set {00000001-0000-0000-0000-000000000000}); 1 cleanup issue(s)",
                "VSS attempt 1: cleanup: AbortBackup failed for VSS snapshot set \
                 {00000001-0000-0000-0000-000000000000}: E_FAIL (0x80004005)",
            ]
        );
        // A create that failed outside an attempt claims none, but keeps the COM fact.
        let mut e = CreateError::from(ErrorKind::WorkerLost);
        e.history.com_security_fixed = true;
        assert_eq!(
            e.to_string(),
            "the VSS worker thread exited without a result"
        );
        assert_eq!(e.details().collect::<Vec<_>>(), [COM_SECURITY_FIXED]);
    }

    #[test]
    fn retry_classification() {
        let k = ErrorKind::Com {
            op: "StartSnapshotSet",
            hr: HResult(VSS_E_SNAPSHOT_SET_IN_PROGRESS),
        };
        assert!(k.is_retryable());
        let k = ErrorKind::Com {
            op: "x",
            hr: HResult(0x8004_2319_u32.cast_signed()),
        };
        assert!(!k.is_retryable());
    }
}
