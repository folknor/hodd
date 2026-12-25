//! Errors and HRESULT display. Portable.

use std::fmt::{self, Write as _};
use std::io;
use std::path::PathBuf;

use crate::hresult_names::{
    NAMES, S_OK, VSS_E_SNAPSHOT_SET_IN_PROGRESS, VSS_E_WRITERERROR_RETRYABLE,
};
use crate::path::PathError;
use crate::types::{CancelResult, Phase};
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

/// A problem during teardown. Attached to the primary result; never replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupIssue {
    pub op: &'static str,
    pub hr: HResult,
    pub detail: Option<String>,
}

impl fmt::Display for CleanupIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.op, self.hr)?;
        if let Some(d) = &self.detail {
            write!(f, " ({d})")?;
        }
        Ok(())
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
    #[error("cleanup failed")]
    CleanupFailed,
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

/// The crate's error: a kind plus teardown issues and retry history.
#[derive(Debug)]
pub struct Error {
    pub kind: ErrorKind,
    pub cleanup: Vec<CleanupIssue>,
    pub attempts: u32,
    pub prior_failures: Vec<Error>,
    /// An eligible retry was skipped because its backoff would exhaust the remaining budget,
    /// or because the budget ran out during the backoff.
    pub retry_skipped_for_budget: bool,
}

impl Error {
    pub fn new(kind: ErrorKind) -> Self {
        Error {
            kind,
            cleanup: Vec::new(),
            attempts: 1,
            prior_failures: Vec::new(),
            retry_skipped_for_budget: false,
        }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Error::new(kind)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kind)?;
        if self.attempts > 1 {
            write!(f, " (after {} attempts)", self.attempts)?;
        }
        if self.retry_skipped_for_budget {
            write!(
                f,
                "; retry skipped because the snapshot budget could not cover the backoff"
            )?;
        }
        if !self.cleanup.is_empty() {
            write!(f, "; {} cleanup issue(s)", self.cleanup.len())?;
        }
        for issue in &self.cleanup {
            write!(f, "; cleanup: {issue}")?;
        }
        for prior in &self.prior_failures {
            write!(f, "; earlier attempt: {prior}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
