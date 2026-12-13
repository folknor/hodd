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
use hodd_repo::durable::{ReplaceError, replace_file};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Commit {
    /// The worker supplied a snapshot ID.
    Committed,
    /// There is evidence that this run could not have published a snapshot.
    Not,
    /// Publication may have happened without an acknowledgement. See supervisor::settle.
    Unknown,
}

impl std::fmt::Display for Commit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Committed => "committed",
            Self::Not => "not",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Vss {
    Used,
    Fallback,
    Off,
}

/// Increasing severity, so later cleanup steps can retain the worst outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cleanup {
    Ok,
    Warnings,
    VssUnfinished,
    WorkerStuck,
}

impl std::fmt::Display for Cleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ok => "ok",
            Self::Warnings => "warnings",
            Self::VssUnfinished => "vss-unfinished",
            Self::WorkerStuck => "worker-stuck",
        })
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
pub struct HookStatus {
    pub name: String,
    pub ok: bool,
    pub secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterStatus {
    pub name: String,
    /// `stable`, `waiting-for-backup-complete`, `failed-at-freeze`, ...
    pub state: String,
    /// `prepare` | `snapshot` | `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The writer's failure HRESULT, when not `S_OK`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// A finding about this writer was only a warning under the policy: its data may not be
    /// application-consistent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub consistency_unverified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSuccess {
    /// Time the complete commit was recorded, or the snapshot time for a later
    /// reconciliation. Discovery of an old snapshot must not make it look fresh.
    pub time: String,
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    version: u32,
    /// The snapshot host; `null` when the run could not read the machine's host name, or
    /// was refused at admission before looking it up (the registered task limit).
    pub host: Option<String>,
    pub run_id: String,
    pub started: String,
    pub finished: String,
    pub exit_code: u8,
    pub commit: Commit,
    /// `complete` | `partial` | `null`.
    pub quality: Option<crate::journal::Quality>,
    pub cleanup: Cleanup,
    pub snapshot_id: Option<String>,
    pub parent_id: Option<String>,
    pub vss: Vss,
    /// How the snapshot set ended: `completed` | `complete-unconfirmed` (released, but
    /// `BackupComplete` not confirmed delivered) | `aborted` | `unfinished` (release could
    /// not be confirmed) | `left` (worker stuck, set not
    /// released) | `failed` (`required` and creation failed); absent without a set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vss_release: Option<VssRelease>,
    /// Writer statuses after Prepare, Snapshot and (when completed) BackupComplete.
    pub writers: Vec<WriterStatus>,
    /// Writer findings under the `vss-writers` policy: non-fatal ones of a used set, or
    /// the fatal ones that failed the set.
    #[serde(default)]
    pub writer_findings: Vec<String>,
    pub summary: Summary,
    pub errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub hooks: Vec<HookStatus>,
    pub artifacts: Vec<ArtifactCheck>,
    pub unresolved_runs: Vec<String>,
    pub last_success: Option<LastSuccess>,
    /// The repository id the state directory's journal is bound to, which
    /// `unresolved_runs` and `last_success` belong to; `null` before the first open
    /// binds it. A run that fails before its open reports this binding unverified.
    pub repository_id: Option<String>,
}

pub const STATUS_VERSION: u32 = 1;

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
            last_success: None,
            repository_id: None,
        }
    }
}

/// Names beginning with this (compared case-insensitively) are reserved in every
/// directory that holds a status file: the status lock and status temporaries live there.
/// Config load refuses a status or password file with such a name, since either would
/// replace the lock or be swept as a leftover. Only the long name is checked: a Windows
/// 8.3 alias of a reserved entry is not caught.
pub const RESERVED_PREFIX: &str = ".hodd-status.";
const LOCK_NAME: &str = ".hodd-status.lock";
const TEMP_PREFIX: &str = ".hodd-status.tmp-";
/// How long a status write waits for another writer's status lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_RETRY: Duration = Duration::from_millis(50);

/// Whether `path`'s file name is in the namespace [`RESERVED_PREFIX`] reserves.
pub fn is_reserved_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.get(..RESERVED_PREFIX.len()))
        .is_some_and(|p| p.eq_ignore_ascii_case(RESERVED_PREFIX))
}

