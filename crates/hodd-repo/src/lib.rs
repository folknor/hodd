/*!
hodd's fork of `rustic_core` 0.14.0 and `rustic_backend` 0.8.0.

Copyright the rustic-rs team, Apache-2.0 OR MIT; README.md in this crate gives provenance
and what changed. The local backend from `rustic_backend` is in [`backends`].

A library for deduplicated and encrypted backups, using repositories as specified in the [`restic repository design`](https://github.com/restic/restic/blob/master/doc/design.rst).

# Overview

This section gives a brief overview of the primary types in this crate:

The main type is the [`Repository`] type which describes a way to access a repository.
It can be in different states and allows - depending on the state - various high-level
actions to be performed on the repository like listing snapshots and archiving data.

Besides this, various `*Option` types exist which allow to specify options for accessing a
[`Repository`] or for the methods used within a [`Repository`]. Those types usually offer
setter methods.

There are also lower level data types which represent the stored repository format or
help accessing/writing it. Those are collected in the [`repofile`] module. These types typically
implement [`serde::Serialize`] and [`serde::Deserialize`].

# Example - initialize a local repository

```rust
use std::sync::Arc;
use hodd_repo::{
    ConfigOptions, KeyOptions, Repository, RepositoryOptions,
    backends::LocalBackend,
};

# let dir = hodd_test_fixture::TestDir::new()?;
# let path = dir.path().to_str().ok_or_else(|| anyhow::anyhow!("non-Unicode fixture path"))?;
let backend = LocalBackend::new(path);

let repo = Repository::new(&RepositoryOptions::default(), Arc::new(backend))
    .init("password", &KeyOptions::default(), &ConfigOptions::default())?;
let listing = repo.get_all_snapshots()?;
assert!(listing.snapshots.is_empty() && listing.is_complete());
# Ok::<(), anyhow::Error>(())
```
*/

// Workspace lints don't seem to work for this?
#![allow(clippy::redundant_pub_crate)]
// formatting args are used for error messages
#![allow(clippy::literal_string_with_formatting_args)]

pub(crate) mod archiver;
pub(crate) mod backend;
pub mod backends;
#[cfg(feature = "bench-harness")]
pub mod bench;
pub(crate) mod blob;
pub(crate) mod chunker;
pub(crate) mod commands;
pub(crate) mod crypto;
pub(crate) mod diagnostics;
pub mod durable;
pub(crate) mod error;
#[doc(hidden)]
pub mod hex;
pub(crate) mod id;
pub(crate) mod index;
pub(crate) mod observe;
pub(crate) mod parallelism;
mod pipeline;
mod randomness;
#[cfg(windows)]
#[doc(hidden)]
pub mod relative;
/// Structs which are saved in JSON or binary format in the repository
pub mod repofile;
pub(crate) mod repository;
mod units;
pub use units::ByteSize;
#[cfg(feature = "verify-pipelines")]
#[doc(hidden)]
pub mod verify;

// re-export jiff
pub use jiff;

pub use crate::{
    archiver::parent::ParentCounts,
    backend::{
        BackendFile, BytesList, BytesListReader, FILE_EXISTS, FILE_TOO_LARGE, FileSink, FileType,
        RANGE_PAST_END, ReadBackend, ReadSource, ReadSourceEntry, ReadSourceError, ReadSourceOpen,
        WriteBackend, check_at_most, existing_file_conflict, range_past_end, stored_name,
    },
    blob::{BlobType, DataId, packer::ArchiveCancellation, tree::TreeId},
    commands::{
        backup::{BackupOptions, ParentOutcome, PreparedArchive},
        config::ConfigOptions,
        key::KeyOptions,
    },
    crypto::{MASTER_KEY_LEN, MasterKeyBytes, Secret},
    diagnostics::{BackupDiagnostics, IndexLengthMismatch, SourceStage},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::{HexId, Id},
    observe::SourceWork,
    parallelism::budget::MAX_UNOPENED_ENTRIES,
    repofile::{
        keyfile::format_passed_over_keys,
        snapshotfile::{SnapshotListing, SnapshotOptions, StringList, UNREPAIRED_TREES_TAG},
    },
    repository::{
        IndexedIdsStatus, Open, OpenStatus, ReadWarningSink, Repository, RepositoryOptions,
        RepositoryWarning,
        credentials::Credentials,
        lock::{LockError, LockOwner, LockWaits, RepositoryLock},
        log_read_warning,
    },
};
