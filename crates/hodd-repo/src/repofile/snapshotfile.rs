use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fmt::{self, Display},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Mutex, PoisonError},
};

use jiff::{Span, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::{
    Id,
    backend::{
        FileType,
        decrypt::{DecryptReadBackend, ListedFile},
    },
    blob::tree::TreeId,
    error::{ErrorKind, RusticError, RusticResult},
    impl_repofile,
    parallelism::METADATA_READS,
    progress::Progress,
    repofile::RepoFile,
};

/// [`SnapshotFileErrorKind`] describes the errors that can be returned for `SnapshotFile`s
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum SnapshotFileErrorKind {
    /// non-unicode path `{0:?}`
    NonUnicodePath(PathBuf),
    /// value `{0:?}` not allowed
    ValueNotAllowed(String),
}

pub(crate) type SnapshotFileResult<T> = Result<T, SnapshotFileErrorKind>;

/// Every snapshot file in a repository, read.
///
/// A file whose bytes are bad (they do not hash to the id, or cannot be decrypted,
/// decompressed or parsed) or that is refused for its size (longer than its listed size
/// or the snapshot stored-size ceiling, possibly before any byte was read) is listed in
/// `unreadable` instead of failing the listing, so one such file does not hide the
/// others. A file that could not be read
/// at all fails the listing: a failing backend says nothing about the file, and reading
/// on through it would only spend the time of every remaining read.
///
/// A listing with unreadable files is incomplete: a snapshot missing from `snapshots`
/// may be one of them, so its absence proves nothing.
#[derive(Debug, Default)]
pub struct SnapshotListing {
    /// The snapshots read, in no particular order.
    pub snapshots: Vec<SnapshotFile>,
    /// The files found bad or refused for their size, with the reason.
    pub unreadable: Vec<(SnapshotId, Box<RusticError>)>,
}

impl SnapshotListing {
    /// Whether every snapshot file the backend listed was read, so a snapshot not in
    /// `snapshots` was not in the repository when it was listed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unreadable.is_empty()
    }
}

/// Options for creating a new [`SnapshotFile`] structure for a new backup snapshot.
///
/// This struct derives [`serde::Deserialize`] allowing to use it in config files.
///
/// # Features
///
/// * With the feature `merge` enabled, this also derives [`conflate::Merge`] to allow merging [`SnapshotOptions`] from multiple sources.
/// * With the feature `clap` enabled, this also derives [`clap::Parser`] allowing it to be used as CLI options.
///
/// # Note
///
/// The preferred way is to use [`SnapshotFile::from_options`] to create a `SnapshotFile` for a new backup.
#[derive(Deserialize, Serialize, Clone, Default, Debug)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[non_exhaustive]
pub struct SnapshotOptions {
    /// Label snapshot with given label
    pub label: Option<String>,

    /// Tags to add to snapshot (can be specified multiple times)
    #[serde(with = "tag_lists")]
    pub tags: Vec<StringList>,

    /// Add description to snapshot
    pub description: Option<String>,

    /// Set the backup time manually (e.g. "2021-01-21 14:15:23+0000")
    #[serde(default, with = "crate::repofile::optional_zoned_time")]
    pub time: Option<ZonedDateTime>,

    /// Mark snapshot as uneraseable
    pub delete_never: bool,

    /// Mark snapshot to be deleted after given duration (e.g. 10d)
    #[serde(default, with = "crate::repofile::optional_span")]
    pub delete_after: Option<Span>,

    /// The snapshot's host name; empty when unset (never read from the machine)
    pub host: Option<String>,

    /// The summary's backup command; empty when unset (never read from argv)
    pub command: Option<String>,
}

impl SnapshotOptions {
    /// Sets the snapshot's host name.
    #[must_use]
    pub fn host(mut self, host: impl Into<Option<String>>) -> Self {
        self.host = host.into();
        self
    }

    /// Sets the summary's backup command.
    #[must_use]
    pub fn command(mut self, command: impl Into<Option<String>>) -> Self {
        self.command = command.into();
        self
    }
}

