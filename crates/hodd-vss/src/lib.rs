//! Windows Volume Shadow Copy (VSS) requester.
//!
//! Creates a writer-coordinated (`VSS_CTX_BACKUP`, `VSS_BT_COPY`, non-component mode) shadow
//! copy set of the volumes holding a list of source roots, resolves original paths to shadow
//! paths, reports writer status, and tears the set down. It reads no file data itself.
//!
//! What it promises is a writer-coordinated *filesystem* snapshot: no component selection,
//! so no VSS-based application restore.
//!
//! # Walker contract
//!
//! - Keep the original path for backup identity. Multiple aliases can reach the same shadow path.
//!   Before returning a set, the requester checks each root's shadow path for reparse
//!   points other than cloud ones, which redirect no names, and requires its filesystem file
//!   ID to match the one read during discovery.
//! - Before opening a root in the shadow, check each directory above it with [`probe_ancestor`].
//!   The requester uses the same probe. [`BelowPartlyPresent`] says whether a root the walker
//!   would refuse for a partly present cloud directory fails the set.
//! - Read roots from [`path::ShadowMap::root`] and never fall back to the live path.
//! - At a volume mount point in the shadow, ask [`path::ShadowMap::mounted_volume`] for the
//!   volume its target names and continue there. Mounts can form a cycle, so do not enter a
//!   volume again below itself. A volume that is not in the map was not captured.
//! - Junctions and symbolic links are stored as links and never followed in the shadow. An ordinary
//!   directory is read where its parent led, also at a folder that was a mount when the set
//!   was planned.
//! - Shadow device paths expire with the set: signal [`SnapshotSet::complete`] only after the
//!   backup is committed to its destination.
//! - Opening directories through the shadow needs `FILE_FLAG_BACKUP_SEMANTICS`; bypassing file
//!   ACLs additionally needs `SeBackupPrivilege` enabled by the caller.
//!
//! The process must run as Administrator or Backup Operator, natively (not under WOW64).
//!
//! The requester API ([`SnapshotSet`]) and [`probe_ancestor`] exist only on Windows; paths,
//! errors, options and the writer policy are portable.

// Only tests may panic on a failed expectation.
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod error;
mod hresult_names;
pub mod path;
// Planning is driven by the Windows requester; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod plan;
// Only the Windows requester has a worker to reply; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod reply;
// The retry loop is driven by the Windows requester; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod retry;
// Only the Windows requester has a set to serve; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod serve;
mod types;
mod writer;

#[cfg(feature = "fault-injection")]
pub mod fault;

#[cfg(windows)]
mod win;

pub use error::{
    AttemptError, CleanupIssue, CleanupStep, CreateCause, CreateError, CreateHistory, Error,
    ErrorKind, HResult,
};
pub use types::*;
pub use writer::{OtherWriters, WriterFinding, WriterPolicy, WriterSelector};

// The requester and its in-flight create and release handles.
#[cfg(windows)]
pub use reply::LogUnread;
#[cfg(windows)]
pub use win::{Creating, Finishing, SnapshotSet, probe_ancestor};
