use std::{
    collections::BTreeSet,
    fmt::{self, Display},
    path::{Path, PathBuf},
    str::FromStr,
};

use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};

use crate::{
    Id,
    backend::{
        FileType,
        decrypt::{DecryptReadBackend, ListedFile},
    },
    blob::tree::TreeId,
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{RepoFile, impl_repofile},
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

const MAX_UNREADABLE_SAMPLES: usize = 20;

/// Every readable snapshot file in a repository, with sampled read diagnostics.
///
/// A file whose bytes are bad (they do not hash to the id, or cannot be decrypted,
/// decompressed or parsed) or that is refused for its size (longer than its listed size
/// or the snapshot stored-size ceiling, possibly before any byte was read) is counted as
/// unreadable instead of failing the listing, so one such file does not hide the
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
    /// Sample of files found bad or refused for their size, with the reason.
    pub unreadable: Vec<(SnapshotId, Box<RusticError>)>,
    /// Additional unreadable files beyond the sample.
    pub omitted_unreadable: usize,
}

impl SnapshotListing {
    /// Whether every snapshot file the backend listed was read, so a snapshot not in
    /// `snapshots` was not in the repository when it was listed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unreadable.is_empty() && self.omitted_unreadable == 0
    }
}

/// Options for creating a new [`SnapshotFile`] structure for a new backup snapshot.
///
/// This struct derives [`serde::Deserialize`] allowing to use it in config files.
///
/// # Note
///
/// The preferred way is to use [`SnapshotFile::from_options`] to create a `SnapshotFile` for a new backup.
#[derive(Deserialize, Serialize, Clone, Default, Debug)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[non_exhaustive]
pub struct SnapshotOptions {
    /// Tags to add to snapshot (can be specified multiple times)
    #[serde(with = "tag_lists")]
    tags: Vec<StringList>,

    /// The snapshot's host name; empty when unset (never read from the machine)
    host: Option<String>,

    /// The summary's backup command; empty when unset (never read from argv)
    command: Option<String>,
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
    pub(crate) dirs_changed: u64,

    /// Unchanged directories compared to the last (i.e. parent) snapshot
    pub(crate) dirs_unmodified: u64,

    /// Total processed directories
    pub(crate) total_dirs_processed: u64,

    /// Total size of all processed dirs
    pub(crate) total_dirsize_processed: u64,

    /// Total number of data blobs added by this snapshot
    pub(crate) data_blobs: u64,

    /// Total number of tree blobs added by this snapshot
    pub(crate) tree_blobs: u64,

    /// Total uncompressed bytes added by this snapshot
    pub data_added: u64,

    /// Total bytes added to the repository by this snapshot
    pub data_added_packed: u64,

    /// Total uncompressed bytes (new/changed files) added by this snapshot
    pub(crate) data_added_files: u64,

    /// Total bytes for new/changed files added to the repository by this snapshot
    pub(crate) data_added_files_packed: u64,

    /// Total uncompressed bytes (new/changed directories) added by this snapshot
    pub(crate) data_added_trees: u64,

    /// Total bytes (new/changed directories) added to the repository by this snapshot
    pub(crate) data_added_trees_packed: u64,

    /// The command used to make this backup
    pub(crate) command: String,

    /// Start time of the backup.
    ///
    /// # Note
    ///
    /// This may differ from the snapshot `time`.
    #[serde(with = "crate::repofile::RusticTime")]
    pub(crate) backup_start: ZonedDateTime,

    /// The time that the backup has been finished.
    #[serde(with = "crate::repofile::RusticTime")]
    pub(crate) backup_end: ZonedDateTime,

    /// Duration of the backup in seconds, from `backup_start` to `backup_end`, measured on
    /// the monotonic clock (not the difference of the two wall-clock times)
    pub(crate) backup_duration: f64,

    /// Duration of the archive operation in seconds, parent setup included, up to the end
    /// of the backup (before the snapshot write); monotonic
    pub(crate) total_duration: f64,

    /// Number of source files/directories that could not be read during this backup run.
    ///
    /// Serialized only when non-zero so existing restic/rustic snapshots stay unchanged.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub error_count: u64,

    /// Number of parent tree lookups that could not read and decode a live copy.
    /// Includes lookups recovered from a marked pack and repeated lookups of the same ID.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub parent_tree_read_failures: u64,

    /// Parent nodes rejected for damaged, duplicate or unknown entries, missing subtrees,
    /// missing content references or content lengths inconsistent with the file size.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub parent_nodes_rejected: u64,

    /// Number of distinct referenced trees for which every live read failed and no
    /// replacement was written during this backup.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub unrepaired_trees: u64,

    /// Number of files the caller expected in the snapshot
    /// ([`BackupOptions::expected_files`](crate::BackupOptions::expected_files)).
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub expected_files: u64,

    /// Number of expected files that the snapshot's tree does not hold as a regular file of
    /// the expected size.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub expected_files_missing: u64,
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
            expected_files: Default::default(),
            expected_files_missing: Default::default(),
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
pub(crate) enum DeleteOption {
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
/// [`SnapshotFile`] deliberately has no equality and no order. Clients choose `time`, and two
/// snapshots can share one, so only `id` tells whether two values are the same snapshot. Code
/// that sorts names its key, with the id last where ties matter.
///
/// Use this type to create snapshots. Editing an existing snapshot or tree needs
/// the original JSON to preserve unknown fields. For example, reading a restic
/// snapshot into this type drops its `excludes`.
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
    pub(crate) parents: Vec<SnapshotId>,

    /// The root tree id. It identifies the recorded entries, with no claim that
    /// every child of the source was included.
    pub tree: TreeId,

    /// Label for the snapshot
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) label: String,