/// Tag lists as strings, each in the comma-separated form of [`StringList`]'s
/// `Display` and `FromStr`.
mod tag_lists {
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer, Serializer, de};

    use super::StringList;

    pub(super) fn serialize<S: Serializer>(
        lists: &[StringList],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(lists.iter().map(ToString::to_string))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<StringList>, D::Error> {
        Vec::<String>::deserialize(deserializer)?
            .iter()
            .map(|s| StringList::from_str(s).map_err(de::Error::custom))
            .collect()
    }
}

impl SnapshotOptions {
    /// Add tags to this [`SnapshotOptions`]
    ///
    /// # Arguments
    ///
    /// * `tag` - The tag to add
    ///
    /// # Errors
    ///
    /// * If the tag is not valid unicode
    ///
    /// # Returns
    ///
    /// The modified [`SnapshotOptions`]
    pub fn add_tags(mut self, tag: &str) -> RusticResult<Self> {
        self.tags.push(StringList::from_str(tag).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InvalidInput,
                "Failed to create string list from tag `{tag}`. The value must be a valid unicode string.",
                err,
            )
            .attach_context("tag", tag)
        })?);
        Ok(self)
    }

    /// Create a new [`SnapshotFile`] using this `SnapshotOption`s
    ///
    /// # Errors
    ///
    ///
    /// # Returns
    ///
    /// The new [`SnapshotFile`]
    pub fn to_snapshot(&self) -> RusticResult<SnapshotFile> {
        SnapshotFile::from_options(self)
    }
}

/// Summary information about a snapshot.
///
/// This is an extended version of the summaryOutput structure of restic in
/// restic/internal/ui/backup$/json.go
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct SnapshotSummary {
    /// New files compared to the last (i.e. parent) snapshot
    pub files_new: u64,

    /// Changed files compared to the last (i.e. parent) snapshot
    pub files_changed: u64,

    /// Unchanged files compared to the last (i.e. parent) snapshot
    pub files_unmodified: u64,

    /// Total processed files
    pub total_files_processed: u64,

    /// Total size of all processed files
    pub total_bytes_processed: u64,

    /// New directories compared to the last (i.e. parent) snapshot
    pub dirs_new: u64,

    /// Changed directories compared to the last (i.e. parent) snapshot
    pub dirs_changed: u64,

    /// Unchanged directories compared to the last (i.e. parent) snapshot
    pub dirs_unmodified: u64,

    /// Total processed directories
    pub total_dirs_processed: u64,

    /// Total size of all processed dirs
    pub total_dirsize_processed: u64,

    /// Total number of data blobs added by this snapshot
    pub data_blobs: u64,

    /// Total number of tree blobs added by this snapshot
    pub tree_blobs: u64,

    /// Total uncompressed bytes added by this snapshot
    pub data_added: u64,

    /// Total bytes added to the repository by this snapshot
    pub data_added_packed: u64,

    /// Total uncompressed bytes (new/changed files) added by this snapshot
    pub data_added_files: u64,

    /// Total bytes for new/changed files added to the repository by this snapshot
    pub data_added_files_packed: u64,

    /// Total uncompressed bytes (new/changed directories) added by this snapshot
    pub data_added_trees: u64,

    /// Total bytes (new/changed directories) added to the repository by this snapshot
    pub data_added_trees_packed: u64,

    /// The command used to make this backup
    pub command: String,

    /// Start time of the backup.
    ///
    /// # Note
    ///
    /// This may differ from the snapshot `time`.
    #[serde(with = "crate::repofile::RusticTime")]
    pub backup_start: ZonedDateTime,

    /// The time that the backup has been finished.
    #[serde(with = "crate::repofile::RusticTime")]
    pub backup_end: ZonedDateTime,

    /// Duration of the backup in seconds, from `backup_start` to `backup_end`, measured on
    /// the monotonic clock (not the difference of the two wall-clock times)
    pub backup_duration: f64,

    /// Duration of the archive operation in seconds, parent setup included, up to the end
    /// of the backup (before the snapshot write); monotonic
    pub total_duration: f64,

    /// Number of source files/directories that could not be read during this backup run.
    ///
    /// Serialized only when non-zero so existing restic/rustic snapshots stay unchanged.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub error_count: u64,

    /// Number of parent tree lookups that could not read and decode a live copy.
    /// Includes lookups recovered from a marked pack and repeated lookups of the same ID.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub parent_tree_read_failures: u64,

    /// Number of parent nodes rejected for missing subtrees or unusable file content references.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub parent_nodes_rejected: u64,

    /// Number of distinct referenced trees for which every live read failed and no
    /// replacement was written during this backup.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub unrepaired_trees: u64,
}

