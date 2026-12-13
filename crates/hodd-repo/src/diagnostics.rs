//! What a backup reports about the entries it skipped or read differently from their stat.

use std::path::Path;

/// Where a skipped entry failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceStage {
    /// The source could not produce the entry, or produced one the archive refuses.
    Scan,
    /// The file could not be opened or read.
    Archival,
}

impl std::fmt::Display for SourceStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Scan => "scan",
            Self::Archival => "archival",
        })
    }
}

/// Receives one archive's per-entry diagnostics.
///
/// Every archive entry point takes one, and the methods have no default bodies: a caller
/// decides what happens to each event, and nothing reaches the log behind its back.
///
/// Calls come from the archive's pipeline threads: they can overlap and arrive in no
/// particular order. An implementation must not block on the backup, and must not panic,
/// which would unwind the archive.
pub trait BackupDiagnostics: Send + Sync {
    /// The archive skipped the entry at `path` (its logical path; a file's own path, never
    /// its directory) and counted it in the summary's `error_count`. A successful archive
    /// makes exactly one call per counted entry.
    fn source_error(&self, path: &Path, stage: SourceStage, message: &str);

    /// A file read in full returned `read_size` bytes where its stat said `stat_size`. The
    /// node records the bytes read. Not an error and not counted.
    fn file_size_changed(&self, path: &Path, stat_size: u64, read_size: u64);
}

/// Keeps every diagnostic of an archive, for tests and the in-crate drivers to assert on.
#[cfg(any(test, feature = "verify-pipelines", feature = "bench-harness"))]
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    pub(crate) source_errors: std::sync::Mutex<Vec<(std::path::PathBuf, SourceStage, String)>>,
    pub(crate) size_changes: std::sync::Mutex<Vec<(std::path::PathBuf, u64, u64)>>,
}

#[cfg(any(test, feature = "verify-pipelines", feature = "bench-harness"))]
impl Recorded {
    pub(crate) fn source_errors(&self) -> Vec<(std::path::PathBuf, SourceStage, String)> {
        self.source_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn size_changes(&self) -> Vec<(std::path::PathBuf, u64, u64)> {
        self.size_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(any(test, feature = "verify-pipelines", feature = "bench-harness"))]
impl BackupDiagnostics for Recorded {
    fn source_error(&self, path: &Path, stage: SourceStage, message: &str) {
        self.source_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), stage, message.to_owned()));
    }

    fn file_size_changed(&self, path: &Path, stat_size: u64, read_size: u64) {
        self.size_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), stat_size, read_size));
    }
}