    /// The list of paths contained in this snapshot.
    ///
    /// In a snapshot hodd wrote they also give the source platform, and with it which bytes a
    /// name can hold: every path starts with a drive on Windows and with `/` elsewhere, and
    /// there is at least one. No field of its own records that, because restic drops snapshot
    /// fields it does not know when it rewrites, tags or copies a snapshot, and keeps these.
    /// Which Windows directories were case-sensitive is not recorded anywhere.
    pub paths: StringList,

    /// The hostname of the device on which the snapshot has been created
    #[serde(default)]
    pub hostname: String,

    /// The username that started the backup run.
    ///
    /// Hodd's own snapshots leave this and the two ids empty on purpose, see
    /// [`Self::from_options`].
    #[serde(default)]
    pub(crate) username: String,

    /// The uid of the username that started the backup run
    #[serde(default)]
    pub(crate) uid: u32,

    /// The gid of the username that started the backup run
    #[serde(default)]
    pub(crate) gid: u32,

    /// A list of tags for this snapshot
    #[serde(default)]
    pub tags: StringList,

    /// The snapshot this one was rewritten from. An archive never writes it; restic's
    /// `rewrite`, `repair snapshots`, `tag` and `copy` always leave it set. Those
    /// commands also drop the summary fields restic does not know (`error_count`,
    /// `unrepaired_trees` and the counts of expected files), and some of them drop content,
    /// so a zero count in a snapshot with this field says nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<SnapshotId>,

    /// Options for deletion of the snapshot
    #[serde(default, skip_serializing_if = "DeleteOption::is_not_set")]
    pub(crate) delete: DeleteOption,

    /// Summary information about the backup run
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<SnapshotSummary>,

    /// A description of what is contained in this snapshot
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,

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
        // Restic also records the user that ran the backup. Hodd does not: it runs as a
        // service account, restic groups and selects by host, paths and tags, and it
        // reads the empty values as absent ones. They are written all the same, since
        // `hodd snapshots --json` prints this type and scripts may expect the fields.
        let hostname = opts.host.clone().unwrap_or_default();

        let command = opts.command.clone().unwrap_or_default();

        let mut snap = Self {
            time: now_utc(),
            hostname,
            summary: Some(SnapshotSummary {
                command,
                ..Default::default()
            }),
            ..Default::default()
        };

        _ = snap.set_tags(opts.tags.clone());

        Ok(snap)
    }

    /// Create a [`SnapshotFile`] from a given [`Id`] and [`RepoFile`]. `original` stays as
    /// stored: absent means the file is as its archive wrote it.
    ///
    /// # Arguments
    ///
    /// * `tuple` - A tuple of the [`Id`] and the [`RepoFile`] to use
    fn set_id(tuple: (SnapshotId, Self)) -> Self {
        let (id, mut snap) = tuple;
        snap.id = id;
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
    /// * If a snapshot file could not be read. The reader stops claiming more files
    ///   when the listing receives the failure.
    pub(crate) fn list_all<B: DecryptReadBackend>(be: &B) -> RusticResult<SnapshotListing> {
        // Retain all readable snapshots because reconciliation and the sorted CLI listing need them.
        let mut listing = SnapshotListing::default();
        for file in be.stream_all::<Self>()? {
            match file? {
                ListedFile::Read(id, snap) => listing.snapshots.push(Self::set_id((id, snap))),
                ListedFile::Unreadable(id, err) => {
                    if listing.unreadable.len() < MAX_UNREADABLE_SAMPLES {
                        listing.unreadable.push((id, err));
                    } else {
                        listing.omitted_unreadable += 1;
                    }
                }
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
    #[cfg(test)]
    fn add_tags(&mut self, tag_lists: Vec<StringList>) -> bool {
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
    fn set_tags(&mut self, tag_lists: Vec<StringList>) -> bool {
        let old_tags = std::mem::take(&mut self.tags);
        self.tags.add_all(tag_lists);

        old_tags != self.tags
    }
}

/// A sorted set of strings used by [`SnapshotFile`].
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

    /// Add all Strings from another [`StringList`] to this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `sl` - The [`StringList`] to add
    pub(crate) fn add_list(&mut self, mut sl: Self) {
        self.0.append(&mut sl.0);
    }

    /// Add all Strings from all given [`StringList`]s to this [`StringList`].
    ///
    /// # Arguments
    ///
    /// * `string_lists` - The [`StringList`]s to add
    pub(crate) fn add_all(&mut self, string_lists: Vec<Self>) {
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
        let listing = SnapshotFile::list_all(&be).unwrap();

        // Loading must not mark an untouched snapshot as a rewritten one.
        assert!(listing.snapshots.iter().all(|s| s.original.is_none()));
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
    fn list_all_counts_unreadable_files_beyond_the_sample() -> Result<()> {
        let key = Key::new()?;
        let files = (0..MAX_UNREADABLE_SAMPLES + 3)
            .map(|i| {
                let bytes = Bytes::copy_from_slice(&i.to_le_bytes());
                (hash(&bytes), bytes)
            })
            .collect();
        let be = listing_backend(key, files, None, None);
        let listing = SnapshotFile::list_all(&be)?;
        assert!(!listing.is_complete());
        assert_eq!(listing.unreadable.len(), MAX_UNREADABLE_SAMPLES);
        assert_eq!(listing.omitted_unreadable, 3);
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
        assert!(SnapshotFile::list_all(&be).is_err());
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
        assert!(json.get("unrepaired_trees").is_none());
        assert!(json.get("expected_files").is_none());
        assert!(json.get("expected_files_missing").is_none());

        let decoded: SnapshotSummary = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.parent_tree_read_failures, 0);
        assert_eq!(decoded.parent_nodes_rejected, 0);
        assert_eq!(decoded.unrepaired_trees, 0);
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