/// Tag on a snapshot whose tree still references trees no read of this backup could
/// repair; `SnapshotSummary::unrepaired_trees` holds the count.
pub const UNREPAIRED_TREES_TAG: &str = "hodd-unrepaired-trees";

// serde `skip_serializing_if` always passes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

/// The wall clock as a UTC [`ZonedDateTime`]: the crate's one reading of it for snapshot,
/// summary and pack times. UTC, not the system zone (`ZonedDateTime::now`), so nothing
/// the library computes or stores depends on the host's zone; `RusticTime` serialises in
/// UTC either way.
#[expect(
    clippy::disallowed_methods,
    reason = "the single deliberate wall-clock read for repository times"
)]
pub(crate) fn now_utc() -> ZonedDateTime {
    jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC)
}

impl Default for SnapshotSummary {
    fn default() -> Self {
        // One sample, so start and end agree with the zero durations.
        let now = now_utc();
        Self {
            files_new: Default::default(),
            files_changed: Default::default(),
            files_unmodified: Default::default(),
            total_files_processed: Default::default(),
            total_bytes_processed: Default::default(),
            dirs_new: Default::default(),
            dirs_changed: Default::default(),
            dirs_unmodified: Default::default(),
            total_dirs_processed: Default::default(),
            total_dirsize_processed: Default::default(),
            data_blobs: Default::default(),
            tree_blobs: Default::default(),
            data_added: Default::default(),
            data_added_packed: Default::default(),
            data_added_files: Default::default(),
            data_added_files_packed: Default::default(),
            data_added_trees: Default::default(),
            data_added_trees_packed: Default::default(),
            command: String::default(),
            backup_start: now.clone(),
            backup_end: now,
            backup_duration: Default::default(),
            total_duration: Default::default(),
            error_count: Default::default(),
            parent_tree_read_failures: Default::default(),
            parent_nodes_rejected: Default::default(),
            unrepaired_trees: Default::default(),
        }
    }
}

impl SnapshotSummary {
    /// Records the end of the backup: `end` is the wall-clock end time, `backup` and
    /// `total` are monotonic elapsed times measured by the caller (the archiver, and the
    /// whole archive operation). The durations are never differences of wall-clock
    /// readings, so a clock step during the backup does not distort them.
    pub(crate) fn finalize(
        &mut self,
        end: ZonedDateTime,
        backup: std::time::Duration,
        total: std::time::Duration,
    ) {
        self.backup_duration = backup.as_secs_f64();
        self.total_duration = total.as_secs_f64();
        self.backup_end = end;
    }
}

/// Options for deleting snapshots.
#[derive(Serialize, Default, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum DeleteOption {
    /// No delete option set.
    #[default]
    NotSet,
    /// This snapshot should be never deleted (remove-protection).
    Never,
    /// Remove this snapshot after the given timestamp, but prevent removing it before.
    After(ZonedDateTime),
}

impl DeleteOption {
    /// Returns whether the delete option is set to `NotSet`.
    const fn is_not_set(&self) -> bool {
        matches!(self, Self::NotSet)
    }
}

impl_repofile!(SnapshotId, FileType::Snapshot, SnapshotFile);

#[derive(Debug, Clone, Serialize, Deserialize)]
/// A [`SnapshotFile`] is the repository representation of the snapshot metadata saved in a repository.
///
/// It is usually saved in the repository under `snapshot/<ID>`
///
/// # Note
///
/// [`SnapshotFile`] implements [`Eq`], [`PartialEq`], [`Ord`], [`PartialOrd`] by comparing only the `time` field.
/// If you need another ordering, you have to implement that yourself.
pub struct SnapshotFile {
    /// Timestamp of this snapshot
    #[serde(with = "crate::repofile::RusticTime")]
    pub time: ZonedDateTime,

    /// Program identifier and its version that have been used to create this snapshot.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub program_version: String,

    /// The Id of the first parent snapshot that this snapshot has been based on
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<SnapshotId>,

    /// The Ids of all parent snapshots that this snapshot has been based on
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<SnapshotId>,

    /// The tree blob id where the contents of this snapshot are stored
    pub tree: TreeId,

