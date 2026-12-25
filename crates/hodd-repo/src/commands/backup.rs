//! `backup` subcommand
use log::debug;

use std::{path::PathBuf, sync::Arc, time::Instant};

use crate::{
    ArchiveCancellation, ReadSource,
    archiver::{
        Archiver,
        parent::{Parent, ParentCounts},
    },
    backend::dry_run::DryRunBackend,
    blob::packer::Cancel,
    diagnostics::BackupDiagnostics,
    error::{ErrorKind, RusticError, RusticResult},
    observe::{Observer, SourceWork},
    parallelism::Parallelism,
    repofile::{SnapshotFile, SnapshotId},
    repository::{IndexedIdsStatus, Repository},
};

#[derive(Clone, Default, Debug)]
#[non_exhaustive]
/// Options for the `backup` command.
pub struct BackupOptions {
    /// Dry-run mode: Don't write any data or snapshot
    dry_run: bool,

    /// Counts the backup's source work (files opened, chunks read) into this handle.
    source_work: Option<Arc<SourceWork>>,

    cancellation: Option<ArchiveCancellation>,

    expected_files: Vec<(PathBuf, u64)>,
}

impl BackupOptions {
    /// Sets dry-run mode.
    #[must_use]
    pub const fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Uses the given stop signal for this archive.
    ///
    /// Cancellation is cooperative. The archive joins in-flight work and attempts to
    /// index completed packs before returning. A snapshot write already started may finish.
    #[must_use]
    pub fn cancellation(mut self, cancellation: ArchiveCancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Has the snapshot say whether its tree holds these files: each by its path in the tree
    /// (`C/dir/file` for a Windows drive) as a regular file of the given size. The counts are
    /// [`SnapshotSummary::expected_files`] and [`SnapshotSummary::expected_files_missing`]. A
    /// missing file does not fail the backup.
    ///
    /// [`SnapshotSummary::expected_files`]: crate::repofile::SnapshotSummary::expected_files
    /// [`SnapshotSummary::expected_files_missing`]: crate::repofile::SnapshotSummary::expected_files_missing
    #[must_use]
    pub fn expected_files(mut self, files: Vec<(PathBuf, u64)>) -> Self {
        self.expected_files = files;
        self
    }

    /// Counts the backup's source work into `counters`.
    #[must_use]
    pub fn source_work(mut self, counters: Arc<SourceWork>) -> Self {
        self.source_work = Some(counters);
        self
    }
}

/// How the comparison with the parent snapshot went, whether or not the archive succeeded.
/// Empty without a parent.
#[derive(Clone, Debug, Default)]
pub struct ParentOutcome {
    /// The parent snapshot and why its root tree could not be read. It then supplied no
    /// baseline.
    pub unreadable_root: Option<(SnapshotId, String)>,
    /// As in [`SnapshotSummary::parent_tree_read_failures`], an unreadable root included.
    ///
    /// [`SnapshotSummary::parent_tree_read_failures`]: crate::repofile::SnapshotSummary::parent_tree_read_failures
    pub tree_read_failures: u64,
    /// As in [`SnapshotSummary::parent_nodes_rejected`].
    ///
    /// [`SnapshotSummary::parent_nodes_rejected`]: crate::repofile::SnapshotSummary::parent_nodes_rejected
    pub nodes_rejected: u64,
}

/// An archive whose parent is loaded and which has written nothing yet, from
/// [`Repository::prepare_archive`].
#[allow(missing_debug_implementations)]
pub struct PreparedArchive<'a> {
    repo: &'a Repository<IndexedIdsStatus>,
    dry_run: bool,
    cancel: Cancel,
    widths: Parallelism,
    /// Origin of the summary's `total_duration`: the archive operation, parent setup included.
    started: Instant,
    /// The parent snapshot the caller supplied.
    snapshot: Option<SnapshotId>,
    parent: Parent,
    expected_files: Vec<(PathBuf, u64)>,
}

