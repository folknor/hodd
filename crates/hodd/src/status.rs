//! `status.json`, written atomically by the supervisor only.
//!
//! Reports can contain personal data in host labels, artifact paths, sampled source
//! paths and diagnostic text. When enabled, the Application log receives the same
//! report subject to its message size limit. Truncation bounds size and does not
//! redact the fields that remain.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::deadline::Deadline;
use crate::protocol::{ArtifactCheck, Summary};
use hodd_repo::durable::{ReplaceError, TempFile, remove_leftovers};
use hodd_repo::jiff::Timestamp;

/// Fixed sample and text bounds for run diagnostics.
pub(crate) mod limits {
    /// Separate allowances so healthy writers cannot crowd out failures.
    pub(crate) const MAX_WRITERS: usize = 256;
    pub(crate) const MAX_WRITER_FINDINGS: usize = 256;
    pub(crate) const MAX_WARNINGS: usize = 50;
    pub(crate) const MAX_UNRESOLVED_RUNS: usize = 20;
    pub(crate) const UNRESOLVED_RUN_ID_BYTES: usize = 128;
    pub(crate) const MAX_ERRORS: usize = 50;
    pub(crate) const MAX_FILE_ERRORS: usize = 20;
    pub(crate) const MAX_NOTE_SAMPLES: usize = 5;
    /// Journal lines described individually before counting the rest.
    pub(crate) const WARNING_SAMPLE: usize = 20;
    pub(crate) const MESSAGE_BYTES: usize = 4096;
    pub(crate) const NOTE_SAMPLE_BYTES: usize = 512;
    pub(crate) const ARTIFACT_PROBLEM_BYTES: usize = 1024;

    pub(crate) fn shorten(message: &mut String, max: usize) {
        const SUFFIX: &str = "...";
        if message.len() > max {
            message.truncate(message.floor_char_boundary(max - SUFFIX.len()));
            message.push_str(SUFFIX);
            message.shrink_to_fit();
        }
    }

    pub(crate) fn bounded(mut message: String, max: usize) -> String {
        shorten(&mut message, max);
        message
    }
}

