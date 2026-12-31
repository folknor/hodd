//! The run journal `runs.jsonl`: appended, one JSON
//! line per state change; the last line for a run id wins. This, not `status.json`, is
//! the record of unresolved runs. A run compacts it before its backup ([`Journal::compact`]).
//!
//! A journal serves one repository. On the first open, a durable rewrite puts a
//! binding record (`{"repository":"<id>"}`) first, before reconciliation or worker start, and
//! every later run refuses a repository with another id. The binding lives in the
//! journal itself so the two are lost or restored together: a journal without a
//! binding holds only runs that never got past the repository open.
//!
//! Format. The lines described here are format 1, and a file in it names no version, since
//! builds from before this rule cannot read a journal whose binding does. A line with a
//! top-level `version` marks any other format, and [`Journal::latest`] refuses the whole
//! file with [`UnsupportedFormat`] before the run writes anything. An optional entry field
//! that an older build may ignore and lose needs no new format. A later line that build
//! appends for the run supersedes the field, and its compaction removes it from the file.
//! It does not carry the field along, since it may change what the field was about without
//! knowing it. A new state or quality, or a changed meaning, does need a new format: an
//! older build cannot read a line with a state or quality it does not know, goes by the
//! last line of the run that it can read, if any, and drops the unreadable one when it
//! compacts. The binding of such a format must carry `version`,
//! be the only binding, and fail to decode as a format 1 binding or entry, and no other
//! line may decode as a format 1 binding: the builds from before this rule then refuse to
//! bind the journal, though only after appending their own `started` line.

use crate::status::limits::{MESSAGE_BYTES, WARNING_SAMPLE, bounded};

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hodd_repo::durable::{ReplaceError, TempFile, remove_leftovers};
use hodd_repo::jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::lock::RunLock;
use crate::status::Commit;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// Written before anything else; a hard kill leaves it. A power loss before the
    /// run's binding step can still erase it with a newly created journal (see
    /// `Journal::append_line`).
    #[serde(rename = "started")]
    Started,
    /// The outcome of an attempt, which can still need reconciliation.
    #[serde(untagged)]
    Settled(Commit),
}

#[allow(non_upper_case_globals, reason = "outcome aliases for journal callers")]
impl State {
    pub const Committed: Self = Self::Settled(Commit::Committed);
    pub const Not: Self = Self::Settled(Commit::Not);
    pub const Unknown: Self = Self::Settled(Commit::Unknown);
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Started => f.write_str("started"),
            Self::Settled(commit) => std::fmt::Display::fmt(commit, f),
        }
    }
}

crate::status::display_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Quality {
        Complete => "complete",
        Partial => "partial",
    }
}

impl Quality {
    /// Operator-facing label for the run quality, including runs without one.
    pub(crate) fn label(quality: Option<Self>) -> &'static str {
        quality.map_or("-", Self::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub run_id: String,
    pub state: State,
    pub time: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<Quality>,
    /// Set when a later run looked this one up in the repository. On a run that is still
    /// `started`, `unknown`, or committed without a quality, it means that the lookup could
    /// not settle it and that a newer backup was committed: the run is closed as it
    /// is ([`Entry::closed`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconciled: bool,
    /// The last complete listing that looked did not hold this run's snapshot. For a good run
    /// see [`presence_changes`]: it is not `last_success`. A committed run without a quality
    /// can then never get one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_missing: bool,
    /// The run locked the repository, and nothing shows that the lock was still there after its
    /// last write. Until the run has confirmed that, a prune may have deleted data its snapshot
    /// needs, so whoever looks the run up later finds it partial at most. Lines of builds that
    /// took no lock lack this, and are judged by the snapshot alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unproven: bool,
}

impl Entry {
    #[expect(
        clippy::disallowed_methods,
        reason = "an entry records when it was written; `at` takes the time explicitly"
    )]
    pub fn new(run_id: &str, state: State) -> Self {
        Self::at(run_id, state, Timestamp::now())
    }

    pub fn at(run_id: &str, state: State, time: Timestamp) -> Self {
        Self {
            run_id: run_id.to_string(),
            state,
            time,
            snapshot_id: None,
            quality: None,
            reconciled: false,
            snapshot_missing: false,
            unproven: false,
        }
    }

    /// Whether a later run has to look this one up in the repository: it may have committed,
    /// or it did but ended before anything showed whether the backup was complete.
    ///
    /// Builds from before [`Self::closed`] judge `started` and `unknown` by the state alone,
    /// so they take up a closed run again under their own rules.
    pub fn is_unresolved(&self) -> bool {
        !self.reconciled
            && match self.state {
                State::Started | State::Unknown => true,
                State::Committed => self.quality.is_none(),
                State::Not => false,
            }
    }

    /// This unresolved run, closed without a verdict. What the repository holds can leave a
    /// run undecided for good: only copies that restic rewrote, a renamed host, a snapshot
    /// file that stays unreadable. Its state is kept, so nothing is claimed about it.
    pub fn closed(&self) -> Self {
        Self {
            reconciled: true,
            ..self.clone()
        }
    }

    pub fn is_good(&self) -> bool {
        self.state == State::Committed && self.quality == Some(Quality::Complete)
    }

    fn is_listed(&self, listed: &BTreeSet<String>) -> bool {
        self.snapshot_id
            .as_ref()
            .is_some_and(|id| listed.contains(id))
    }
}

