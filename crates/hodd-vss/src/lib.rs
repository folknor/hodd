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
//!   Before returning a set, the requester checks each root's shadow path for reparse points
//!   and requires its filesystem file ID to match the one read during discovery.
//! - Never fall back to the live path. A [`path::Resolution::Blocked`] root is unreadable.
//!   At a blocked mount edge, classify the entry in the parent shadow without following it.
//!   An ordinary directory there stays on the parent shadow.
//! - Reparse points other than the verified mount edges the map crosses itself are stored as
//!   links and never followed in the shadow.
//! - Shadow device paths expire with the set: signal [`SnapshotSet::complete`] only after the
//!   backup is committed to its destination.
//! - Opening directories through the shadow needs `FILE_FLAG_BACKUP_SEMANTICS`; bypassing file
//!   ACLs additionally needs `SeBackupPrivilege` enabled by the caller.
//!
//! The process must run as Administrator or Backup Operator, natively (not under WOW64).
//!
//! The requester API ([`SnapshotSet`]) exists only on Windows; paths, errors, options and the
//! writer policy are portable.

mod error;
mod hresult_names;
pub mod path;
// Planning is driven by the Windows requester; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod plan;
// The retry loop is driven by the Windows requester; on other targets only its tests use it.
#[cfg(any(windows, test))]
mod retry;
mod types;
mod writer;

#[cfg(feature = "fault-injection")]
pub mod fault;

#[cfg(windows)]
mod win;

pub use error::{CleanupIssue, Error, ErrorKind, HResult};
pub use path::BlockReason;
pub use types::*;
pub use writer::{OtherWriters, WriterFinding, WriterPolicy, WriterSelector};

// The requester and its in-flight create and release handles.
#[cfg(windows)]
pub use win::{Creating, Finishing, SnapshotSet};
