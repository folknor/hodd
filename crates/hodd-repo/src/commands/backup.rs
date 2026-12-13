//! `backup` subcommand
use log::debug;

use std::{path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{
    ReadSource,
    archiver::{Archiver, parent::Parent},
    backend::dry_run::DryRunBackend,
    diagnostics::BackupDiagnostics,
    error::{ErrorKind, RusticError, RusticResult},
    observe::{Observer, SourceWork},
    parallelism::Parallelism,
    repofile::{SnapshotFile, SnapshotId},
    repository::{IndexedIds, Repository},
};

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
#[non_exhaustive]
/// How the backup compares against its parent snapshot. The parent itself is chosen by
/// the caller of [`Repository::archive`]; there is no selection here.
///
/// The three switches are deliberately retained because tests exercise distinct
/// behaviors with them. The hodd worker leaves all three at their defaults.
pub struct ParentOptions {
    /// Skip writing of snapshot if nothing changed w.r.t. the parent snapshot.
    pub skip_if_unchanged: bool,

    /// Ignore ctime changes when checking for modified files
    pub ignore_ctime: bool,

    /// Ignore inode number changes when checking for modified files
    pub ignore_inode: bool,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[non_exhaustive]
/// Options for the `backup` command.
pub struct BackupOptions {
    /// Dry-run mode: Don't write any data or snapshot
    pub dry_run: bool,

    #[serde(flatten)]
    /// Options how to use a parent snapshot
    pub parent_opts: ParentOptions,

    /// Counts the backup's source work (files opened, chunks read) into this handle.
    #[serde(skip)]
    pub source_work: Option<Arc<SourceWork>>,
}

impl BackupOptions {
    /// Sets dry-run mode.
    #[must_use]
    pub const fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Counts the backup's source work into `counters`.
    #[must_use]
    pub fn source_work(mut self, counters: Arc<SourceWork>) -> Self {
        self.source_work = Some(counters);
        self
    }
}

/// Which parent snapshot supplied the comparison baseline for an archive.
#[derive(Debug)]
pub enum ParentOutcome {
    /// No parent snapshot was supplied.
    NoParent,
    /// The parent root was read and supplied a baseline.
    Used,
    /// The supplied snapshot's root was unreadable, so it supplied no baseline.
    RootUnreadable {
        /// The snapshot the caller supplied.
        snapshot_id: SnapshotId,
        /// The error from reading or decoding its root tree.
        error: String,
    },
}

impl ParentOutcome {
    /// Return the parent snapshot ID and root read error when the root was unreadable.
    #[must_use]
    pub fn unreadable_root(&self) -> Option<(SnapshotId, &str)> {
        match self {
            Self::RootUnreadable { snapshot_id, error } => Some((*snapshot_id, error)),
            Self::NoParent | Self::Used => None,
        }
    }
}

impl<R: IndexedIds> Repository<R> {
    /// Archive a source and return the snapshot and the outcome of loading its parent.
    ///
    /// The caller chooses the parent as in [`Self::archive`]. Every skipped entry and
    /// every file whose read length differed from its stat goes to `diagnostics`, as it
    /// happens and whether or not the archive succeeds. Check the summary for the source
    /// error count, parent degradation and unrepaired trees.
    ///
    /// # Errors
    ///
    /// Returns an invalid-input error for empty roots or the first fatal backup error.
    pub fn archive_with_parent_outcome<S>(
        &self,
        opts: &BackupOptions,
        parent: Option<&SnapshotFile>,
        src: &S,
        snap: SnapshotFile,
        backup_paths: &[PathBuf],
        diagnostics: &dyn BackupDiagnostics,
    ) -> RusticResult<(SnapshotFile, ParentOutcome)>
    where
        S: ReadSource + 'static,
        S::Open: Send,
        S::Iter: Send,
    {
        let observer = opts.source_work.as_ref().map(|counters| {
            let observer: Arc<dyn Observer> = counters.clone();
            observer
        });
        archive_with_parent_outcome(
            self,
            opts,
            parent,
            src,
            snap,
            backup_paths,
            diagnostics,
            observer,
            Parallelism::host(),
        )
    }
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
/// * `diagnostics` - Receives the per-entry diagnostics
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
    snap: SnapshotFile,
    backup_paths: &[PathBuf],
    diagnostics: &dyn BackupDiagnostics,
) -> RusticResult<SnapshotFile>
where
    R: IndexedIds,
    S: ReadSource + 'static,
    <S as ReadSource>::Open: Send,
    <S as ReadSource>::Iter: Send,
{
    repo.archive_with_parent_outcome(opts, parent, src, snap, backup_paths, diagnostics)
        .map(|(snapshot, _)| snapshot)
}

/// [`Repository::archive_with_parent_outcome`], with this archive watched by `observer`
/// and run at `widths` rather than the host's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn archive_with_parent_outcome<S, R>(
    repo: &Repository<R>,
    opts: &BackupOptions,
    parent: Option<&SnapshotFile>,
    src: &S,
    mut snap: SnapshotFile,
    backup_paths: &[PathBuf],
    diagnostics: &dyn BackupDiagnostics,
    observer: Option<Arc<dyn Observer>>,
    widths: Parallelism,
) -> RusticResult<(SnapshotFile, ParentOutcome)>
where
    R: IndexedIds,
    S: ReadSource + 'static,
    S::Open: Send,
    S::Iter: Send,
{
    // Origin of the summary's `total_duration`: the archive operation, parent setup included.
    let started = std::time::Instant::now();
    if backup_paths.is_empty() {
        return Err(RusticError::new(
            ErrorKind::InvalidInput,
            "At least one backup root is required.",
        ));
    }

    // The same guard applies to every source entry in the archiver.
    for path in backup_paths {
        crate::archiver::check_path_prefix(path)?;
    }

    let index = repo.index();
    snap.paths.set_paths(backup_paths).map_err(|err| {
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
                .collect::<Vec<_>>()
                .join(","),
        )
    })?;

    let parent_opts = &opts.parent_opts;
    let mut tree = Parent::new(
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
    // Return a failed root read to the caller that owns backup diagnostics.
    let outcome = match parent {
        None => {
            debug!("using no parent");
            ParentOutcome::NoParent
        }
        Some(parent) => tree.root_error.take().map_or_else(
            || {
                debug!("using parent {}", parent.id);
                ParentOutcome::Used
            },
            |error| ParentOutcome::RootUnreadable {
                snapshot_id: parent.id,
                error,
            },
        ),
    };
    snap.parent = lineage.map(|parent| parent.id);
    snap.parents = snap.parent.into_iter().collect();
    let parent = tree;

    let be = DryRunBackend::new(repo.dbe().clone(), opts.dry_run);
    debug!("starting to backup {backup_paths:?} ...");
    let archiver = Archiver::new(
        be,
        index,
        repo.config(),
        parent,
        snap,
        started,
        observer,
        widths,
    )?;
    let snapshot = archiver.archive(src, opts.parent_opts.skip_if_unchanged, diagnostics)?;
    Ok((snapshot, outcome))
}