    /// Label for the snapshot
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,

    /// The list of paths contained in this snapshot
    pub paths: StringList,

    /// The hostname of the device on which the snapshot has been created
    #[serde(default)]
    pub hostname: String,

    /// The username that started the backup run
    #[serde(default)]
    pub username: String,

    /// The uid of the username that started the backup run
    #[serde(default)]
    pub uid: u32,

    /// The gid of the username that started the backup run
    #[serde(default)]
    pub gid: u32,

    /// A list of tags for this snapshot
    #[serde(default)]
    pub tags: StringList,

    /// The original Id of this snapshot. This is stored when the snapshot is modified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<SnapshotId>,

    /// Options for deletion of the snapshot
    #[serde(default, skip_serializing_if = "DeleteOption::is_not_set")]
    pub delete: DeleteOption,

    /// Summary information about the backup run
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<SnapshotSummary>,

    /// A description of what is contained in this snapshot
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// The snapshot Id (not stored within the JSON)
    #[serde(default, skip_serializing_if = "Id::is_null")]
    pub id: SnapshotId,
}

impl Default for SnapshotFile {
    fn default() -> Self {
        Self {
            time: now_utc(),
            program_version: String::new(),
            parent: Option::default(),
            parents: Vec::default(),
            tree: TreeId::default(),
            label: String::default(),
            paths: StringList::default(),
            hostname: String::default(),
            username: String::default(),
            uid: Default::default(),
            gid: Default::default(),
            tags: StringList::default(),
            original: Option::default(),
            delete: DeleteOption::default(),
            summary: Option::default(),
            description: Option::default(),
            id: SnapshotId::default(),
        }
    }
}

impl SnapshotFile {
    /// Create a [`SnapshotFile`] from [`SnapshotOptions`].
    ///
    /// # Arguments
    ///
    /// * `opts` - The [`SnapshotOptions`] to use
    ///
    /// # Errors
    ///
    /// * If the delete time is not in the range of `Local::now()`
    ///
    /// # Note
    ///
    /// This is the preferred way to create a new [`SnapshotFile`] to be used within [`crate::Repository::archive`].
    pub fn from_options(opts: &SnapshotOptions) -> RusticResult<Self> {
        // No ambient defaults: the caller names the host and the command. Unset stays
        // empty rather than reading the machine's name or this process's argv.
        let hostname = opts.host.clone().unwrap_or_default();

        let time = opts.time.clone().unwrap_or_else(now_utc);

        let delete = match (opts.delete_never, opts.delete_after) {
            (true, _) => DeleteOption::Never,
            (_, Some(duration)) => DeleteOption::After(time.saturating_add(duration)),
            (false, None) => DeleteOption::NotSet,
        };

        let command = opts.command.clone().unwrap_or_default();

        // The description is taken as given: the library reads no file for it.
        let mut snap = Self {
            time,
            hostname,
            label: opts.label.clone().unwrap_or_default(),
            delete,
            summary: Some(SnapshotSummary {
                command,
                ..Default::default()
            }),
            description: opts.description.clone(),
            ..Default::default()
        };

        _ = snap.set_tags(opts.tags.clone());

        Ok(snap)
    }

    /// Create a [`SnapshotFile`] from a given [`Id`] and [`RepoFile`].
    ///
    /// # Arguments
    ///
    /// * `tuple` - A tuple of the [`Id`] and the [`RepoFile`] to use
    fn set_id(tuple: (SnapshotId, Self)) -> Self {
        let (id, mut snap) = tuple;
        snap.id = id;
        _ = snap.original.get_or_insert(id);
        snap
    }

    /// Get a [`SnapshotFile`] from the backend
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to use
    /// * `id` - The id of the snapshot
    pub(crate) fn from_backend<B: DecryptReadBackend>(
        be: &B,
        id: &SnapshotId,
    ) -> RusticResult<Self> {
        Ok(Self::set_id((*id, be.get_file_at_most(id, u32::MAX)?)))
    }

