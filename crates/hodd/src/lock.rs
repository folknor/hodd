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

/// `Ok(None)` if another run holds the lock (exit 11).
pub fn acquire(state_dir: &Path) -> Result<Option<RunLock>> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let path = lock_file(state_dir);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening run lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(RunLock {
            _file: file,
            state_dir: state_dir.to_path_buf(),
        })),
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
    fn second_acquire_fails_until_released() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let a = acquire(p).unwrap();
        assert!(a.is_some());
        assert!(acquire(p).unwrap().is_none());
        drop(a);
        assert!(acquire(p).unwrap().is_some());
    }
}