/// The runs without a final verdict that the next listing looks up again although they are
/// not unresolved: the newest [`RECHECKED_RUNS`] that an earlier listing showed as not
/// committed, and as many of the [closed](Entry::closed) ones, in journal order.
///
/// `not` then only says what that listing held. The snapshot's upload can outlive the
/// run that sent it, while the server finishes a body it has received or the kernel resends
/// one after a network outage, and so appear after the listing. A `not` that is not
/// `reconciled` is proof that the run published nothing. A closed run gets its verdict if
/// what stood in its way is gone.
pub fn rechecked_runs(entries: &[Entry]) -> BTreeSet<&str> {
    let newest = |absent: bool| {
        entries
            .iter()
            .rev()
            .filter(|e| e.reconciled && e.quality.is_none() && !e.snapshot_missing)
            .filter(move |e| (e.state == State::Not) == absent)
            .take(RECHECKED_RUNS)
            .map(|e| e.run_id.as_str())
    };
    newest(true).chain(newest(false)).collect()
}

/// The newest commit that can close older undecided runs. Even a partial
/// backup counts. Its presence is not tracked by [`presence_changes`], so
/// consult the complete listing directly when available.
pub fn last_commit(
    entries: &[Entry],
    listed: Option<&BTreeSet<String>>,
) -> Option<(usize, String)> {
    entries
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, e)| e.state == State::Committed && !e.snapshot_missing)
        .filter(|(_, e)| listed.is_none_or(|ids| e.is_listed(ids)))
        .find_map(|(index, e)| Some((index, e.snapshot_id.clone()?)))
}

/// The newest good run whose snapshot is not known to be gone.
///
/// Newest by journal order, not by [`Entry::time`]. A run appends its `started` line before
/// it can make a snapshot, and the run lock keeps runs apart, so the order is that of the
/// runs. A run reconciled later keeps its place and gets the time of the matched snapshot,
/// which agrees with the order if the run itself stamped it and the clock was steady. After
/// a clock that ran ahead is corrected, the greatest time could keep naming an earlier run
/// although later ones succeeded.
pub fn last_success(entries: &[Entry]) -> Option<&Entry> {
    entries
        .iter()
        .rev()
        .find(|e| e.is_good() && !e.snapshot_missing)
}

/// The entries whose [`Entry::snapshot_missing`] a complete listing corrects, oldest first.
///
/// Only the good runs down to the newest listed one are looked at. A flag behind that one
/// may be out of date, but nothing reads it: that run stops being the last success only
/// through a later complete listing, which then looks further back.
///
/// Append them in this order and stop at the first failure. A journal that holds only the
/// first few then still names the newest run, as before, never an older one that is just
/// as gone.
pub fn presence_changes(entries: &[Entry], listed: &BTreeSet<String>) -> Vec<Entry> {
    let mut changes = Vec::new();
    for e in entries.iter().rev().filter(|e| e.is_good()) {
        let present = e.is_listed(listed);
        if e.snapshot_missing == present {
            changes.push(Entry {
                snapshot_missing: !present,
                ..e.clone()
            });
        }
        if present {
            break;
        }
    }
    changes.reverse();
    changes
}

/// The journal is in a format this build does not know, so it may not be written or
/// interpreted.
#[derive(Debug)]
pub struct UnsupportedFormat {
    path: PathBuf,
    line: usize,
}

impl std::fmt::Display for UnsupportedFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "journal {} names a format version (line {}) that this hodd cannot read; use the hodd that wrote it or a newer one",
            self.path.display(),
            self.line
        )
    }
}

impl std::error::Error for UnsupportedFormat {}

/// Whether a JSON object has a top-level `version`. Its values are skipped rather than
/// decoded, so one this build could not represent (a number out of range, deep nesting)
/// does not pass the line off as damaged.
struct NamesVersion(bool);

impl<'de> Deserialize<'de> for NamesVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys;
        impl<'de> serde::de::Visitor<'de> for Keys {
            type Value = NamesVersion;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<NamesVersion, A::Error> {
                let mut found = false;
                while let Some((key, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    found |= key == "version";
                }
                Ok(NamesVersion(found))
            }
        }
        deserializer.deserialize_map(Keys)
    }
}

/// The repository the journal belongs to; a line of its own, never an [`Entry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    repository: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Binding(Binding),
    Entry(Entry),
}

