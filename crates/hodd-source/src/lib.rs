//! hodd's backup source for hodd-repo.
//!
//! [`ShadowSource`] walks the configured roots in **original-path space** (`C:\...`) and asks a
//! [`Resolver`] where to read roots and crossed mounts: the live volume
//! ([`LiveResolver`]) or a VSS shadow device (`hodd_vss::path::ShadowMap`). The
//! snapshot always records the original paths.
//!
//! Portable parts (excludes, roots, reparse buffer parsing, the walk itself) are tested on
//! Linux; the `sys` module holds the per-OS file system calls.

// Only tests may panic on a failed expectation.
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod attributes;
#[cfg(any(windows, test))]
mod descriptor;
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
pub(crate) mod roots;
pub(crate) mod source;
#[cfg(any(windows, test))]
mod streams;
mod sys;
mod winattrs;

pub use attributes::{CONTENT_NOT_CAPTURED, EXTENDED_ATTRIBUTES};
pub use excludes::{
    ExcludeError, ExcludeHostPaths, ExcludeRules, ExcludeSet, RejectedAnchor, ValidatedExcludes,
    WINDOWS_SYSTEM_PRESET,
};
pub use resolve::{LiveResolver, Resolver};
pub use roots::{
    ArtifactError, RootError, Roots, artifact_key, canonical_roots, check_aliases, parse_roots,
};
pub use source::{BackupFile, NoteSink, ShadowSource, ShadowWalk, WalkNoteKind};
pub use winattrs::{CREATION_TIME, FILE_ATTRIBUTES, SECURITY_DESCRIPTOR};
