//! hodd's backup source for hodd-repo (docs/design.md §2).
//!
//! [`ShadowSource`] walks the configured roots in **original-path space** (`C:\...`) and asks a
//! [`Resolver`] where each directory is actually read from: the live volume in M1
//! ([`LiveResolver`]), a VSS shadow device from M2 (`hodd_vss::path::ShadowMap`). The
//! snapshot always records the original paths.
//!
//! Portable parts (excludes, roots, reparse buffer parsing, the walk itself) are tested on
//! Linux; the `sys` module holds the per-OS file system calls.

#[cfg(any(windows, test))]
mod dirinfo;
pub mod excludes;
pub mod fntb;
#[cfg(any(windows, test))]
mod le_cursor;
mod mode;
#[cfg(any(windows, test))]
mod reparse;
mod resolve;
pub mod roots;
pub mod source;
mod sys;
pub mod winattrs;

pub use excludes::{
    ExcludeError, ExcludeHostPaths, ExcludeRules, ExcludeSet, ValidatedExcludes,
    WINDOWS_SYSTEM_PRESET,
};
pub use resolve::{LiveResolver, PrefixResolver, Resolved, Resolver};
pub use roots::{RootError, canonical_roots, check_aliases, parse_roots};
pub use source::{BackupFile, Notes, ShadowSource, ShadowWalk};
