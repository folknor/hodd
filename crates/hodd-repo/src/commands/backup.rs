//! `backup` subcommand
use derive_setters::Setters;
use itertools::Itertools;
use log::info;

use std::path::PathBuf;

use path_dedot::ParseDot;
use serde_derive::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

use crate::{
    ReadSource,
    archiver::{Archiver, parent::Parent},
    backend::dry_run::DryRunBackend,
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{
        SnapshotFile,
        snapshotfile::grouping::{SnapshotGroup, SnapshotGroupCriterion},
    },
    repository::{IndexedIds, IndexedTree, Repository},
};

/// `backup` subcommand
#[serde_as]
#[derive(Clone, Default, Debug, Deserialize, Serialize, Setters)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[setters(into)]
#[allow(clippy::struct_excessive_bools)]
#[non_exhaustive]
/// Options how the backup command uses a parent snapshot.
pub struct ParentOptions {
    /// Group snapshots by any combination of host,label,paths,tags to find a suitable parent (default: host,label,paths)
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub group_by: Option<SnapshotGroupCriterion>,

    /// Snapshot to use as parent (can be specified multiple times)
    pub parents: Vec<String>,

    /// Skip writing of snapshot if nothing changed w.r.t. the parent snapshot.
    pub skip_if_unchanged: bool,

    /// Use no parent, read all files
    pub force: bool,

    /// Ignore ctime changes when checking for modified files
    pub ignore_ctime: bool,

    /// Ignore inode number changes when checking for modified files
    pub ignore_inode: bool,
}

impl ParentOptions {
    /// Selects the parent snapshots by the options.
    ///
    /// `force` selects none. Each entry of `parents` is resolved on its own: an id or id
    /// prefix names its snapshot whatever its group, `latest` / `latest~N` picks from
    /// the snapshots in the group of `snap`. Without `parents`, the latest snapshot in
    /// the group is the parent, and an empty group means no parent.
    ///
    /// # Errors
    ///
    /// * If a named snapshot cannot be found or read, or a `latest` selector finds none.
    /// * If the snapshots cannot be listed.
    pub(crate) fn select<R: IndexedTree>(
        &self,
        repo: &Repository<R>,
        snap: &SnapshotFile,
    ) -> RusticResult<Vec<SnapshotFile>> {
        let group = SnapshotGroup::from_snapshot(snap, self.group_by.unwrap_or_default());
        let p = repo.progress_counter("");
        if self.force {
            Ok(Vec::new())
        } else if self.parents.is_empty() {
            let candidates =
                SnapshotFile::iter_all_from_backend(repo.dbe(), |snap| group.matches(snap), &p)?;
            // an empty group: no parent
            Ok(candidates
                .max_by(|s1, s2| s1.time.cmp(&s2.time))
                .into_iter()
                .collect())
        } else {
            self.parents
                .iter()
                .map(|parent| {
                    SnapshotFile::from_str(repo.dbe(), parent, |snap| group.matches(snap), &p)
                })
                .collect()
        }
    }

    /// The [`Parent`] for archiving with the given parent snapshots.
    fn parent<R: IndexedTree>(&self, repo: &Repository<R>, parents: &[&SnapshotFile]) -> Parent {
        Parent::new(
            repo.dbe(),
            repo.index(),
            parents.iter().map(|parent| parent.tree),
            self.ignore_ctime,
            self.ignore_inode,
        )
    }
}

/// Where [`archive`] takes its parent snapshots from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ParentChoice<'a> {
    /// Selected by [`ParentOptions::select`].
    Options,
    /// Chosen by the caller: this snapshot, already read from the repository, or none.
    Resolved(Option<&'a SnapshotFile>),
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
/// * `src` - The source to backup
/// * `snap` - The snapshot with raw information
/// * `choice` - Where the parent snapshots come from
///
/// # Errors
///
/// * If the parent snapshots cannot be selected ([`ParentOptions::select`]).
/// * The first fatal error of the backup ([`Archiver::archive`]).
///
/// # Returns
///
/// The snapshot pointing to the backup'ed data.
pub(crate) fn archive<S, R>(
    repo: &Repository<R>,
    opts: &BackupOptions,
    src: &S,
    mut snap: SnapshotFile,
    backup_paths: &[PathBuf],
    choice: ParentChoice<'_>,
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

    let selected;
    let parents: Vec<&SnapshotFile> = match choice {
        ParentChoice::Options => {
            selected = opts.parent_opts.select(repo, &snap)?;
            selected.iter().collect()
        }
        ParentChoice::Resolved(parent) => parent.into_iter().collect(),
    };
    let parent = opts.parent_opts.parent(repo, &parents);
    // the lineage of the archive that runs, whatever `snap` carried
    let parent_ids: Vec<_> = parents.iter().map(|parent| parent.id).collect();
    if parent_ids.is_empty() {
        info!("using no parent");
    } else {
        info!("using parents {}", parent_ids.iter().join(", "));
    }
    snap.parent = parent_ids.first().copied();
    snap.parents = parent_ids;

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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        ConfigOptions, Id, KeyOptions, RepositoryBackends, RepositoryOptions, SnapshotOptions,
        backends::LocalBackend, repofile::snapshotfile::SnapshotId,
    };

    /// A named parent that cannot be read is an error, not a silent full read.
    #[test]
    fn an_unreadable_named_parent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path().to_str().unwrap(), []).unwrap();
        let backends = RepositoryBackends::new(Arc::new(backend));
        let repo = Repository::new(&RepositoryOptions::default().no_cache(true), &backends)
            .unwrap()
            .init("test", &KeyOptions::default(), &ConfigOptions::default())
            .unwrap()
            .to_indexed_ids()
            .unwrap();
        let snap = SnapshotOptions::default().to_snapshot().unwrap();
        let missing = Id::default().to_hex().as_str().to_string();

        let named = ParentOptions::default().parents(vec![missing]);
        assert!(named.select(&repo, &snap).is_err());
        assert!(repo.get_snapshot(&SnapshotId::from(Id::default())).is_err());
        // an empty group is no parent, not an error
        let default = ParentOptions::default().select(&repo, &snap).unwrap();
        assert_eq!(default.len(), 0);
        let forced = ParentOptions::default()
            .force(true)
            .select(&repo, &snap)
            .unwrap();
        assert_eq!(forced.len(), 0);
    }
}
