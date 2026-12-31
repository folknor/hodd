//! Owned scratch directories and the stock restic oracle for tests and developer tools.
//!
//! Scratch lives in the project, not in Cargo's build output: under the gitignored
//! `data/test-scratch` of the checkout that built this crate, or under the directory
//! named by `HODD_TEST_SCRATCH` at run time (for a binary run away from that checkout).
//! `cargo clean` and Cargo's build-directory layout do not touch it.
//!
//! [`interop`] locates and runs the pinned stock restic and rest-server releases. `xattr` sets
//! and lists Linux extended attributes, and `namespace` runs commands as root of a user
//! namespace. On Windows `acl` and `ea` make permissions and extended
//! attributes, and `console` sends console events. The Windows test scripts reach these three
//! through the `hodd-fixture` program.

#[cfg(windows)]
pub mod acl;
#[cfg(windows)]
pub mod console;
#[cfg(any(windows, test))]
pub mod ea;
pub mod interop;
#[cfg(target_os = "linux")]
pub mod namespace;
#[cfg(target_os = "linux")]
pub mod xattr;

use std::{
    fs::{self, DirBuilder},
    io,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

/// The variable that overrides the scratch root at run time.
pub const SCRATCH_VAR: &str = "HODD_TEST_SCRATCH";

/// The scratch root: `HODD_TEST_SCRATCH` if set, else the checkout's `data/test-scratch`.
/// A relative override is resolved against the current directory once, here, so the
/// directories handed out stay put if the process changes directory later.
fn root() -> io::Result<PathBuf> {
    match std::env::var_os(SCRATCH_VAR) {
        Some(value) if value.is_empty() => {
            Err(io::Error::other(format!("{SCRATCH_VAR} is set but empty")))
        }
        Some(value) => std::path::absolute(value),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            // One component per join: Windows paths must not mix separators.
            .map(|workspace| workspace.join("data").join("test-scratch"))
            .ok_or_else(|| io::Error::other("the fixture crate is not inside a workspace")),
    }
}

/// An owned scratch directory under the project's scratch root, removed on drop.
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

        // Skip stale-directory sweeping: PID names cannot prove ownership or liveness across hosts.
        let root = root()?;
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
