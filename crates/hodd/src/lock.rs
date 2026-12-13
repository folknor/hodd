//! hodd's local run lock: an exclusive lock on the state directory's lock file,
//! held for the whole run and released by the OS when the process ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

use anyhow::{Context, Result};

use crate::state::StateDir;

pub struct RunLock {
    _file: File,
    state: StateDir,
}

impl RunLock {
    /// The state directory as resolved when the lock was taken: every path a backup run
    /// uses in it comes from here.
    pub(crate) fn state(&self) -> &StateDir {
        &self.state
    }
}

/// Creates the state directory if missing, takes the lock in it and, once the lock is held,
/// makes the directory's path durable (see [`sync_ancestors`]). `Ok(None)` if another run
/// holds the lock (exit 11). The returned lock carries the canonical state directory, so
/// the run names one resolved path for its whole length.
pub fn acquire(configured: &StateDir) -> Result<Option<RunLock>> {
    let dir = configured.path();
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let state = StateDir::new(
        std::fs::canonicalize(dir).with_context(|| format!("resolving {}", dir.display()))?,
    );
    let path = state.lock_file();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening run lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            sync_ancestors(state.path())?;
            Ok(Some(RunLock { _file: file, state }))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// Makes the canonical `state_dir`'s own entry durable, and every ancestor's, by syncing
/// each proper ancestor up to the root. Every run does it, not only the one that created
/// the directories: an earlier run may have created them and crashed before they were
/// synced, leaving them visible but not durable. Every journal durability step syncs only
/// the state directory itself and relies on this having been done.
///
/// The path walked is the resolved one, so a symlink on the configured path must itself
/// already be durable. A sync failure (an ancestor the service account cannot open, say)
/// refuses the run.
///
/// On Windows nothing is done: no flush is documented for a directory, so the state
/// directory and its path are a provisioning prerequisite there.
#[cfg(not(windows))]
fn sync_ancestors(state_dir: &Path) -> Result<()> {
    for dir in state_dir.ancestors().skip(1) {
        hodd_repo::durable::sync_dir(dir)
            .with_context(|| format!("syncing {} (state directory path)", dir.display()))?;
    }
    Ok(())
}

#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)]
fn sync_ancestors(_state_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_ancestors_and_resolves_the_path() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let nested = StateDir::new(d.path().join("a").join("b").join("state"));
        let lock = acquire(&nested)?.context("lock is free")?;
        assert!(nested.lock_file().is_file());
        assert_eq!(lock.state().path(), std::fs::canonicalize(nested.path())?);
        Ok(())
    }

    #[test]
    fn second_acquire_fails_until_released() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().to_path_buf());
        let a = acquire(&p)?;
        assert!(a.is_some());
        assert!(acquire(&p)?.is_none());
        drop(a);
        assert!(acquire(&p)?.is_some());
        Ok(())
    }
}
