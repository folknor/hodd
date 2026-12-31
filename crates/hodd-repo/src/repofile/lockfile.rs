use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};

use crate::{
    backend::FileType,
    repofile::{RepoFile, impl_repofile},
};

impl_repofile!(LockId, FileType::Lock, LockFile);

/// A restic lock, stored under `locks/<ID>`. The fields are those of restic's `Lock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockFile {
    /// When the lock was made or last refreshed. `restic unlock` removes one that is more
    /// than 30 minutes old.
    #[serde(with = "crate::repofile::RusticTime")]
    pub time: ZonedDateTime,
    /// An exclusive lock tolerates no other. Restic takes one to delete or check.
    #[serde(default)]
    pub exclusive: bool,
    /// The machine of the holder. `restic unlock` on a machine of that name also removes the
    /// lock if there is no process `pid`.
    #[serde(default)]
    pub hostname: String,
    /// Who holds it, for messages only.
    #[serde(default)]
    pub username: String,
    /// The process id of the holder.
    #[serde(default)]
    pub pid: i64,
    /// The holder's user id on Unix.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub uid: u32,
    /// The holder's group id on Unix.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gid: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Serde passes a reference to the field.
const fn is_zero(id: &u32) -> bool {
    *id == 0
}

impl std::fmt::Display for LockFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (process {} on {}), last refreshed {}",
            self.username,
            self.pid,
            self.hostname,
            self.time.timestamp()
        )
    }
}