/// The exclusive borrow keeps the state directory locked and allows one journal
/// handle per lock. Appends need exclusive access to the handle for torn-line repair.
pub struct Journal<'a> {
    path: PathBuf,
    _lock: &'a mut RunLock,
}

#[derive(Default)]
pub struct JournalRead {
    pub entries: Vec<Entry>,
    /// The first [`WARNING_SAMPLE`] unreadable lines, described.
    pub warnings: Vec<String>,
    /// Unreadable lines beyond the sample.
    pub omitted_warnings: usize,
    /// Non-blank lines read, unreadable ones included.
    pub lines: usize,
    /// Distinct repository bindings, in order of appearance. More than one means the
    /// journal was tampered with or merged; nothing in it can be attributed.
    pub repositories: Vec<String>,
}

impl JournalRead {
    /// Whether any line was unreadable, sampled or not.
    pub fn damaged(&self) -> bool {
        !self.warnings.is_empty() || self.omitted_warnings > 0
    }
}

impl<'a> Journal<'a> {
    pub fn new(lock: &'a mut RunLock) -> Self {
        Self {
            path: lock.state().journal(),
            _lock: lock,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&mut self, e: &Entry) -> Result<()> {
        let line = serde_json::to_string(e).with_context(|| {
            format!(
                "serializing run {} for journal {}",
                e.run_id,
                self.path.display()
            )
        })?;
        self.append_line(line, &format!("run {}", e.run_id))
    }

    /// Records that this journal belongs to `repository`. The caller has checked, from a
    /// read under the same lock, that the journal carries no binding yet.
    ///
    /// The binding goes in as the first line (a durable rewrite, once per journal), not
    /// appended: a journal cut short then loses either everything or nothing of its
    /// binding, and never leaves an unbound prefix of a bound journal.
    pub fn bind(&mut self, repository: &str) -> Result<()> {
        let binding = Binding {
            repository: repository.to_string(),
        };
        let mut text = serde_json::to_string(&binding).context("serializing journal binding")?;
        text.push('\n');
        let old = match std::fs::read(&self.path) {
            Ok(old) => old,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading journal {}", self.path.display()));
            }
        };
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice(&old);
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        self.replace(&bytes)
    }

