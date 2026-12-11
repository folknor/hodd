//! hodd's local run lock (docs/design.md §6.2 step 1): an exclusive lock on `run.lock`,
//! held for the whole run and released by the OS when the process ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

use anyhow::{Context, Result};

pub struct RunLock {
    _file: File,
}

/// `Ok(None)` if another run holds the lock (exit 11).
pub fn acquire(path: &Path) -> Result<Option<RunLock>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening run lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(RunLock { _file: file })),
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
        let p = d.path().join("run.lock");
        let a = acquire(&p).unwrap();
        assert!(a.is_some());
        assert!(acquire(&p).unwrap().is_none());
        drop(a);
        assert!(acquire(&p).unwrap().is_some());
    }
}