    /// Reads every snapshot file in the repository. See [`SnapshotListing`].
    ///
    /// # Errors
    ///
    /// * If the snapshot files could not be listed.
    /// * If a snapshot file could not be read (as opposed to found bad or refused for its
    ///   size). Reads
    ///   not yet started are then skipped.
    pub(crate) fn list_all<B: DecryptReadBackend>(
        be: &B,
        p: &Progress,
    ) -> RusticResult<SnapshotListing> {
        // Each read is bounded by its listed size, as in `stream_all`.
        let ids = be.list_with_size(FileType::Snapshot)?;
        p.set_length(ids.len() as u64);
        // Synchronous, so every listed id has an outcome (a panic in a read propagates).
        // Its own workers rather than a shared pool, so a paused stream elsewhere cannot
        // hold the threads this needs (see `METADATA_READS`).
        let workers = METADATA_READS.min(ids.len()).max(1);
        let mut slots: Vec<Option<ListedFile<SnapshotId, Self>>> = Vec::new();
        slots.resize_with(ids.len(), || None);
        // The queue and the first read failure share a lock: no read is claimed after
        // the failure is recorded, while reads claimed before it finish.
        let work = Mutex::new((ids.into_iter().enumerate(), None::<Box<RusticError>>));
        let worker = || {
            let mut done = Vec::new();
            loop {
                let next = {
                    let mut work = work.lock().unwrap_or_else(PoisonError::into_inner);
                    if work.1.is_some() {
                        break;
                    }
                    work.0.next()
                };
                let Some((pos, (id, size))) = next else { break };
                let id = SnapshotId::from(id);
                let res = be.read_listed::<Self>(id, size);
                p.inc(1);
                match res {
                    Ok(file) => done.push((pos, file)),
                    Err(err) => {
                        let err = RusticError::with_source(
                            ErrorKind::Backend,
                            "Could not read snapshot file {id}.",
                            err,
                        )
                        .attach_context("id", id.to_hex().as_str());
                        _ = work
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .1
                            .get_or_insert(err);
                        break;
                    }
                }
            }
            done
        };
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers).map(|_| s.spawn(worker)).collect();
            for handle in handles {
                let done = handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                for (pos, file) in done {
                    slots[pos] = Some(file);
                }
            }
        });
        if let Some(err) = work.into_inner().unwrap_or_else(PoisonError::into_inner).1 {
            return Err(err);
        }
        let mut listing = SnapshotListing::default();
        // in listing order, as each slot was filled by its own id
        for file in slots.into_iter().flatten() {
            match file {
                ListedFile::Read(id, snap) => listing.snapshots.push(Self::set_id((id, snap))),
                ListedFile::Unreadable(id, err) => listing.unreadable.push((id, err)),
            }
        }
        Ok(listing)
    }

    /// Add tag lists to snapshot.
    ///
    /// # Arguments
    ///
    /// * `tag_lists` - The tag lists to add
    ///
    /// # Returns
    ///
    /// Returns whether snapshot was changed.
    pub fn add_tags(&mut self, tag_lists: Vec<StringList>) -> bool {
        let old_tags = self.tags.clone();
        self.tags.add_all(tag_lists);

        old_tags != self.tags
    }

    /// Set tag lists to snapshot.
    ///
    /// # Arguments
    ///
    /// * `tag_lists` - The tag lists to set
    ///
    /// # Returns
    ///
    /// Returns whether snapshot was changed.
    pub fn set_tags(&mut self, tag_lists: Vec<StringList>) -> bool {
        let old_tags = std::mem::take(&mut self.tags);
        self.tags.add_all(tag_lists);

        old_tags != self.tags
    }

    /// Remove tag lists from snapshot.
    ///
    /// # Arguments
    ///
    /// * `tag_lists` - The tag lists to remove
    ///
    /// # Returns
    ///
    /// Returns whether snapshot was changed.
    pub fn remove_tags(&mut self, tag_lists: &[StringList]) -> bool {
        let old_tags = self.tags.clone();
        self.tags.remove_all(tag_lists);

        old_tags != self.tags
    }

    /// Returns whether a snapshot must be deleted now
    ///
    /// # Arguments
    ///
    /// * `now` - The current time
    #[must_use]
    pub fn must_delete(&self, now: &ZonedDateTime) -> bool {
        matches!(&self.delete, DeleteOption::After(time) if time < now)
    }

    /// Returns whether a snapshot must be kept now
    ///
    /// # Arguments
    ///
    /// * `now` - The current time
    #[must_use]
    pub fn must_keep(&self, now: &ZonedDateTime) -> bool {
        match &self.delete {
            DeleteOption::Never => true,
            DeleteOption::After(time) if time >= now => true,
            _ => false,
        }
    }

    /// Convenience method to get parent snapshots which are stored in the `parent` or `parents` field.
    #[must_use]
    pub fn get_parents(&self) -> &[SnapshotId] {
        if self.parents.is_empty() {
            self.parent.as_slice()
        } else {
            &self.parents
        }
    }
}

