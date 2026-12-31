//! hodd's local run lock: an exclusive lock on the state directory's lock file,
//! held until the run has published its status, and released by the OS if the process ends
//! before that. A step the run gave up on can outlast it (`step`).

use std::fs::{File, OpenOptions, TryLockError};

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
/// syncs its ancestors where supported. `Ok(None)` if another run holds the lock
/// (exit 11). The returned lock carries the canonical state directory, so the run
/// names one resolved path for its whole length.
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
            // Retry the full chain because a prior run could have created the directories
            // and crashed before syncing them. The journal relies on this before syncing
            // just the state directory. The service account must be able to sync every
            // resolved ancestor. On Windows the path must already be durable.
            hodd_repo::durable::sync_up_to(state.path(), None).with_context(|| {
                format!(
                    "syncing the state directory path {}",
                    state.path().display()
                )
            })?;
            Ok(Some(RunLock { _file: file, state }))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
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
