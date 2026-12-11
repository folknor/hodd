//! `hodd.toml` (docs/design.md §4). Keys are kebab-case like rustic.
//!
//! State files (`run.lock`, `runs.jsonl`, per-run hook logs and manifests, the rustic
//! cache) live in `[backup] state-dir`, by default the config file's directory
//! (`C:\ProgramData\hodd`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hodd_source::{ExcludeRules, ExcludeSet, parse_roots};
use serde::Deserialize;

use crate::units::{TimeWindow, parse_duration, parse_size};

pub fn default_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\hodd\hodd.toml")
    } else {
        PathBuf::from("/etc/hodd/hodd.toml")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RawConfig {
    pub repository: RepositoryConfig,
    pub backup: BackupConfig,
    #[serde(default)]
    pub exclude: ExcludeConfig,
    #[serde(default, rename = "hook")]
    pub hooks: Vec<HookConfig>,
    #[serde(default)]
    pub status: StatusConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RepositoryConfig {
    /// `rest:https://...` or a local path (tests).
    pub url: String,
    pub password_file: PathBuf,
    #[serde(default)]
    pub password_format: PasswordFormat,
    /// Snapshot hostname; default: computer name, lower-case.
    pub host: Option<String>,
    /// Backend options (`timeout`, `retry`, `http-connect-timeout`, ...).
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordFormat {
    /// DPAPI machine-scope blob (Windows).
    #[default]
    Dpapi,
    /// Plain text, first line (tests only).
    Plain,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VssMode {
    #[default]
    Required,
    Preferred,
    Off,
}

/// `strict` | `lenient` | `["SqlServerWriter", ...]`, mapped to `hodd_vss::WriterPolicy`
/// in M2.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum VssWriters {
    Named(WriterPreset),
    List(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WriterPreset {
    Strict,
    Lenient,
}

impl Default for VssWriters {
    fn default() -> Self {
        Self::Named(WriterPreset::Strict)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BackupConfig {
    pub paths: Vec<String>,
    #[serde(default)]
    pub vss: VssMode,
    #[serde(default)]
    pub vss_writers: VssWriters,
    #[serde(default = "d_max_runtime")]
    pub max_runtime: String,
    #[serde(default = "d_cleanup_budget")]
    pub cleanup_budget: String,
    #[serde(default = "d_vss_cleanup")]
    pub vss_cleanup_timeout: String,
    pub no_start_after: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub state_dir: Option<PathBuf>,
}

fn d_max_runtime() -> String {
    "6h".into()
}
fn d_cleanup_budget() -> String {
    "15m".into()
}
fn d_vss_cleanup() -> String {
    "5m".into()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ExcludeConfig {
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(default)]
    pub globs: Vec<String>,
    #[serde(default)]
    pub if_present: Vec<String>,
    pub larger_than: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookWhen {
    BeforeSnapshot,
    AfterSuccess,
    AlwaysAfter,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnFailure {
    #[default]
    Abort,
    Warn,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct HookConfig {
    pub name: String,
    pub when: HookWhen,
    /// argv, never a shell string.
    pub command: Vec<String>,
    #[serde(default = "d_hook_timeout")]
    pub timeout: String,
    #[serde(default)]
    pub on_failure: OnFailure,
    #[serde(default)]
    pub manifest: bool,
}

fn d_hook_timeout() -> String {
    "1h".into()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct StatusConfig {
    /// Default: `<state-dir>/status.json`.
    pub file: Option<PathBuf>,
    /// Windows event log entry per run (M2).
    #[serde(default)]
    pub event_log: bool,
}

/// A validated hook.
#[derive(Debug, Clone)]
pub struct Hook {
    pub name: String,
    pub when: HookWhen,
    pub command: Vec<String>,
    pub timeout: Duration,
    pub on_failure: OnFailure,
    pub manifest: bool,
}

/// The validated configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub repository: RepositoryConfig,
    pub host: String,
    pub roots: Vec<PathBuf>,
    pub vss: VssMode,
    #[allow(dead_code)] // M2
    pub vss_writers: VssWriters,
    pub max_runtime: Duration,
    pub cleanup_budget: Duration,
    #[allow(dead_code)] // M2
    pub vss_cleanup_timeout: Duration,
    pub no_start_after: Option<TimeWindow>,
    pub tags: Vec<String>,
    pub excludes: ExcludeRules,
    pub hooks: Vec<Hook>,
    pub state_dir: PathBuf,
    pub status_file: PathBuf,
    #[allow(dead_code)] // M2
    pub event_log: bool,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text, path)
    }

    pub fn parse(text: &str, path: &Path) -> Result<Self> {
        let raw: RawConfig =
            toml::from_str(text).with_context(|| format!("parsing config {}", path.display()))?;
        let roots = parse_roots(&raw.backup.paths).context("[backup] paths")?;
        let max_runtime = parse_duration(&raw.backup.max_runtime).context("max-runtime")?;
        let cleanup_budget =
            parse_duration(&raw.backup.cleanup_budget).context("cleanup-budget")?;
        if cleanup_budget >= max_runtime {
            bail!("cleanup-budget must be shorter than max-runtime");
        }
        let vss_cleanup_timeout =
            parse_duration(&raw.backup.vss_cleanup_timeout).context("vss-cleanup-timeout")?;
        let no_start_after = raw
            .backup
            .no_start_after
            .as_deref()
            .map(TimeWindow::parse)
            .transpose()
            .context("no-start-after")?;
        let larger_than = raw
            .exclude
            .larger_than
            .as_deref()
            .map(parse_size)
            .transpose()
            .context("[exclude] larger-than")?;
        let excludes = ExcludeRules {
            presets: raw.exclude.presets.clone(),
            globs: raw.exclude.globs.clone(),
            if_present: raw.exclude.if_present.clone(),
            larger_than,
            system_globs: Vec::new(),
        };
        ExcludeSet::compile(&excludes).context("[exclude]")?;
        for t in &raw.backup.tags {
            if t.contains(',') || t.starts_with("hodd-run=") {
                bail!("tag `{t}`: no commas, and `hodd-run=` is reserved");
            }
        }
        let mut hooks = Vec::new();
        for h in &raw.hooks {
            if h.command.is_empty() {
                bail!("hook `{}`: empty command", h.name);
            }
            if h.name.is_empty()
                || !h
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("hook name `{}`: use [A-Za-z0-9_-]", h.name);
            }
            if hooks.iter().any(|x: &Hook| x.name == h.name) {
                bail!("hook `{}` defined twice", h.name);
            }
            hooks.push(Hook {
                name: h.name.clone(),
                when: h.when,
                command: h.command.clone(),
                timeout: parse_duration(&h.timeout)
                    .with_context(|| format!("hook `{}` timeout", h.name))?,
                on_failure: h.on_failure,
                manifest: h.manifest,
            });
        }
        let state_dir = match &raw.backup.state_dir {
            Some(d) => d.clone(),
            None => path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
        };
        let status_file = raw
            .status
            .file
            .clone()
            .unwrap_or_else(|| state_dir.join("status.json"));
        let host = raw.repository.host.clone().unwrap_or_else(default_host);
        Ok(Self {
            path: path.to_path_buf(),
            host,
            roots,
            vss: raw.backup.vss,
            vss_writers: raw.backup.vss_writers.clone(),
            max_runtime,
            cleanup_budget,
            vss_cleanup_timeout,
            no_start_after,
            tags: raw.backup.tags.clone(),
            excludes,
            hooks,
            state_dir,
            status_file,
            event_log: raw.status.event_log,
            repository: raw.repository,
        })
    }

    pub fn lock_file(&self) -> PathBuf {
        self.state_dir.join("run.lock")
    }

    pub fn journal_file(&self) -> PathBuf {
        self.state_dir.join("runs.jsonl")
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.state_dir.join("runs").join(run_id)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.state_dir.join("cache")
    }

    /// Paths as recorded in `snapshot.paths`.
    pub fn root_strings(&self) -> Vec<String> {
        self.roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }
}

/// Computer name, lower-case.
pub fn default_host() -> String {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .or_else(|| std::env::var("HOSTNAME").ok())
    };
    name.map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
[repository]
url = "rest:https://speilegg.example.ts.net:8000/db/"
password-file = 'C:\ProgramData\hodd\repo-password.dpapi'
password-format = "dpapi"
host = "db"

[backup]
paths = ['C:\', 'D:\Shares\Timpex']
vss = "required"
vss-writers = "strict"
max-runtime = "6h"
cleanup-budget = "15m"
vss-cleanup-timeout = "5m"
no-start-after = "04:00-07:00"
tags = ["hodd"]

[exclude]
presets = ["windows-system", "user-caches", "onedrive", "pst", "sql-data"]
globs = ['D:\Timpex\Temp\**']
if-present = [".nobackup"]
larger-than = "50GiB"

[[hook]]
name = "sql-copy-only"
when = "before-snapshot"
command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
           '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1']
timeout = "1h"
on-failure = "abort"
manifest = true

[status]
file = 'C:\ProgramData\hodd\status.json'
event-log = true
"#;

    #[test]
    fn design_example_parses() {
        let c = Config::parse(EXAMPLE, Path::new("/etc/hodd/hodd.toml")).unwrap();
        assert_eq!(c.host, "db");
        assert_eq!(c.roots.len(), 2);
        assert_eq!(c.max_runtime, Duration::from_secs(6 * 3600));
        assert_eq!(c.excludes.larger_than, Some(50 << 30));
        assert_eq!(c.hooks.len(), 1);
        assert!(c.hooks[0].manifest);
        assert_eq!(c.vss_writers, VssWriters::Named(WriterPreset::Strict));
        assert_eq!(c.state_dir, PathBuf::from("/etc/hodd"));
    }

    #[test]
    fn writer_list_and_errors() {
        let t = EXAMPLE.replace(
            r#"vss-writers = "strict""#,
            r#"vss-writers = ["SqlServerWriter"]"#,
        );
        let c = Config::parse(&t, Path::new("x.toml")).unwrap();
        assert_eq!(
            c.vss_writers,
            VssWriters::List(vec!["SqlServerWriter".into()])
        );

        let bad = EXAMPLE.replace(r"'D:\Shares\Timpex'", r"'C:\Users'");
        assert!(Config::parse(&bad, Path::new("x.toml")).is_err(), "overlap");
        let bad = EXAMPLE.replace("pst", "nope");
        assert!(Config::parse(&bad, Path::new("x.toml")).is_err(), "preset");
        let bad = EXAMPLE.replace("[status]", "[status]\nbogus = 1");
        assert!(
            Config::parse(&bad, Path::new("x.toml")).is_err(),
            "unknown key"
        );
        let bad = EXAMPLE.replace(r#"tags = ["hodd"]"#, r#"tags = ["hodd-run=x"]"#);
        assert!(
            Config::parse(&bad, Path::new("x.toml")).is_err(),
            "reserved tag"
        );
    }
}