impl PartialEq<Self> for SnapshotFile {
    fn eq(&self, other: &Self) -> bool {
        self.time.eq(&other.time)
    }
}

impl Eq for SnapshotFile {}

impl PartialOrd for SnapshotFile {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SnapshotFile {
    fn cmp(&self, other: &Self) -> Ordering {
        self.time.cmp(&other.time)
    }
}

/// `StringList` is a rustic-internal list of Strings. It is used within [`SnapshotFile`]
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
pub struct StringList(pub(crate) BTreeSet<String>);

impl FromStr for StringList {
    type Err = SnapshotFileErrorKind;
    fn from_str(s: &str) -> SnapshotFileResult<Self> {
        Ok(Self(s.split(',').map(ToString::to_string).collect()))
    }
}

impl Display for StringList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, value) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            f.write_str(value)?;
        }
        Ok(())
    }
}

impl StringList {
    /// Returns whether a [`StringList`] contains a given String.
    ///
    /// # Arguments
    ///
    /// * `s` - The String to check
    #[must_use]
    pub fn contains(&self, s: &str) -> bool {
        self.0.contains(s)
    }

    /// Returns whether a [`StringList`] contains all Strings of another [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `sl` - The [`StringList`] to check
    #[must_use]
    pub fn contains_all(&self, sl: &Self) -> bool {
        sl.0.is_subset(&self.0)
    }

    /// Returns whether a [`StringList`] matches a list of [`StringList`]s,
    /// i.e. whether it contains all Strings of one the given [`StringList`]s.
    ///
    /// # Arguments
    ///
    /// * `sls` - The list of [`StringList`]s to check
    #[must_use]
    pub fn matches(&self, sls: &[Self]) -> bool {
        sls.is_empty() || sls.iter().any(|sl| self.contains_all(sl))
    }

    /// Add a String to a [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `s` - The String to add
    pub fn add(&mut self, s: String) {
        _ = self.0.insert(s);
    }

    /// Add all Strings from another [`StringList`] to this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `sl` - The [`StringList`] to add
    pub fn add_list(&mut self, mut sl: Self) {
        self.0.append(&mut sl.0);
    }

    /// Add all Strings from all given [`StringList`]s to this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `string_lists` - The [`StringList`]s to add
    pub fn add_all(&mut self, string_lists: Vec<Self>) {
        for sl in string_lists {
            self.add_list(sl);
        }
    }

    /// Adds the given Paths as Strings to this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `paths` - The Paths to add
    ///
    /// # Errors
    ///
    /// * If a path is not valid unicode
    pub(crate) fn set_paths<T: AsRef<Path>>(&mut self, paths: &[T]) -> SnapshotFileResult<()> {
        self.0 = paths
            .iter()
            .map(|p| {
                Ok(p.as_ref()
                    .to_str()
                    .ok_or_else(|| SnapshotFileErrorKind::NonUnicodePath(p.as_ref().to_path_buf()))?
                    .to_string())
            })
            .collect::<SnapshotFileResult<BTreeSet<_>>>()?;
        Ok(())
    }

    /// Remove all Strings from all given [`StringList`]s from this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `string_lists` - The [`StringList`]s to remove
    pub fn remove_all(&mut self, string_lists: &[Self]) {
        for sl in string_lists {
            self.0 = &self.0 - &sl.0;
        }
    }

    /// Format this [`StringList`] using newlines
    #[must_use]
    pub fn formatln(&self) -> String {
        self.0
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Turn this [`StringList`] into an Iterator
    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter()
    }
}