/// Takes the status lock of `dir` (a persistent `.hodd-status.lock`, never removed),
/// retrying for [`LOCK_WAIT`] or until a console close's deadline, whichever is first.
fn lock_status_dir(dir: &Path) -> Result<File> {
    let path = dir.join(LOCK_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening status lock {}", path.display()))?;
    let give_up = Deadline::after(Instant::now(), LOCK_WAIT);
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

/// Removes status temporaries a dead writer left in `dir`. Safe only under the status
/// lock: every writer creates, publishes and cleans up its temporary while holding it, so
/// any temporary seen under the lock has no live writer. Matches exactly the name
/// [`write`] makes (prefix plus a lower-case hyphenated uuid) and only regular files.
/// Failures are logged, never returned: housekeeping does not fail the status write.
fn remove_leftover_temps(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!(
                "listing {} for leftover status temporaries: {e}",
                dir.display()
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                log::warn!(
                    "listing {} for leftover status temporaries: {e}",
                    dir.display()
                );
                continue;
            }
        };
        let name = entry.file_name();
        let is_temp = name
            .to_str()
            .and_then(|n| n.strip_prefix(TEMP_PREFIX))
            .is_some_and(|id| id.parse::<hodd_repo::RunId>().is_ok());
        if !is_temp {
            continue;
        }
        match entry.file_type() {
            Ok(t) if t.is_file() => {
                if let Err(e) = std::fs::remove_file(entry.path()) {
                    log::warn!(
                        "removing leftover status temporary {}: {e}",
                        entry.path().display()
                    );
                }
            }
            Ok(_) => {}
            Err(e) => log::warn!("inspecting {}: {e}", entry.path().display()),
        }
    }
}

/// Under the status directory's lock: sweeps leftover temporaries, then writes a temp file
/// in the same directory and durably renames it over the old one
/// (`hodd_repo::durable::replace_file`). Returns the serialized status for the event log.
pub fn write(path: &Path, status: &Status) -> Result<String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating status directory {}", dir.display()))?;
    let text = serde_json::to_string_pretty(status)
        .with_context(|| format!("serializing status for {}", path.display()))?;
    // Held until this function returns, past the temp's cleanup.
    let _lock = lock_status_dir(dir)?;
    remove_leftover_temps(dir);
    let tmp = dir.join(format!("{TEMP_PREFIX}{}", hodd_repo::RunId::random()?));
    let mut file =
        std::fs::File::create_new(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all());
    drop(file);
    let published = written
        .with_context(|| format!("writing {}", tmp.display()))
        .and_then(|()| match replace_file(&tmp, path) {
            Ok(()) => Ok(Ok(())),
            Err(ReplaceError::NotPublished(e)) => {
                Err(anyhow::Error::new(e).context(format!("replacing {}", path.display())))
            }
            Err(ReplaceError::NotDurable(e)) => Ok(Err(e)),
        });
    match published {
        Err(err) => {
            if let Err(cleanup) = std::fs::remove_file(&tmp) {
                return Err(err.context(format!(
                    "also failed to remove temporary status file {}: {cleanup}",
                    tmp.display()
                )));
            }
            Err(err)
        }
        Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!(
            "{} was replaced, but syncing status directory {} failed",
            path.display(),
            dir.display()
        ))),
        Ok(Ok(())) => Ok(text),
    }
}

/// Checks the version before decoding fields. Unknown fields within that version are ignored.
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
        "unsupported status version {} in {} (expected {})",
        header.version,
        path.display(),
        STATUS_VERSION
    );
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_roundtrip() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("status.json");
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
        assert!(v.get("vss_release").is_none());
        Ok(())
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
        let leftover = format!("{TEMP_PREFIX}00000000-0000-0000-0000-000000000000");
        let kept = [
            // Not the spelling `write` makes.
            format!("{TEMP_PREFIX}00000000000000000000000000000000"),
            format!("{TEMP_PREFIX}x"),
            ".runs.jsonl.tmp-00000000-0000-0000-0000-000000000000".to_string(),
            ".status.json.tmp-00000000-0000-0000-0000-000000000000".to_string(),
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
        let held = lock_status_dir(d.path())?;
        let s = Status::new(None, "r".into(), "a".into(), "b".into(), 0, Commit::Not);
        let err = write(&p, &s).err().context("write must fail")?;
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
    fn reserved_names_are_case_insensitive() {
        assert!(is_reserved_name(Path::new("dir/.hodd-status.lock")));
        assert!(is_reserved_name(Path::new(".HODD-Status.json")));
        assert!(!is_reserved_name(Path::new("dir/status.json")));
        assert!(!is_reserved_name(Path::new(".hodd-status")));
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
