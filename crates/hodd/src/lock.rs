//! hodd's local run lock (docs/design.md §6.2 step 1): an exclusive lock on `run.lock`,
//! held for the whole run and released by the OS when the process ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub struct RunLock {
    _file: File,
    state_dir: PathBuf,
}

impl RunLock {
    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }
}

pub(crate) fn lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("run.lock")
}

/// Creates the state directory if missing, takes the lock in it and, once the lock is held,
/// makes the directory's path durable (see [`sync_ancestors`]). `Ok(None)` if another run
/// holds the lock (exit 11). The returned lock carries the canonical state directory, so
/// the journal and lock name one resolved path for the whole run.
pub fn acquire(state_dir: &Path) -> Result<Option<RunLock>> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let state_dir = std::fs::canonicalize(state_dir)
        .with_context(|| format!("resolving {}", state_dir.display()))?;
    let path = lock_file(&state_dir);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening run lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            sync_ancestors(&state_dir)?;
            Ok(Some(RunLock {
                _file: file,
                state_dir,
            }))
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
        let d = tempfile::tempdir()?;
        let nested = d.path().join("a").join("b").join("state");
        let lock = acquire(&nested)?.context("lock is free")?;
        assert!(nested.join("run.lock").is_file());
        assert_eq!(lock.state_dir(), std::fs::canonicalize(&nested)?);
        Ok(())
    }

    #[test]
    fn second_acquire_fails_until_released() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path();
        let a = acquire(p)?;
        assert!(a.is_some());
        assert!(acquire(p)?.is_none());
        drop(a);
        assert!(acquire(p)?.is_some());
        Ok(())
    }
}