impl<'str> IntoIterator for &'str StringList {
    type Item = &'str String;
    type IntoIter = std::collections::btree_set::Iter<'str, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use super::*;
    use crate::{
        backend::{
            decrypt::DecryptBackend,
            scripted::{Call, Reply, ScriptedBackend},
        },
        crypto::{CryptoKey, aespoly1305::Key, hasher::hash},
        progress::NoProgress,
    };
    use anyhow::{Context as _, Result};
    use bytes::Bytes;
    use jiff::{Timestamp, tz::TimeZone};

    #[test]
    fn summary_durations_come_from_the_measured_elapsed_times() {
        // The wall-clock end lies before the start (a backward clock step): the
        // durations are the monotonic ones handed in, never the wall difference.
        let mut summary = SnapshotSummary {
            backup_start: "2026-12-12T10:00:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .to_zoned_datetime(TimeZone::UTC),
            ..SnapshotSummary::default()
        };
        let end = "2026-12-12T09:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC);
        summary.finalize(
            end.clone(),
            std::time::Duration::from_millis(1_500),
            std::time::Duration::from_secs(4),
        );
        assert_eq!(summary.backup_end, end);
        assert!((summary.backup_duration - 1.5).abs() < f64::EPSILON);
        assert!((summary.total_duration - 4.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_set_tags() -> Result<()> {
        let cases = [
            ("abc", vec!["abc".to_string()]),
            ("abc,def", vec!["abc".to_string(), "def".to_string()]),
            ("abc,abc", vec!["abc".to_string()]),
        ];
        for (tag, expected) in cases {
            let mut snap = SnapshotFile::from_options(&SnapshotOptions::default())?;
            let tags = StringList::from_str(tag).with_context(|| format!("tags {tag:?}"))?;
            let expected = StringList(expected.into_iter().collect());
            assert!(snap.set_tags(vec![tags]), "{tag:?}");
            assert_eq!(snap.tags, expected, "{tag:?}");
        }
        Ok(())
    }

    #[test]
    fn test_add_tags() -> Result<()> {
        let tags = vec![StringList::from_str("abc")?];
        let mut snap = SnapshotFile::from_options(&SnapshotOptions {
            tags,
            ..SnapshotOptions::default()
        })?;
        let tags = StringList::from_str("def,abc")?;
        assert!(snap.add_tags(vec![tags]));
        let expected = StringList::from_str("abc,def")?;
        assert_eq!(snap.tags, expected);
        Ok(())
    }

    /// Encrypts one snapshot file per time and stores it under the hash of its encrypted
    /// bytes, as a repository does; returns the files and their ids in input order.
    fn fake_snapshot_files_with_time(
        times: Vec<ZonedDateTime>,
        key: &Key,
    ) -> (HashMap<Id, Bytes>, Vec<Id>) {
        let mut res = HashMap::new();
        let mut ids = Vec::new();
        for time in times {
            let snapshot_file = SnapshotFile {
                time,
                ..Default::default()
            };
            let encrypted = Bytes::from(
                key.encrypt_data(serde_json::to_string(&snapshot_file).unwrap().as_bytes())
                    .unwrap(),
            );
            let id = hash(&encrypted);
            let _ = res.insert(id, encrypted);
            ids.push(id);
        }
        (res, ids)
    }

    /// A backend holding `files` (listed in map order, at their length or at one byte
    /// less for `understated`); reading `unreachable` fails.
    fn listing_backend(
        key: Key,
        files: HashMap<Id, Bytes>,
        unreachable: Option<Id>,
        understated: Option<Id>,
    ) -> DecryptBackend<Key> {
        #[allow(clippy::cast_possible_truncation)] // test files are small
        let ids: Vec<_> = files
            .iter()
            .map(|(id, data)| {
                let len = data.len() as u32;
                (
                    *id,
                    if Some(*id) == understated {
                        len - 1
                    } else {
                        len
                    },
                )
            })
            .collect();
        let back = ScriptedBackend::new(move |call| match call {
            Call::List(FileType::Snapshot) => Ok(Reply::List(ids.clone())),
            Call::Read(FileType::Snapshot, id, _) if Some(*id) == unreachable => {
                Err(RusticError::new(ErrorKind::Backend, "unreachable"))
            }
            Call::Read(FileType::Snapshot, id, limit) => {
                crate::check_at_most(FileType::Snapshot, id, files[id].len() as u64, *limit)?;
                Ok(Reply::Bytes(files[id].clone()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        });
        DecryptBackend::with_write_settings(Arc::new(back), key, None, false)
    }

    #[test]
    fn list_all_reports_bad_files_and_keeps_the_rest() -> Result<()> {
        let key = Key::new()?;
        let time = Timestamp::from_second(1_752_483_600)
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC);
        let (mut files, ids) = fake_snapshot_files_with_time(vec![time.clone(), time], &key);
        // Stored under a name its bytes do not hash to.
        let misplaced = Id::random()?;
        let _ = files.insert(misplaced, files[&ids[1]].clone());
        // Hashes to its name, but is not an encrypted file.
        let garbage = Bytes::from_static(&[0; 64]);
        let undecodable = hash(&garbage);
        let _ = files.insert(undecodable, garbage);
        // Decrypts, but is not a snapshot.
        let not_json = Bytes::from(key.encrypt_data(b"{\"x\": ").unwrap());
        let unparsable = hash(&not_json);
        let _ = files.insert(unparsable, not_json);
        // A readable snapshot the listing says is shorter than it is.
        let understated = Id::random()?;
        let _ = files.insert(understated, files[&ids[0]].clone());

        let be = listing_backend(key, files, None, Some(understated));
        let listing = SnapshotFile::list_all(&be, &Progress::new(NoProgress)).unwrap();

        let mut read: Vec<_> = listing.snapshots.iter().map(|s| *s.id).collect();
        read.sort();
        let mut expected = ids;
        expected.sort();
        assert_eq!(read, expected);
        assert!(!listing.is_complete());
        let mut bad: Vec<_> = listing.unreadable.iter().map(|(id, _)| **id).collect();
        bad.sort();
        let mut expected = vec![misplaced, undecodable, unparsable, understated];
        expected.sort();
        assert_eq!(bad, expected);
        for (id, err) in &listing.unreadable {
            let code = if **id == misplaced {
                crate::backend::FILE_ID_MISMATCH
            } else if **id == understated {
                crate::backend::FILE_TOO_LARGE
            } else {
                crate::backend::FILE_UNDECODABLE
            };
            assert!(err.is_code(code), "{err}");
        }
        let (_, err) = listing
            .unreadable
            .iter()
            .find(|(id, _)| **id == unparsable)
            .unwrap();
        assert!(
            err.display_log().contains(unparsable.to_hex().as_str()),
            "{}",
            err.display_log()
        );
        Ok(())
    }

    #[test]
    fn list_all_fails_when_a_file_cannot_be_read() -> Result<()> {
        let key = Key::new()?;
        let time = Timestamp::from_second(1_752_483_600)
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC);
        let (files, ids) = fake_snapshot_files_with_time(vec![time.clone(), time], &key);
        let be = listing_backend(key, files, Some(ids[0]), None);
        assert!(SnapshotFile::list_all(&be, &Progress::new(NoProgress)).is_err());
        Ok(())
    }

    #[test]
    fn option_tags_are_comma_separated_strings() {
        let json = r#"{"tags":["a,b","c"]}"#;
        let opts: SnapshotOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.tags.len(), 2);
        let value = serde_json::to_value(&opts).unwrap();
        assert_eq!(value["tags"], serde_json::json!(["a,b", "c"]));
    }

    #[test]
    fn diagnostic_counts_omitted_from_json_when_zero() {
        let summary = SnapshotSummary::default();
        let json = serde_json::to_value(&summary).unwrap();
        assert!(json.get("error_count").is_none());
        assert!(json.get("parent_tree_read_failures").is_none());
        assert!(json.get("parent_nodes_rejected").is_none());

        let decoded: SnapshotSummary = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.parent_tree_read_failures, 0);
        assert_eq!(decoded.parent_nodes_rejected, 0);
    }

    #[test]
    fn diagnostic_counts_serialized_when_nonzero() {
        let summary = SnapshotSummary {
            error_count: 3,
            parent_tree_read_failures: 2,
            parent_nodes_rejected: 1,
            ..Default::default()
        };
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["error_count"], 3);
        assert_eq!(json["parent_tree_read_failures"], 2);
        assert_eq!(json["parent_nodes_rejected"], 1);

        let decoded: SnapshotSummary = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.error_count, 3);
        assert_eq!(decoded.parent_tree_read_failures, 2);
        assert_eq!(decoded.parent_nodes_rejected, 1);
    }
}
