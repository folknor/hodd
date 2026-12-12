//! `status.json` (docs/design.md §6.4), written atomically by the supervisor only.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::protocol::{ArtifactCheck, Summary};
use hodd_repo::durable::{ReplaceError, replace_file};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Commit {
    Committed,
    Not,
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
    /// How the snapshot set ended: `completed` | `aborted` | `unfinished` (release could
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

/// Temp file in the same directory, then a durable rename over the old one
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
    #[expect(
        clippy::disallowed_methods,
        reason = "a fresh name so the temp never collides with a leftover"
    )]
    let tmp = dir.join(format!(".status.json.tmp-{}", uuid::Uuid::new_v4()));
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
    fn write_read_roundtrip() {
        let d = tempfile::tempdir().unwrap();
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
        write(&p, &s).unwrap();
        write(&p, &s).unwrap();
        assert_eq!(read(&p).unwrap(), s);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["commit"], "committed");
        assert_eq!(v["quality"], "partial");
        assert_eq!(v["vss"], "off");
        assert_eq!(v["version"], STATUS_VERSION);
        assert_eq!(v["cleanup"], "ok");
        assert!(v.get("vss_release").is_none());
    }

    #[test]
    fn failed_replace_removes_temporary_status() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("status.json");
        std::fs::create_dir(&p).unwrap();
        let s = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            0,
            Commit::Committed,
        );

        let err = write(&p, &s).unwrap_err();
        assert!(err.to_string().contains("replacing"), "{err:#}");
        assert!(p.is_dir());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_unknown_version_before_reading_fields() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("status.json");
        let version = STATUS_VERSION + 1;
        std::fs::write(&p, format!(r#"{{"version":{version}}}"#)).unwrap();
        let err = read(&p).unwrap_err().to_string();
        assert!(
            err.contains(&format!("unsupported status version {version}")),
            "{err}"
        );
    }
}
