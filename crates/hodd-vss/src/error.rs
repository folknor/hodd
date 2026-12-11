//! Errors and HRESULT display. Portable.

use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::path::PathError;
use crate::types::{CancelResult, Phase};
use crate::writer::WriterFinding;

/// An `HRESULT`. `Display`: `VSS_E_BAD_STATE (0x80042301)`; unknown values are hex only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HResult(pub i32);

impl HResult {
    pub const S_OK: HResult = HResult(0);

    pub fn is_ok(self) -> bool {
        self.0 >= 0
    }

    pub fn name(self) -> Option<&'static str> {
        crate::hresult_names::NAMES
            .iter()
            .find(|(v, _)| *v == self.0)
            .map(|(_, n)| *n)
    }

    /// `0x800423xx`/`0x800424xx`: VSS's own error range (`VSS_E_*`).
    pub fn is_vss_error(self) -> bool {
        let u = self.0 as u32;
        (0x8004_2300..0x8004_2500).contains(&u)
    }
}

impl fmt::Display for HResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = self.0 as u32;
        match self.name() {
            Some(n) => write!(f, "{n} (0x{hex:08X})"),
            None => write!(f, "0x{hex:08X}"),
        }
    }
}

/// HRESULT values the portable code needs (cross-checked against the generated table).
pub(crate) mod codes {
    pub const VSS_E_SNAPSHOT_SET_IN_PROGRESS: i32 = 0x8004_2316_u32 as i32;
    pub const VSS_E_WRITERERROR_RETRYABLE: i32 = 0x8004_23F3_u32 as i32;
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
    #[error("access denied creating the VSS requester (Administrator or Backup Operator required)")]
    AccessDenied,
    #[error("process is not native (running under WOW64 or emulation); refused by policy")]
    NotNative,
    #[error("nothing to snapshot: no supported volume in the plan")]
    NothingToSnapshot,
    #[error("invalid path: {0}")]
    InvalidPath(#[source] PathError),
    #[error("source root {} is itself a reparse point; name its target instead", root.display())]
    RootIsReparsePoint { root: PathBuf },
    #[error("source root {} is not on a local volume", root.display())]
    NotLocal { root: PathBuf },
    #[error("mount cycle through volume {volume}")]
    MountCycle { volume: String },
    #[error("{op} failed{}", path.as_ref().map(|p| format!(" for {}", p.display())).unwrap_or_default())]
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
    #[error("{op} timed out (cancel: {cancel:?})")]
    Timeout {
        op: &'static str,
        cancel: Option<CancelResult>,
    },
    #[error("{op} was cancelled")]
    Cancelled { op: &'static str },
    #[error("writer check failed at {phase}: {} finding(s)", findings.len())]
    Writers {
        phase: Phase,
        findings: Vec<WriterFinding>,
    },
    #[error("snapshot creation timestamp {ticks} is out of range")]
    BadTimestamp { ticks: i64 },
    #[error("cleanup failed")]
    CleanupFailed,
    #[error("could not spawn the VSS worker thread")]
    WorkerSpawn(#[source] io::Error),
    #[error("the VSS worker thread exited without a result")]
    WorkerLost,
    #[error("the VSS worker thread panicked")]
    WorkerPanicked,
}

impl ErrorKind {
    /// Whether a fresh attempt may succeed (§4.4).
    pub fn is_retryable(&self) -> bool {
        match self {
            ErrorKind::Com { hr, .. } | ErrorKind::Async { hr, .. } => {
                hr.0 == codes::VSS_E_SNAPSHOT_SET_IN_PROGRESS
            }
            ErrorKind::Writers { findings, .. } => {
                !findings.is_empty()
                    && findings.iter().all(|f| match f {
                        WriterFinding::Failed(s) => {
                            s.failure.0 == codes::VSS_E_WRITERERROR_RETRYABLE
                        }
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
}

impl Error {
    pub fn new(kind: ErrorKind) -> Self {
        Error {
            kind,
            cleanup: Vec::new(),
            attempts: 1,
            prior_failures: Vec::new(),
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
        if !self.cleanup.is_empty() {
            write!(f, "; {} cleanup issue(s)", self.cleanup.len())?;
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
            HResult(0x8004_2301_u32 as i32).to_string(),
            "VSS_E_BAD_STATE (0x80042301)"
        );
        assert_eq!(HResult(0).to_string(), "S_OK (0x00000000)");
        assert_eq!(HResult(0x1234_5678).to_string(), "0x12345678");
        assert_eq!(HResult(-1).to_string(), "0xFFFFFFFF");
    }

    #[test]
    fn codes_match_generated_table() {
        assert_eq!(
            HResult(codes::VSS_E_SNAPSHOT_SET_IN_PROGRESS).name(),
            Some("VSS_E_SNAPSHOT_SET_IN_PROGRESS")
        );
        assert_eq!(
            HResult(codes::VSS_E_WRITERERROR_RETRYABLE).name(),
            Some("VSS_E_WRITERERROR_RETRYABLE")
        );
        assert!(HResult(codes::VSS_E_WRITERERROR_RETRYABLE).is_vss_error());
        assert!(!HResult(0x8007_0005_u32 as i32).is_vss_error());
    }

    #[test]
    fn retry_classification() {
        let k = ErrorKind::Com {
            op: "StartSnapshotSet",
            hr: HResult(codes::VSS_E_SNAPSHOT_SET_IN_PROGRESS),
        };
        assert!(k.is_retryable());
        let k = ErrorKind::Com {
            op: "x",
            hr: HResult(0x8004_2319_u32 as i32),
        };
        assert!(!k.is_retryable());
    }
}
