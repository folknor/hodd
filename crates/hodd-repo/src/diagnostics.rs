//! What a backup reports about the entries it skipped or read differently from their stat,
//! and about repository damage it met on the way.

use std::{num::NonZeroU32, path::Path};

use crate::blob::{DataId, tree::TreeId};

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

/// Chunks of one file that the backup did not store again because the index lists them,
/// although the index does not give them the length they have.
///
/// Equal ids mean equal bytes, so the index is what is wrong. Stock restic places the
/// chunks after such a chunk by the length in the first entry it finds, so it can restore
/// the file wrongly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLengthMismatch {
    /// How many of the file's chunks are affected, repeated ones included.
    pub chunks: u64,
    /// Where the first of them starts in the file.
    pub offset: u64,
    /// The id of the first one.
    pub id: DataId,
    /// The length of the first one.
    pub length: u64,
    /// The length the index states for the first one, or `None` if its entries disagree
    /// or state an impossible length.
    pub indexed: Option<NonZeroU32>,
}

impl std::fmt::Display for IndexLengthMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} chunks, the first at offset {}: blob {} is {} bytes, ",
            self.chunks, self.offset, self.id, self.length
        )?;
        match self.indexed {
            Some(indexed) => write!(f, "the index says {indexed}"),
            None => f.write_str("the index has conflicting or impossible lengths"),
        }
    }
}

/// Receives one archive's per-entry diagnostics.
///
/// Every archive entry point takes one. A caller decides what happens to each event, so a
/// method has no default body, except the two that report repository damage: those write a
/// debug line where an implementation does not handle them.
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

    /// The file at `path` was read in full, and some of its chunks were taken from the
    /// repository although the index is wrong about their length. Called once per file.
    /// Not counted as an error.
    fn index_length_mismatch(&self, path: &Path, mismatch: &IndexLengthMismatch) {
        log::debug!(
            "wrong chunk length in the index: {}: {mismatch}",
            path.display()
        );
    }

    /// The parent's tree for the directory at `path` was read and matches its id, but its
    /// content is not a tree hodd can decode. The backup continues as if the parent did
    /// not have the directory. Called for each such lookup below the parent's root; the
    /// root's error is in the archive's `ParentOutcome`.
    fn parent_tree_undecodable(&self, path: &Path, id: TreeId, message: &str) {
        log::debug!(
            "undecodable parent tree {id} at {}: {message}",
            path.display()
        );
    }
}

/// Keeps every diagnostic of an archive, for tests and the in-crate drivers to assert on.
#[cfg(any(test, feature = "verify-pipelines", feature = "bench-harness"))]
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    pub(crate) source_errors: std::sync::Mutex<Vec<(std::path::PathBuf, SourceStage, String)>>,
    pub(crate) size_changes: std::sync::Mutex<Vec<(std::path::PathBuf, u64, u64)>>,
    pub(crate) length_mismatches: std::sync::Mutex<Vec<(std::path::PathBuf, IndexLengthMismatch)>>,
    pub(crate) undecodable_trees: std::sync::Mutex<Vec<(std::path::PathBuf, TreeId, String)>>,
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

    fn index_length_mismatch(&self, path: &Path, mismatch: &IndexLengthMismatch) {
        self.length_mismatches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), *mismatch));
    }

    fn parent_tree_undecodable(&self, path: &Path, id: TreeId, message: &str) {
        self.undecodable_trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), id, message.to_owned()));
    }
}