    /// Confirms that the binding a read found is durable before the run relies on it.
    ///
    /// A rewrite of the journal (the bind, or a compaction) can be visible while its
    /// directory sync failed; a crash can still roll it back, restoring an unbound journal
    /// and losing whatever this run appends. So every run that trusts a binding syncs the
    /// state directory first, under the same lock as every writer.
    ///
    /// On Windows there is nothing to do: the journal is only ever replaced by a
    /// write-through rename. The state directory's own entry is made durable by
    /// `lock::acquire` on Unix, and is a provisioning prerequisite on Windows.
    pub fn confirm_binding(&mut self) -> Result<()> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        hodd_repo::durable::sync_dir(dir)
            .with_context(|| format!("syncing the directory of {}", self.path.display()))
    }

    /// Appends one line and syncs the file's data, never the state directory.
    ///
    /// A journal this append creates has a name that a power loss can still erase, and
    /// the first `started` line with it. Every append before the binding step belongs to
    /// a run that has run no worker, VSS or before-snapshot hooks and therefore can have
    /// published nothing a later run reconciles.
    /// Both of those steps make the journal's name durable (a synced rewrite, or a
    /// directory sync after this append) before anything snapshot-capable starts, and
    /// every later append comes after them. An early failure may still run
    /// `always-after` first; a hook that needs a durable record of its run keeps its own.
    fn append_line(&mut self, mut line: String, what: &str) -> Result<()> {
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.path)
            .with_context(|| format!("opening journal {}", self.path.display()))?;
        // After a torn write, start on a fresh line so only the torn entry is lost.
        let len = f
            .metadata()
            .with_context(|| format!("reading metadata for journal {}", self.path.display()))?
            .len();
        if len > 0 {
            use std::io::{Read, Seek, SeekFrom};
            let mut last = [0u8; 1];
            f.seek(SeekFrom::Start(len - 1))
                .and_then(|_| f.read_exact(&mut last))
                .with_context(|| {
                    format!("checking last byte of journal {}", self.path.display())
                })?;
            if last[0] != b'\n' {
                line.insert(0, '\n');
            }
        }
        f.write_all(line.as_bytes())
            .with_context(|| format!("appending {what} to journal {}", self.path.display()))?;
        f.sync_data()
            .with_context(|| format!("syncing journal {}", self.path.display()))?;
        Ok(())
    }

    /// Latest entry per run id, in order of first appearance, and diagnostics for skipped
    /// lines. An I/O failure still fails the read, and so does a line that names a format
    /// version ([`UnsupportedFormat`]), at once: nothing after it can be interpreted, and a
    /// later I/O failure must not hide it.
    pub fn latest(&self) -> Result<JournalRead> {
        let f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(JournalRead::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("opening journal {}", self.path.display()));
            }
        };
        let mut order = Vec::new();
        let mut map: BTreeMap<String, Entry> = BTreeMap::new();
        let mut warnings = Vec::new();
        let mut omitted_warnings = 0;
        let mut unreadable = |n: usize, err: &dyn std::fmt::Display| {
            if warnings.len() < WARNING_SAMPLE {
                warnings.push(bounded(
                    format!(
                        "journal line {} unreadable: {err} ({})",
                        n + 1,
                        self.path.display()
                    ),
                    MESSAGE_BYTES,
                ));
            } else {
                omitted_warnings += 1;
            }
        };
        let mut lines = 0;
        let mut repositories: Vec<String> = Vec::new();
        // Read the whole local journal, which lives in an administrator-provisioned state directory.
        for (n, line) in BufReader::new(f).split(b'\n').enumerate() {
            let line = line.with_context(|| {
                format!("reading line {} of journal {}", n + 1, self.path.display())
            })?;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            lines += 1;
            let text = match std::str::from_utf8(&line) {
                Ok(text) => text,
                Err(err) => {
                    unreadable(n, &err);
                    continue;
                }
            };
            if text.trim().is_empty() {
                continue;
            }
            if let Ok(NamesVersion(true)) = serde_json::from_str(text) {
                return Err(UnsupportedFormat {
                    path: self.path.clone(),
                    line: n + 1,
                }
                .into());
            }
            match serde_json::from_str::<Line>(text) {
                Ok(Line::Binding(b)) => {
                    if !repositories.contains(&b.repository) {
                        repositories.push(b.repository);
                    }
                }
                Ok(Line::Entry(e)) => {
                    if !map.contains_key(&e.run_id) {
                        order.push(e.run_id.clone());
                    }
                    _ = map.insert(e.run_id.clone(), e);
                }
                Err(err) => unreadable(n, &err),
            }
        }
        Ok(JournalRead {
            entries: order.into_iter().filter_map(|id| map.remove(&id)).collect(),
            warnings,
            omitted_warnings,
            lines,
            repositories,
        })
    }

    /// Rewrites the journal with only what a later run reads: the binding first, then
    /// the latest entry of every unresolved run, of every good run and of the
    /// [`rechecked_runs`], in first-appearance order (which `last_success` depends on).
    /// Superseded lines, other runs resolved as `not`, partial or without a quality, older
    /// closed runs and unreadable lines are dropped.
    /// Reads the file afresh, so an append whose sync failed after it reached the file is not
    /// overwritten by stale memory. Rewrites only once the dropped lines outnumber both
    /// [`COMPACT_SLACK`] and the kept entries, so the rewrite cost stays linear in
    /// appends. Returns whether it rewrote.
    ///
    /// `listed` holds the ids of the bound repository's snapshots when this run's listing
    /// was complete. A good run whose own snapshot is not in it, even if a rewritten copy
    /// with the run's tag is, has no snapshot left to be a parent. It is dropped once a
    /// newer good run is listed. Until then it is kept, so that a snapshot whose file comes
    /// back counts again. `current` is kept too, since the listing predates its snapshot,
    /// but does not count as listed. So if no complete backup is ever listed again, every
    /// good run stays. Without a complete listing every good run is kept. An unbound
    /// journal with an unreadable line is left as it is.
    ///
    /// The caller has confirmed the binding, from an earlier read. Two reads under the run
    /// lock are taken to agree, so the binding is not compared again.
    ///
    /// After an error the journal is whole, old or new. If it is the new one, its directory
    /// sync failed, and a crash could bring the old one back without what was appended since.
    /// Call [`Self::confirm_binding`] before relying on another append.
    pub fn compact(&mut self, listed: Option<&BTreeSet<String>>, current: &str) -> Result<bool> {
        let read = self.latest()?;
        // An unreadable line in an unbound journal may be its lost binding: keep it, so
        // the next run still refuses to bind instead of seeing a clean journal.
        if read.repositories.is_empty() && read.damaged() {
            return Ok(false);
        }
        let newest_listed = listed.and_then(|l| {
            read.entries
                .iter()
                .rposition(|e| e.is_good() && e.is_listed(l))
        });
        let rechecked = rechecked_runs(&read.entries);
        // Keep all unresolved entries: dropping one loses the ability to reconcile its run.
        let kept: Vec<&Entry> = read
            .entries
            .iter()
            .enumerate()
            .filter(|(n, e)| {
                e.is_unresolved()
                    || rechecked.contains(e.run_id.as_str())
                    || e.is_good()
                        && (listed.is_none_or(|l| e.is_listed(l))
                            || e.run_id == current
                            || newest_listed.is_none_or(|newest| *n > newest))
            })
            .map(|(_, e)| e)
            .collect();
        let dropped = read.lines - kept.len() - read.repositories.len();
        if dropped < COMPACT_SLACK.max(kept.len()) {
            return Ok(false);
        }
        let mut text = String::new();
        for repository in &read.repositories {
            let binding = Binding {
                repository: repository.clone(),
            };
            text.push_str(&serde_json::to_string(&binding).context("serializing journal binding")?);
            text.push('\n');
        }
        for e in kept {
            text.push_str(
                &serde_json::to_string(e).with_context(|| {
                    format!("serializing run {} for journal compaction", e.run_id)
                })?,
            );
            text.push('\n');
        }
        self.replace(text.as_bytes())?;
        Ok(true)
    }

    /// Replaces the journal with `bytes` (synced temp, durable replace). An unconfirmed
    /// directory sync is an error, although the new journal is then in place: a worker must
    /// not start on a journal that a crash can take back.
    ///
    /// Leftover temporaries of killed runs are removed first. Safe under the run lock:
    /// every writer of this journal holds it.
    fn replace(&mut self, bytes: &[u8]) -> Result<()> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let name = self
            .path
            .file_name()
            .with_context(|| format!("journal {} has no file name", self.path.display()))?;
        remove_leftovers(dir, TEMP_PREFIX);
        let mut tmp = TempFile::create(dir, TEMP_PREFIX)?;
        if let Err(e) = tmp.write_all(bytes) {
            let e = anyhow::Error::new(e).context(format!("writing {}", tmp.path().display()));
            return Err(match tmp.discard() {
                Ok(()) => e,
                Err(cleanup) => e.context(format!("also failed: {cleanup}")),
            });
        }
        match tmp.replace_durably(name) {
            Ok(()) => Ok(()),
            Err(ReplaceError::NotPublished(e)) => {
                Err(anyhow::Error::new(e).context(format!("replacing {}", self.path.display())))
            }
            Err(ReplaceError::NotDurable(e)) => Err(anyhow::Error::new(e)
                .context(format!("syncing the directory of {}", self.path.display()))),
        }
    }
}

