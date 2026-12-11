//! `backup` subcommand
use derive_setters::Setters;
use itertools::Itertools;
use log::{info, warn};

use std::path::PathBuf;

use path_dedot::ParseDot;
use serde_derive::{Deserialize, Serialize};

use crate::{
    ReadSource,
    archiver::{Archiver, parent::Parent},
    backend::dry_run::DryRunBackend,
    error::{ErrorKind, RusticError, RusticResult},
    repofile::SnapshotFile,
    repository::{IndexedIds, Repository},
};

#[derive(Clone, Default, Debug, Deserialize, Serialize, Setters)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[setters(into)]
#[allow(clippy::struct_excessive_bools)]
#[non_exhaustive]
/// How the backup compares against its parent snapshot. The parent itself is chosen by
/// the caller of [`Repository::archive`]; there is no selection here.
pub struct ParentOptions {
    /// Skip writing of snapshot if nothing changed w.r.t. the parent snapshot.
    pub skip_if_unchanged: bool,

    /// Ignore ctime changes when checking for modified files
    pub ignore_ctime: bool,

    /// Ignore inode number changes when checking for modified files
    pub ignore_inode: bool,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize, Setters)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[setters(into)]
#[non_exhaustive]
/// Options for the `backup` command.
pub struct BackupOptions {
    /// Manually set backup path in snapshot
    pub as_path: Option<PathBuf>,

    /// Don't scan the backup source for its size - this disables ETA estimation for backup.
    pub no_scan: bool,

    /// Dry-run mode: Don't write any data or snapshot
    pub dry_run: bool,

    #[serde(flatten)]
    /// Options how to use a parent snapshot
    pub parent_opts: ParentOptions,
}

/// Archive data, create a snapshot.
///
/// # Type Parameters
///
/// * `R` - The type of the indexed IDs (repository).
/// * `S` - The type of the backup source.
///
/// # Arguments
///
/// * `repo` - The repository to use
/// * `opts` - The backup options
/// * `parent` - The parent snapshot the caller chose, if any (see [`Repository::archive`])
/// * `src` - The source to backup
/// * `snap` - The snapshot with raw information
///
/// # Errors
///
/// * The first fatal error of the backup ([`Archiver::archive`]).
///
/// # Returns
///
/// The snapshot pointing to the backup'ed data.
pub(crate) fn archive<S, R>(
    repo: &Repository<R>,
    opts: &BackupOptions,
    parent: Option<&SnapshotFile>,
    src: &S,
    mut snap: SnapshotFile,
    backup_paths: &[PathBuf],
) -> RusticResult<SnapshotFile>
where
    R: IndexedIds,
    S: ReadSource + 'static,
    <S as ReadSource>::Open: Send,
    <S as ReadSource>::Iter: Send,
{
    let index = repo.index();

    let as_path = opts
        .as_path
        .as_ref()
        .map(|p| -> RusticResult<_> {
            Ok(p.parse_dot()
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InvalidInput,
                        "Failed to parse dotted path `{path}`",
                        err,
                    )
                    .attach_context("path", p.display().to_string())
                })?
                .to_path_buf())
        })
        .transpose()?;

    let paths = as_path
        .as_ref()
        .map_or(backup_paths, |p| std::slice::from_ref(p));

    snap.paths.set_paths(paths).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to set paths `{paths}` in snapshot.",
            err,
        )
        .attach_context(
            "paths",
            backup_paths
                .iter()
                .map(|p| p.display().to_string())
                .join(","),
        )
    })?;

    let parent_opts = &opts.parent_opts;
    let tree = Parent::new(
        repo.dbe(),
        index,
        parent.map(|parent| parent.tree),
        parent_opts.ignore_ctime,
        parent_opts.ignore_inode,
    );
    // The lineage of the archive that runs, whatever `snap` carried: the parent only if
    // its root tree was there to compare against. A parent whose root failed to load
    // compared nothing (every file is read), so the snapshot does not claim it.
    let lineage = parent.filter(|_| tree.loaded_root().is_some());
    match (parent, lineage) {
        (None, _) => info!("using no parent"),
        (Some(parent), None) => warn!(
            "the tree of parent snapshot {} could not be read; backing up without a parent",
            parent.id
        ),
        (Some(parent), Some(_)) => info!("using parent {}", parent.id),
    }
    snap.parent = lineage.map(|parent| parent.id);
    snap.parents = snap.parent.into_iter().collect();
    let parent = tree;

    let be = DryRunBackend::new(repo.dbe().clone(), opts.dry_run);
    info!("starting to backup {backup_paths:?} ...");
    let archiver = Archiver::new(be, index, repo.config(), parent, snap)?;
    let p = repo.progress_bytes("backing up...");

    archiver.archive(
        src,
        &backup_paths[0],
        as_path.as_ref(),
        opts.parent_opts.skip_if_unchanged,
        opts.no_scan,
        &p,
    )
}