impl Repository<IndexedIdsStatus> {
    /// Loads the root tree of the parent the caller chose, as in [`Self::archive`], and
    /// returns the archive that will use it. Nothing is written before
    /// [`PreparedArchive::run`], so a caller can report a parent that cannot be used
    /// before the long part of the backup.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Stopped`] if the archive is already cancelled. An unreadable
    /// root is no error: see [`PreparedArchive::parent_outcome`].
    pub fn prepare_archive(
        &self,
        opts: &BackupOptions,
        parent: Option<&SnapshotFile>,
    ) -> RusticResult<PreparedArchive<'_>> {
        let observer = opts.source_work.as_ref().map(|counters| {
            let observer: Arc<dyn Observer> = counters.clone();
            observer
        });
        prepare_archive(self, opts, parent, observer, Parallelism::host())
    }
}

/// [`Repository::prepare_archive`], with this archive watched by `observer` and run at
/// `widths` rather than the host's.
pub(crate) fn prepare_archive<'a>(
    repo: &'a Repository<IndexedIdsStatus>,
    opts: &BackupOptions,
    parent: Option<&SnapshotFile>,
    observer: Option<Arc<dyn Observer>>,
    widths: Parallelism,
) -> RusticResult<PreparedArchive<'a>> {
    let cancel = Cancel::with_cancellation(observer, opts.cancellation.clone().unwrap_or_default());
    if cancel.is_set() {
        return Err(Cancel::stopped());
    }
    let started = Instant::now();
    match parent {
        None => debug!("using no parent"),
        Some(parent) => debug!("loading parent {}", parent.id),
    }
    Ok(PreparedArchive {
        repo,
        dry_run: opts.dry_run,
        cancel,
        widths,
        started,
        snapshot: parent.map(|parent| parent.id),
        parent: Parent::new(repo.dbe(), repo.index(), parent.map(|parent| parent.tree)),
        expected_files: opts.expected_files.clone(),
    })
}

impl PreparedArchive<'_> {
    /// How the comparison with the parent went so far: before the run, how its root loaded.
    #[must_use]
    pub fn parent_outcome(&self) -> ParentOutcome {
        ParentOutcome {
            unreadable_root: self.snapshot.zip(self.parent.root_error.clone()),
            tree_read_failures: self.parent.counts.tree_read_failures(),
            nodes_rejected: self.parent.counts.nodes_rejected(),
        }
    }

    /// The counts of [`Self::parent_outcome`], to be read while [`Self::run`] works.
    #[must_use]
    pub fn parent_counts(&self) -> ParentCounts {
        self.parent.counts.clone()
    }

    /// Archives a source. The outcome of the parent comparison is returned with an error
    /// too, counted up to where the archive stopped.
    ///
    /// Every skipped entry and every file whose read length differed from its stat goes to
    /// `diagnostics`, as does repository damage met below the parent's root, as it happens
    /// and whether or not the archive succeeds. Check the summary for the source error
    /// count and unrepaired trees.
    ///
    /// # Errors
    ///
    /// The result is an invalid-input error for empty roots, the first fatal backup error,
    /// or [`ErrorKind::Stopped`] on cancellation.
    pub fn run<S>(
        mut self,
        src: &S,
        snap: SnapshotFile,
        diagnostics: &dyn BackupDiagnostics,
    ) -> (RusticResult<SnapshotFile>, ParentOutcome)
    where
        S: ReadSource + 'static,
        S::Open: Send,
        S::Iter: Send,
    {
        let result = self.archive(src, snap, diagnostics);
        (result, self.parent_outcome())
    }

    fn archive<S>(
        &mut self,
        src: &S,
        mut snap: SnapshotFile,
        diagnostics: &dyn BackupDiagnostics,
    ) -> RusticResult<SnapshotFile>
    where
        S: ReadSource + 'static,
        S::Open: Send,
        S::Iter: Send,
    {
        let backup_paths = src.roots();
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

        // The lineage of the archive that runs, whatever `snap` carried: the parent only if
        // its root tree was there to compare against. A parent whose root failed to load
        // compared nothing (every file is read), so the snapshot does not claim it.
        snap.parent = self
            .snapshot
            .filter(|_| self.parent.loaded_root().is_some());
        snap.parents = snap.parent.into_iter().collect();

        let be = DryRunBackend::new(self.repo.dbe().clone(), self.dry_run);
        debug!("starting to backup {backup_paths:?} ...");
        let mut archiver = Archiver::with_cancel(
            be,
            self.repo.index(),
            self.repo.config(),
            &mut self.parent,
            snap,
            self.started,
            self.cancel.clone(),
            self.widths,
        )?;
        archiver.expect_files(&self.expected_files);
        archiver.archive(src, diagnostics)
    }
}
