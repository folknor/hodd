//! `status.json` (docs/design.md §6.4), written atomically by the supervisor only.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::protocol::{ArtifactCheck, Summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Commit {
    Committed,
    Not,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Vss {
    Used,
    Fallback,
    Off,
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
    pub version: u32,
    pub host: String,
    pub run_id: String,
    pub started: String,
    pub finished: String,
    pub exit_code: u8,
    pub commit: Commit,
    /// `complete` | `partial` | `null`.
    pub quality: Option<crate::journal::Quality>,
    /// `ok` | `warnings` | `worker-stuck` | `vss-unfinished`.
    pub cleanup: String,
    pub snapshot_id: Option<String>,
    pub parent_id: Option<String>,
    pub vss: Vss,
    /// How the snapshot set ended: `completed` | `aborted` | `unfinished` (complete/abort
    /// did not return within `vss-cleanup-timeout`) | `left` (worker stuck, set not
    /// released) | `failed` (`required` and creation failed); absent without a set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vss_release: Option<String>,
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
}

pub const MAX_ERRORS: usize = 20;

/// Temp file in the same directory, then rename over the old one (`MoveFileExW` with
/// replace on Windows).
pub fn write(path: &Path, status: &Status) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".status.json.tmp-{}", std::process::id()));
    let mut text = serde_json::to_string_pretty(status)?;
    text.push('\n');
    {
        use std::io::Write;
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

pub fn read(path: &Path) -> Result<Status> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("status.json");
        let s = Status {
            version: 1,
            host: "db".into(),
            run_id: "r".into(),
            started: "a".into(),
            finished: "b".into(),
            exit_code: 3,
            commit: Commit::Committed,
            quality: Some(crate::journal::Quality::Partial),
            cleanup: "ok".into(),
            snapshot_id: Some("s".into()),
            parent_id: None,
            vss: Vss::Off,
            vss_release: None,
            writers: vec![],
            writer_findings: vec![],
            summary: Summary::default(),
            errors: vec!["e".into()],
            warnings: vec![],
            hooks: vec![],
            artifacts: vec![],
            unresolved_runs: vec![],
            last_success: None,
        };
        write(&p, &s).unwrap();
        write(&p, &s).unwrap();
        assert_eq!(read(&p).unwrap(), s);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["commit"], "committed");
        assert_eq!(v["quality"], "partial");
        assert_eq!(v["vss"], "off");
    }
}