// Declare each variant's serialized and operator-facing spelling together.
macro_rules! display_enum {
    (
        $(#[$enum_attr:meta])*
        pub enum $name:ident {
            $($(#[$variant_attr:meta])* $variant:ident => $spelling:literal),+ $(,)?
        }
    ) => {
        $(#[$enum_attr])*
        pub enum $name {
            $(
                $(#[$variant_attr])*
                #[serde(rename = $spelling)]
                $variant,
            )+
        }

        impl $name {
            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $spelling,)+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

pub(crate) use display_enum;

display_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Commit {
        /// The worker supplied a snapshot ID.
        Committed => "committed",
        /// There is evidence that this run could not have published a snapshot.
        Not => "not",
        /// Publication may have happened without an acknowledgement. See supervisor::settle.
        Unknown => "unknown",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Vss {
    Used,
    Fallback,
    Off,
}

display_enum! {
    /// Increasing severity, so later cleanup steps can retain the worst outcome.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    pub enum Cleanup {
        Ok => "ok",
        Warnings => "warnings",
        VssUnfinished => "vss-unfinished",
        WorkerStuck => "worker-stuck",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VssRelease {
    Completed,
    /// `complete()` returned without confirming that `BackupComplete` reached the writers
    /// (an expired deadline, a failed or ambiguous notification); they may have been told
    /// the backup aborted. The repository commit stands.
    CompleteUnconfirmed,
    Aborted,
    Unfinished,
    Left,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookStatus {
    pub name: String,
    pub ok: bool,
    pub secs: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub error: Option<String>,
    /// The hook's output file; `null` when the hook failed before it was created.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub log: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriterStatus {
    pub name: String,
    /// `stable`, `waiting-for-backup-complete`, `failed-at-freeze`, ...
    pub state: String,
    /// `prepare` | `snapshot` | `complete`.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub phase: Option<String>,
    /// The writer's failure HRESULT, when not `S_OK`.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub failure: Option<String>,
    /// A finding about this writer was only a warning under the policy when the set was
    /// created: its data may not be application-consistent. Always false in phase `complete`.
    pub consistency_unverified: bool,
}

/// `state` and `phase` are text here and enums in hodd-vss. hodd only shows them, and a strict
/// read of an enum would refuse a whole report over one unknown spelling.
impl From<&hodd_vss::WriterStatus> for WriterStatus {
    fn from(s: &hodd_vss::WriterStatus) -> Self {
        Self {
            name: limits::bounded(s.identity.name.clone(), limits::MESSAGE_BYTES),
            state: s.state.to_string(),
            phase: Some(s.phase.to_string()),
            failure: (!s.failure.is_ok()).then(|| s.failure.to_string()),
            consistency_unverified: s.consistency_unverified,
        }
    }
}

/// The newest complete backup not known to be gone: a run that lists the whole repository
/// passes over those whose snapshot it no longer holds. What was forgotten since the last
/// such run is not known here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastSuccess {
    /// Time the complete commit was recorded, or the snapshot time for a later
    /// reconciliation. Discovery of an old snapshot must not make it look fresh.
    pub time: Timestamp,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub snapshot_id: Option<String>,
}

/// The run report. It follows the worker protocol's rule (`crate::protocol`): every field
/// written, every field required on read (an `Option` as `null`), unknown fields refused
/// at every level. The summary and artifact checks are the worker's own types, recorded
/// as reported. Without a report from the worker the summary is all zeros and the artifact
/// checks are empty, which this version cannot tell from a report of nothing. A change to
/// any of it bumps [`STATUS_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    version: u32,
    /// The snapshot host; `null` when the run could not read the machine's host name, or
    /// was refused at admission before looking it up (the registered task limit).
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub host: Option<String>,
    pub run_id: String,
    /// The run log path, or `null` when the run could not create it.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub log: Option<String>,
    pub started: String,
    pub finished: String,
    pub exit_code: u8,
    pub commit: Commit,
    /// `complete` | `partial` | `null` (nothing committed, or the run ended before it could
    /// tell; the next run then looks the snapshot up).
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub quality: Option<crate::journal::Quality>,
    pub cleanup: Cleanup,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub snapshot_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent_id: Option<String>,
    pub vss: Vss,
    /// How the snapshot set ended: `completed` | `complete-unconfirmed` (released, but
    /// `BackupComplete` not confirmed delivered) | `aborted` | `unfinished` (release could
    /// not be confirmed) | `left` (worker stuck, set not
    /// released) | `failed` (`required` and creation failed); `null` without a set.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub vss_release: Option<VssRelease>,
    /// Writer statuses after Prepare, Snapshot and (when completed) BackupComplete.
    pub writers: Vec<WriterStatus>,
    /// Writer findings: those of a used set that the `vss-writers` policy accepted and the
    /// writers unhealthy after BackupComplete, or the fatal ones that failed the set.
    pub writer_findings: Vec<String>,
    pub summary: Summary,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub hooks: Vec<HookStatus>,
    pub artifacts: Vec<ArtifactCheck>,
    /// Sample of earlier unresolved runs, in journal order.
    pub unresolved_runs: Vec<String>,
    /// Earlier unresolved runs beyond the sample.
    pub omitted_unresolved_runs: usize,
    /// Local evidence of a complete backup. A later deletion is invisible until a
    /// backup lists the repository again. Presence alone cannot establish quality.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub last_success: Option<LastSuccess>,
    /// The repository id the state directory's journal is bound to, which
    /// `unresolved_runs` and `last_success` belong to; `null` before the first open
    /// binds it. A run that fails before its open reports this binding unverified.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub repository_id: Option<String>,
}

/// The version this build writes. Monitoring reads the status between an upgrade and the
/// next backup, so [`read`] must accept every version that live servers may still hold, 5
/// being the oldest. A bump therefore comes with a reader that converts the version before
/// it, and with frozen reports of that version beside `status.v5.json`, which an
/// end-to-end test shows with the `status` command.
pub const STATUS_VERSION: u32 = 5;

impl Status {
    pub fn new(
        host: Option<String>,
        run_id: String,
        started: String,
        finished: String,
        exit_code: u8,
        commit: Commit,
    ) -> Self {
        Self {
            version: STATUS_VERSION,
            host,
            run_id,
            log: None,
            started,
            finished,
            exit_code,
            commit,
            quality: None,
            cleanup: Cleanup::Ok,
            snapshot_id: None,
            parent_id: None,
            vss: Vss::Off,
            vss_release: None,
            writers: Vec::new(),
            writer_findings: Vec::new(),
            summary: Summary::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
            hooks: Vec::new(),
            artifacts: Vec::new(),
            unresolved_runs: Vec::new(),
            omitted_unresolved_runs: 0,
            last_success: None,
            repository_id: None,
        }
    }
}

/// The status lock and temporaries, in the namespace `state::RESERVED_PREFIX` reserves in
/// the status file's directory.
const LOCK_NAME: &str = ".hodd-status.lock";
const TEMP_PREFIX: &str = ".hodd-status.tmp-";
/// How long a status write waits for another writer's status lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_RETRY: Duration = Duration::from_millis(50);

/// Takes the status lock of `dir` (a persistent `.hodd-status.lock`, never removed),
/// retrying for `wait` or until a console close's deadline, whichever is first.
fn lock_status_dir(dir: &Path, wait: Duration) -> Result<File> {
    let path = dir.join(LOCK_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening status lock {}", path.display()))?;
    let give_up = Deadline::after(Instant::now(), wait);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        // The first try above runs even past the cutoff, so an uncontended write still
        // uses the close grace's reserve.
        if !give_up
            .live()
            .remaining(Instant::now())
            .is_ok_and(|left| left > LOCK_RETRY)
        {
            anyhow::bail!("status lock {} is held by another writer", path.display());
        }
        std::thread::sleep(LOCK_RETRY);
    }
}

/// Under the status directory's lock: removes temporaries a dead writer left (safe there:
/// every writer creates, publishes and cleans up its temporary while holding the lock),
/// then writes a temporary in the same directory and durably renames it over the old
/// status. Returns the serialized status for the event log.
///
/// A replacement whose directory sync failed is a warning, not an error: the new file is
/// in place and is what the run reports, so the exit and the event log stay in agreement
/// with it; only its survival across a crash is uncertain. The warning is in the run log
/// alone: the file cannot describe its own replacement, writing it again would meet the same
/// fault, and only Unix, which has no event log, gets here. If the status is in the state
/// directory, as by default, a fault that lasts stops later backups when they bind the
/// journal or confirm its binding.
pub fn write(path: &Path, status: &Status) -> Result<String> {
    write_waiting(path, status, LOCK_WAIT)
}

/// [`write`], waiting at most `wait` for another writer's status lock.
fn write_waiting(path: &Path, status: &Status, wait: Duration) -> Result<String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .with_context(|| format!("status file {} has no file name", path.display()))?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating status directory {}", dir.display()))?;
    let text = serde_json::to_string_pretty(status)
        .with_context(|| format!("serializing status for {}", path.display()))?;
    // Held until this function returns, past the temp's cleanup.
    let _lock = lock_status_dir(dir, wait)?;
    // A prior writer could have created the path and crashed before syncing it.
    // On Windows the file rename is write-through and newly created directories
    // can still be lost. Crash durability there requires an already durable path.
    hodd_repo::durable::sync_up_to(dir, None)
        .with_context(|| format!("syncing the status directory path {}", dir.display()))?;
    remove_leftovers(dir, TEMP_PREFIX);
    let mut tmp = TempFile::create(dir, TEMP_PREFIX)?;
    if let Err(e) = tmp
        .write_all(text.as_bytes())
        .and_then(|()| tmp.write_all(b"\n"))
    {
        let e = anyhow::Error::new(e).context(format!("writing {}", tmp.path().display()));
        return Err(match tmp.discard() {
            Ok(()) => e,
            Err(cleanup) => e.context(format!("also failed: {cleanup}")),
        });
    }
    match tmp.replace_durably(name) {
        Ok(()) => {}
        Err(ReplaceError::NotPublished(e)) => {
            return Err(anyhow::Error::new(e).context(format!("replacing {}", path.display())));
        }
        Err(ReplaceError::NotDurable(e)) => log::warn!(
            "{} was replaced, but its survival of a crash is unconfirmed: {e}",
            path.display()
        ),
    }
    Ok(text)
}

/// Checks the version before decoding fields, so a report of another version is refused
/// as such rather than as a field mismatch. Within the version, decoding is strict.
pub fn read(path: &Path) -> Result<Status> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    // Check the version before interpreting the rest of the document as this schema.
    let header: Header =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    anyhow::ensure!(
        header.version == STATUS_VERSION,
        "unsupported status version {} in {} (expected {STATUS_VERSION}): {} hodd wrote it, and the next backup that publishes a status replaces it",
        header.version,
        path.display(),
        if header.version > STATUS_VERSION {
            "a newer"
        } else {
            "an older"
        },
    );
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_display_matches_serde() -> Result<()> {
        for value in [Commit::Committed, Commit::Not, Commit::Unknown] {
            assert_eq!(serde_json::to_value(value)?, value.to_string());
        }
        Ok(())
    }

    #[test]
    fn cleanup_display_matches_serde() -> Result<()> {
        for value in [
            Cleanup::Ok,
            Cleanup::Warnings,
            Cleanup::VssUnfinished,
            Cleanup::WorkerStuck,
        ] {
            assert_eq!(serde_json::to_value(value)?, value.to_string());
        }
        Ok(())
    }

    #[test]
    fn writer_state_names_in_status_json() -> Result<()> {
        use hodd_vss::{Guid, Phase, WriterState::*};

        let cases = [
            (Unknown, "unknown"),
            (Stable, "stable"),
            (WaitingForFreeze, "waiting-for-freeze"),
            (WaitingForThaw, "waiting-for-thaw"),
            (WaitingForPostSnapshot, "waiting-for-post-snapshot"),
            (WaitingForBackupComplete, "waiting-for-backup-complete"),
            (FailedAtIdentify, "failed-at-identify"),
            (FailedAtPrepareBackup, "failed-at-prepare-backup"),
            (FailedAtPrepareSnapshot, "failed-at-prepare-snapshot"),
            (FailedAtFreeze, "failed-at-freeze"),
            (FailedAtThaw, "failed-at-thaw"),
            (FailedAtPostSnapshot, "failed-at-post-snapshot"),
            (FailedAtBackupComplete, "failed-at-backup-complete"),
            (FailedAtPreRestore, "failed-at-pre-restore"),
            (FailedAtPostRestore, "failed-at-post-restore"),
            (FailedAtBackupShutdown, "failed-at-backup-shutdown"),
            (Other(42), "other(42)"),
            (Other(-1), "other(-1)"),
        ];
        for (state, name) in cases {
            let status = WriterStatus::from(&hodd_vss::WriterStatus {
                phase: Phase::Snapshot,
                identity: hodd_vss::WriterIdentity {
                    instance_id: Guid::NIL,
                    class_id: Guid::NIL,
                    name: "Test Writer".into(),
                },
                state,
                raw_state: 0,
                failure: hodd_vss::HResult::S_OK,
                consistency_unverified: false,
            });
            assert_eq!(serde_json::to_value(status)?["state"], name);
        }
        Ok(())
    }

    fn golden_status() -> Status {
        let report = crate::protocol::strict_tests::worker_result();
        let mut status = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            3,
            Commit::Committed,
        );
        status.log = Some("runs/r/hodd.log".into());
        status.quality = Some(crate::journal::Quality::Partial);
        status.cleanup = Cleanup::Warnings;
        status.snapshot_id = Some("s".into());
        status.parent_id = Some("p".into());
        status.vss = Vss::Used;
        status.vss_release = Some(VssRelease::Completed);
        status.writers = vec![WriterStatus {
            name: "SqlServerWriter".into(),
            state: hodd_vss::WriterState::Stable.to_string(),
            phase: Some(hodd_vss::Phase::Complete.to_string()),
            failure: None,
            consistency_unverified: true,
        }];
        status.writer_findings = vec!["f".into()];
        status.summary = report.counts.summary;
        status.errors = report.counts.errors;
        status.warnings = vec!["w".into()];
        status.hooks = vec![HookStatus {
            name: "sql".into(),
            ok: false,
            secs: 1,
            error: Some("exited with 1".into()),
            log: Some("runs/r/sql.log".into()),
        }];
        status.artifacts = report.artifacts;
        status.unresolved_runs = vec!["u".into()];
        status.omitted_unresolved_runs = 3;
        status.last_success = Some(LastSuccess {
            // 2026-01-01T00:00:00Z
            time: Timestamp::constant(1_767_225_600, 0),
            snapshot_id: Some("last".into()),
        });
        status.repository_id = Some("id".into());
        status
    }

    #[test]
    fn status_json_matches_the_golden_contract() -> Result<()> {
        let status = golden_status();
        let mut text = serde_json::to_string_pretty(&status)?;
        text.push('\n');
        assert_eq!(text, include_str!("status.golden.json"));
        assert_eq!(
            serde_json::from_str::<Status>(include_str!("status.golden.json"))?,
            status
        );
        Ok(())
    }

    #[test]
    fn malformed_last_success_time_is_refused_on_read() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let path = dir.path().join("status.json");
        let mut value = serde_json::to_value(golden_status())?;
        value["last_success"]["time"] = "invalid".into();
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        assert!(read(&path).is_err());
        Ok(())
    }

    #[test]
    fn write_read_roundtrip() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("external").join("nested").join("status.json");
        let mut s = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            3,
            Commit::Committed,
        );
        s.quality = Some(crate::journal::Quality::Partial);
        s.snapshot_id = Some("s".into());
        s.errors.push("e".into());
        write(&p, &s)?;
        write(&p, &s)?;
        assert_eq!(read(&p)?, s);
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p)?)?;
        assert_eq!(v["commit"], "committed");
        assert_eq!(v["quality"], "partial");
        assert_eq!(v["vss"], "off");
        assert_eq!(v["version"], STATUS_VERSION);
        assert_eq!(v["cleanup"], "ok");
        assert_eq!(v.get("vss_release"), Some(&serde_json::Value::Null));
        Ok(())
    }

    #[test]
    fn every_status_field_is_strict() -> Result<()> {
        let mut s = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            3,
            Commit::Committed,
        );
        let report = crate::protocol::strict_tests::worker_result();
        s.quality = Some(crate::journal::Quality::Partial);
        s.snapshot_id = report.snapshot_id;
        s.parent_id = Some("p".into());
        s.vss = Vss::Used;
        s.vss_release = Some(VssRelease::Completed);
        s.writers = vec![WriterStatus {
            name: "SqlServerWriter".into(),
            state: "stable".into(),
            phase: Some("complete".into()),
            failure: None,
            consistency_unverified: true,
        }];
        s.writer_findings = vec!["f".into()];
        s.summary = report.counts.summary;
        s.errors = report.counts.errors;
        s.warnings = vec!["w".into()];
        s.hooks = vec![HookStatus {
            name: "sql".into(),
            ok: false,
            secs: 1,
            error: Some("exited with 1".into()),
            log: Some("runs/r/sql.log".into()),
        }];
        // A sample of `None`s too, so a field that went back to being skipped when empty
        // shows up as a missing key.
        let blank = Status::new(None, "r".into(), "a".into(), "b".into(), 0, Commit::Not);
        let mut early = s.hooks[0].clone();
        early.error = None;
        early.log = None;
        let mut blank_hooks = blank.clone();
        blank_hooks.hooks = vec![early];
        for sample in [&blank, &blank_hooks] {
            let value = serde_json::to_value(sample)?;
            for key in [
                "host",
                "log",
                "quality",
                "vss_release",
                "last_success",
                "repository_id",
            ] {
                assert_eq!(value.get(key), Some(&serde_json::Value::Null), "{key}");
            }
            crate::protocol::strict_tests::assert_strict::<Status>(&value)?;
        }
        let hook = &serde_json::to_value(&blank_hooks)?["hooks"][0];
        assert_eq!(hook.get("log"), Some(&serde_json::Value::Null));
        assert_eq!(hook.get("error"), Some(&serde_json::Value::Null));
        s.artifacts = report.artifacts;
        s.unresolved_runs = vec!["u".into()];
        s.last_success = Some(LastSuccess {
            time: Timestamp::UNIX_EPOCH,
            snapshot_id: None,
        });
        s.repository_id = Some("id".into());
        crate::protocol::strict_tests::assert_strict::<Status>(&serde_json::to_value(&s)?)
    }

    #[test]
    fn failed_replace_removes_temporary_status() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("status.json");
        std::fs::create_dir(&p)?;
        let s = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            0,
            Commit::Committed,
        );

        let err = write(&p, &s).err().context("write must fail")?;
        assert!(err.to_string().contains("replacing"), "{err:#}");
        assert!(p.is_dir());
        let mut names = std::fs::read_dir(d.path())?
            .map(|e| e.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        names.sort();
        assert_eq!(names, [LOCK_NAME, "status.json"]);
        Ok(())
    }

    #[test]
    fn write_sweeps_only_its_own_leftover_temporaries() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("status.json");
        let leftover = format!("{TEMP_PREFIX}0123456789abcdef0123456789abcdef");
        let kept = [
            // Not the spelling `write` makes. Other digits than `leftover`, so both
            // names coexist on a case-insensitive volume.
            format!("{TEMP_PREFIX}FEDCBA9876543210FEDCBA9876543210"),
            format!("{TEMP_PREFIX}00000000-0000-0000-0000-000000000000"),
            format!("{TEMP_PREFIX}x"),
            ".hodd-journal.tmp-0123456789abcdef0123456789abcdef".to_string(),
            ".hodd-password.tmp-0123456789abcdef0123456789abcdef".to_string(),
        ];
        std::fs::write(d.path().join(&leftover), "")?;
        for k in &kept {
            std::fs::write(d.path().join(k), "")?;
        }
        let s = Status::new(None, "r".into(), "a".into(), "b".into(), 0, Commit::Not);
        write(&p, &s)?;
        assert!(!d.path().join(&leftover).exists());
        for k in &kept {
            assert!(d.path().join(k).exists(), "{k}");
        }
        Ok(())
    }

    #[test]
    fn write_waits_for_the_status_lock_and_then_fails() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("status.json");
        let held = lock_status_dir(d.path(), LOCK_WAIT)?;
        let s = Status::new(None, "r".into(), "a".into(), "b".into(), 0, Commit::Not);
        // A short wait in place of the production one; the loop gives up once less than
        // one retry interval is left, so it waits at least `wait - LOCK_RETRY`.
        let wait = Duration::from_millis(200);
        let started = Instant::now();
        let err = write_waiting(&p, &s, wait)
            .err()
            .context("write must fail")?;
        assert!(started.elapsed() >= wait.saturating_sub(LOCK_RETRY));
        assert!(
            err.to_string().contains("held by another writer"),
            "{err:#}"
        );
        assert!(!p.exists());
        drop(held);
        write(&p, &s)?;
        Ok(())
    }

    #[test]
    fn status_names_are_reserved() {
        assert!(crate::state::is_reserved_name(Path::new(LOCK_NAME)));
        assert!(crate::state::is_reserved_name(Path::new(TEMP_PREFIX)));
    }

    #[test]
    fn refuses_unknown_version_before_reading_fields() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("status.json");
        let version = STATUS_VERSION + 1;
        std::fs::write(&p, format!(r#"{{"version":{version}}}"#))?;
        let err = read(&p).err().context("read must fail")?.to_string();
        assert!(
            err.contains(&format!("unsupported status version {version}")),
            "{err}"
        );
        Ok(())
    }
}
