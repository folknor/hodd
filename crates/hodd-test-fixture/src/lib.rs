//! Owned scratch directories for tests and developer tools.

use std::{
    fs::{self, DirBuilder},
    io,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

/// A scratch directory under Cargo's build directory.
#[derive(Debug)]
pub struct TestDir(PathBuf);

impl TestDir {
    /// Create and take ownership of a fresh fixture directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created.
    pub fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        // Keep fixture paths short on Windows by rooting them above the build script output.
        let base = Path::new(env!("OUT_DIR"))
            .ancestors()
            .nth(3)
            .ok_or_else(|| io::Error::other("unexpected Cargo OUT_DIR"))?;
        let root = base.join("fixtures");
        fs::create_dir_all(&root)?;

        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = DirBuilder::new();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("{}-{id}", process::id()));
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// The owned directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("could not remove fixture {}: {err}", self.0.display());
        }
    }
}