/// Dropped lines a journal may carry before [`Journal::compact`] rewrites it. A count,
/// not a wait: the compaction tests append this many cheap lines to cross the real
/// threshold, so it stays fixed rather than a parameter no caller varies.
pub const COMPACT_SLACK: usize = 64;

/// How many runs recorded as not committed, and how many closed ones, are looked up again.
/// Bounds the work of a listing and what compaction keeps: a snapshot that appears once this
/// many newer runs ended the same way is never attributed to its run.
const RECHECKED_RUNS: usize = 16;

/// In the namespace `state::RESERVED_PREFIX` reserves.
const TEMP_PREFIX: &str = ".hodd-journal.tmp-";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateDir;

    #[test]
    fn state_roundtrips_with_the_shared_commit_spelling() -> Result<()> {
        for (state, spelling) in [
            (State::Started, "started"),
            (State::Committed, Commit::Committed.as_str()),
            (State::Not, Commit::Not.as_str()),
            (State::Unknown, Commit::Unknown.as_str()),
        ] {
            let value = serde_json::to_value(state)?;
            assert_eq!(value, spelling);
            assert_eq!(serde_json::from_value::<State>(value)?, state);
            assert_eq!(state.to_string(), spelling);
        }
        Ok(())
    }

    #[test]
    fn journal_time_roundtrips_as_a_timestamp_string() -> Result<()> {
        let time = "2026-01-01T00:00:00.123456789Z";
        let entry = Entry::at("r", State::Committed, time.parse()?);
        let mut value = serde_json::to_value(&entry)?;
        assert_eq!(value["time"], time);
        assert_eq!(serde_json::from_value::<Entry>(value.clone())?, entry);
        value["time"] = "invalid".into();
        assert!(serde_json::from_value::<Entry>(value).is_err());
        Ok(())
    }

    #[test]
    fn quality_display_matches_serde() -> Result<()> {
        for value in [Quality::Complete, Quality::Partial] {
            assert_eq!(serde_json::to_value(value)?, value.to_string());
            assert_eq!(Quality::label(Some(value)), value.as_str());
        }
        assert_eq!(Quality::label(None), "-");
        Ok(())
    }

    fn directory_names(dir: &Path) -> Result<Vec<String>> {
        let mut names = std::fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    /// Sorted names of the state files a journal test leaves, plus any extras.
    fn state_names(dir: &Path, extra: &[&str]) -> Vec<String> {
        let state = StateDir::new(dir.into());
        let name = |p: PathBuf| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let mut names = vec![name(state.lock_file()), name(state.journal())];
        names.extend(extra.iter().map(|s| (*s).to_string()));
        names.sort();
        names
    }

    #[test]
    fn last_line_wins_and_torn_lines_skipped() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.append(&Entry::new("a", State::Started))?;
        j.append(&Entry::new("b", State::Started))?;
        let mut done = Entry::new("a", State::Committed);
        done.quality = Some(Quality::Complete);
        done.snapshot_id = Some("s1".into());
        j.append(&done)?;
        let mut f = OpenOptions::new().append(true).open(&p)?;
        f.write_all(b"{\"run_id\":\"c\",\"sta")?;
        j.append(&Entry::new("d", State::Not))?;
        let read = j.latest()?;
        assert_eq!(read.warnings.len(), 1);
        assert!(read.warnings[0].starts_with("journal line 4 unreadable:"));
        let l = read.entries;
        assert_eq!(l.len(), 3);
        assert_eq!(l[2].run_id, "d");
        assert!(l[0].is_good());
        assert!(l[1].is_unresolved());
        Ok(())
    }

    #[test]
    fn unreadable_lines_beyond_the_sample_are_counted() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.append(&Entry::new("a", State::Started))?;
        let mut f = OpenOptions::new().append(true).open(&p)?;
        for _ in 0..WARNING_SAMPLE + 5 {
            f.write_all(b"garbage\n")?;
        }
        let read = j.latest()?;
        assert_eq!(read.warnings.len(), WARNING_SAMPLE);
        assert_eq!(read.omitted_warnings, 5);
        assert!(read.damaged());
        assert_eq!(read.entries.len(), 1);
        assert_eq!(read.lines, WARNING_SAMPLE + 6);
        Ok(())
    }

    #[test]
    fn compaction_keeps_unresolved_and_good_runs_in_order() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let leftover = d
            .path()
            .join(format!("{TEMP_PREFIX}0123456789abcdef0123456789abcdef"));
        std::fs::write(&leftover, b"x")?;
        std::fs::write(d.path().join("operator-note.txt"), b"keep")?;
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        let good = |id: &str| {
            let mut e = Entry::new(id, State::Committed);
            e.quality = Some(Quality::Complete);
            e
        };
        j.append(&Entry::new("old-good", State::Started))?;
        j.append(&good("old-good"))?;
        j.append(&Entry::new("open", State::Started))?;
        j.bind("repo-a")?;
        // Below the slack nothing is rewritten.
        assert!(!j.compact(None, "new-good")?);
        for n in 0..COMPACT_SLACK {
            let id = format!("not-{n}");
            j.append(&Entry::new(&id, State::Started))?;
            j.append(&Entry::new(&id, State::Not))?;
        }
        let mut partial = Entry::new("partial", State::Committed);
        partial.quality = Some(Quality::Partial);
        j.append(&partial)?;
        j.append(&good("new-good"))?;
        let mut f = OpenOptions::new().append(true).open(&p)?;
        f.write_all(b"torn\n")?;
        assert!(j.compact(None, "new-good")?);
        let read = j.latest()?;
        assert!(read.warnings.is_empty());
        let ids: Vec<_> = read.entries.iter().map(|e| e.run_id.as_str()).collect();
        assert_eq!(ids, ["old-good", "open", "new-good"]);
        assert_eq!(read.lines, 4);
        assert_eq!(read.repositories, ["repo-a"]);
        let text = std::fs::read_to_string(&p)?;
        assert!(text.starts_with("{\"repository\":\"repo-a\"}\n"), "{text}");
        assert!(!leftover.exists());
        assert_eq!(
            directory_names(d.path())?,
            state_names(d.path(), &["operator-note.txt"])
        );
        Ok(())
    }

    /// The newest runs a listing showed as not committed stay to be looked up again. Those
    /// that proved it themselves, and older ones, go.
    #[test]
    fn compaction_keeps_the_runs_that_are_looked_up_again() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.bind("repo-a")?;
        for n in 0..=RECHECKED_RUNS {
            let mut e = Entry::new(&format!("absent-{n:02}"), State::Not);
            e.reconciled = true;
            j.append(&e)?;
        }
        for n in 0..COMPACT_SLACK {
            j.append(&Entry::new(&format!("not-{n}"), State::Not))?;
        }
        assert!(j.compact(None, "current")?);
        let entries = j.latest()?.entries;
        let ids: Vec<_> = entries.iter().map(|e| e.run_id.as_str()).collect();
        let expected: Vec<_> = (1..=RECHECKED_RUNS)
            .map(|n| format!("absent-{n:02}"))
            .collect();
        assert_eq!(ids, expected);
        assert_eq!(rechecked_runs(&entries).len(), RECHECKED_RUNS);
        assert!(entries.iter().all(|e| !e.is_unresolved()));
        Ok(())
    }

    /// A closed run is no longer unresolved, whatever its state, and is looked up again within
    /// a limit of its own. A run with a verdict never is.
    #[test]
    fn closed_runs_are_rechecked_beside_the_absent_ones() {
        let entry = |id: String, state| Entry::at(&id, state, Timestamp::UNIX_EPOCH);
        let mut entries = Vec::new();
        for state in [State::Started, State::Unknown, State::Committed] {
            let open = entry(format!("open-{state}"), state);
            assert!(open.is_unresolved());
            assert!(!open.closed().is_unresolved());
            assert_eq!(open.closed().state, state);
            entries.push(open);
        }
        let mut judged = entry("judged".into(), State::Committed).closed();
        judged.quality = Some(Quality::Partial);
        let mut gone = entry("gone".into(), State::Committed).closed();
        gone.snapshot_missing = true;
        entries.extend([judged, gone, entry("absent".into(), State::Not).closed()]);
        for n in 0..=RECHECKED_RUNS {
            entries.push(entry(format!("closed-{n:02}"), State::Started).closed());
        }
        let mut expected: BTreeSet<String> = (1..=RECHECKED_RUNS)
            .map(|n| format!("closed-{n:02}"))
            .collect();
        assert!(expected.insert("absent".into()));
        let rechecked: BTreeSet<String> = rechecked_runs(&entries)
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(rechecked, expected);
    }

    /// With a complete listing, a good run whose snapshot is gone is dropped unless it is
    /// newer than every listed good run, or the current one.
    #[test]
    fn compaction_prunes_good_runs_missing_from_a_complete_listing() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.bind("repo-a")?;
        let good = |id: &str| {
            let mut e = Entry::new(id, State::Committed);
            e.quality = Some(Quality::Complete);
            e.snapshot_id = Some(format!("snapshot-{id}"));
            e
        };
        for id in ["current", "forgotten", "listed", "gone-1", "gone-2"] {
            j.append(&good(id))?;
        }
        for n in 0..COMPACT_SLACK {
            j.append(&Entry::new(&format!("not-{n}"), State::Not))?;
        }
        let listed: BTreeSet<String> = ["snapshot-listed".to_string()].into();
        assert!(j.compact(Some(&listed), "current")?);
        let read = j.latest()?;
        let ids: Vec<_> = read.entries.iter().map(|e| e.run_id.as_str()).collect();
        assert_eq!(ids, ["current", "listed", "gone-1", "gone-2"]);
        assert_eq!(read.repositories, ["repo-a"]);
        Ok(())
    }

    #[test]
    fn forgotten_partial_commit_cannot_close_an_older_run() {
        let mut partial = Entry::new("later", State::Committed);
        partial.snapshot_id = Some("snapshot".into());
        partial.quality = Some(Quality::Partial);
        let entries = [
            Entry::new("old", State::Started),
            partial,
            Entry::new("last", State::Unknown),
        ];
        let expected = Some((1, "snapshot".to_owned()));
        assert_eq!(last_commit(&entries, None), expected);
        let mut listed = BTreeSet::new();
        assert_eq!(last_commit(&entries, Some(&listed)), None);
        listed.insert("snapshot".into());
        assert_eq!(last_commit(&entries, Some(&listed)), expected);
    }

    /// The times of the good runs disagree with the journal order, as after a corrected
    /// clock, and the last of them has neither the greatest nor the smallest: the order
    /// decides.
    #[test]
    fn last_success_follows_what_complete_listings_hold() -> Result<()> {
        let good = |id: &str, time: &str| -> Result<Entry> {
            let mut e = Entry::at(id, State::Committed, time.parse()?);
            e.quality = Some(Quality::Complete);
            e.snapshot_id = Some(id.into());
            Ok(e)
        };
        let mut entries = vec![
            good("a", "2026-01-03T00:00:00Z")?,
            good("b", "2026-01-01T00:00:00Z")?,
            good("c", "2026-01-02T00:00:00Z")?,
            Entry::at("open", State::Started, Timestamp::UNIX_EPOCH),
        ];
        // Applies a listing; returns the changed runs in order and the last success.
        let mut check = |listed: &[&str]| {
            let listed = listed.iter().map(|id| (*id).to_string()).collect();
            let changes = presence_changes(&entries, &listed);
            let changed: Vec<String> = changes.iter().map(|e| e.run_id.clone()).collect();
            for change in changes {
                if let Some(slot) = entries.iter_mut().find(|e| e.run_id == change.run_id) {
                    *slot = change;
                }
            }
            (
                changed.join(" "),
                last_success(&entries).map(|e| e.run_id.clone()),
            )
        };
        assert_eq!(check(&["a", "b", "c"]), (String::new(), Some("c".into())));
        assert_eq!(check(&["a"]), ("b c".into(), Some("a".into())));
        assert_eq!(check(&["a"]), (String::new(), Some("a".into())));
        // One comes back. The flag behind it is corrected once it is gone again.
        assert_eq!(check(&["b", "c"]), ("c".into(), Some("c".into())));
        assert_eq!(check(&["b"]), ("b c".into(), Some("b".into())));
        assert_eq!(check(&[]), ("a b".into(), None));
        Ok(())
    }

    /// What the format rule in the module doc rests on: a field this build does not know
    /// costs nothing but itself, while an unknown state or quality costs the whole line.
    #[test]
    fn unknown_fields_are_ignored_and_unknown_values_lose_the_line() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let j = Journal::new(&mut lock);
        let started = r#"{"run_id":"r","state":"started","time":"2026-01-01T00:00:00Z"}"#;
        for (fields, state, unreadable) in [
            (
                r#""state":"committed","quality":"complete","later":{"x":1}"#,
                State::Committed,
                0,
            ),
            (
                r#""state":"committed","quality":"later""#,
                State::Started,
                1,
            ),
            (r#""state":"later""#, State::Started, 1),
        ] {
            let line = format!(r#"{{"run_id":"r","time":"2026-01-01T01:00:00Z",{fields}}}"#);
            std::fs::write(&p, format!("{started}\n{line}\n"))?;
            let read = j.latest()?;
            assert_eq!(read.warnings.len(), unreadable, "{line}");
            let [entry] = read.entries.as_slice() else {
                anyhow::bail!("one run expected for {line}");
            };
            assert_eq!(entry.state, state, "{line}");
            assert_eq!(entry.is_good(), unreadable == 0, "{line}");
        }
        Ok(())
    }

    /// Any top-level `version` is another format, whatever else the line or the file holds.
    #[test]
    fn a_line_naming_a_version_refuses_the_journal() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        let nested = format!(
            r#"{{"x":{}{},"version":2}}"#,
            "[".repeat(1000),
            "]".repeat(1000)
        );
        for line in [
            r#"{"version":2,"repository":"repo-a"}"#,
            r#"{"version":"x"}"#,
            r#"{"version":1e400,"version":2}"#,
            r#"{"run_id":"r","state":"not","time":"2026-01-01T00:00:00Z","version":null}"#,
            &nested,
        ] {
            let text = format!("{}{line}\n\n", "garbage\n".repeat(WARNING_SAMPLE + 1));
            std::fs::write(&p, &text)?;
            let err = j.latest().err().context("read must fail")?;
            assert!(err.is::<UnsupportedFormat>(), "{err:#}");
            assert!(j.compact(None, "r").is_err());
            assert_eq!(std::fs::read_to_string(&p)?, text);
        }
        Ok(())
    }

    /// The binding is the first line, so no prefix of a bound journal reads as unbound.
    #[test]
    fn binding_is_written_first_and_keeps_earlier_runs() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = StateDir::new(d.path().into()).journal();
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.append(&Entry::new("before", State::Started))?;
        let mut f = OpenOptions::new().append(true).open(&p)?;
        f.write_all(b"{\"run_id\":\"torn")?;
        j.bind("repo-a")?;
        j.append(&Entry::new("after", State::Started))?;
        let text = std::fs::read_to_string(&p)?;
        assert!(text.starts_with("{\"repository\":\"repo-a\"}\n"), "{text}");
        let read = j.latest()?;
        assert_eq!(read.repositories, ["repo-a"]);
        let ids: Vec<_> = read.entries.iter().map(|e| e.run_id.as_str()).collect();
        assert_eq!(ids, ["before", "after"]);
        assert_eq!(read.warnings.len(), 1);
        assert_eq!(directory_names(d.path())?, state_names(d.path(), &[]));
        Ok(())
    }

    #[test]
    fn differing_bindings_are_reported_not_merged() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.bind("repo-a")?;
        j.bind("repo-a")?;
        assert_eq!(j.latest()?.repositories, ["repo-a"]);
        j.bind("repo-b")?;
        let read = j.latest()?;
        assert_eq!(read.repositories, ["repo-b", "repo-a"]);
        assert!(read.entries.is_empty());
        Ok(())
    }

    /// A trusted binding is confirmed by syncing the state directory, and a directory that
    /// cannot be synced is an error rather than a silent pass.
    #[cfg(unix)]
    #[test]
    fn confirming_a_binding_syncs_the_state_directory() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let d = hodd_test_fixture::TestDir::new()?;
        let mut lock =
            crate::lock::acquire(&StateDir::new(d.path().into()))?.context("lock is free")?;
        let mut j = Journal::new(&mut lock);
        j.bind("repo-a")?;
        j.confirm_binding()?;
        /// Restores the directory's permissions on every exit, a panic included, so the
        /// fixture can clean up.
        struct Restore<'a>(&'a std::path::Path);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o300))?;
        let restore = Restore(d.path());
        // A privileged user (root) opens the directory regardless, which leaves the
        // sync failure unprovoked: fail rather than pass without testing anything.
        anyhow::ensure!(
            std::fs::File::open(d.path()).is_err(),
            "removing read permission did not stop the directory opening (running as root?)"
        );
        let confirmed = j.confirm_binding();
        drop(restore);
        let err = format!(
            "{:#}",
            confirmed.err().context("confirm_binding must fail")?
        );
        assert!(err.contains("syncing the directory"), "{err}");
        Ok(())
    }
}
