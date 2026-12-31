//! `hodd.toml`. Keys are kebab-case like rustic.
//!
//! Operator-adjustable runtime settings are the typed config keys validated at load.
//! Other limits, including cleanup and polling bounds, retry backoff, buffer sizes,
//! flush thresholds and repository parallelism caps, are fixed beside the code
//! that enforces them. Tests can inject clocks or sleeps without making those
//! limits operator settings.
//!
//! Put `version = 1` at the top level before any table. Bump the supported format
//! version when a change to the config contract would cause an old file to be misread.
//! The new hodd must refuse old versions, or accept a range if a future change
//! preserves compatibility with older files.
//!
//! State files (the run lock, the journal, per-run hook logs and manifests, the
//! repository cache; `state.rs` owns the layout) live in `[backup] state-dir`, by default
//! the config file's directory (`C:\ProgramData\hodd`). Load refuses a status, password
//! or HTTP password file that would collide with that layout, each other or the config file. Relative file paths and local repository paths resolve
//! against the config directory. A hook executable with a separator resolves the same
//! way. Bare programs use the platform search and hook arguments pass through verbatim.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hodd_source::{ExcludeRules, Roots, ValidatedExcludes, parse_roots};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::hooks::HookCommand;
use crate::protocol::tags;
use crate::repo::{RepoTarget, local_path, rest_url};
use crate::rest::{RestOptions, RestTarget, UrlCredentials};
use crate::state::{self, Layout, StateDir};
use crate::units::{TimeWindow, parse_duration, parse_size};

const SUPPORTED_VERSIONS: [i64; 1] = [1];

pub fn default_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\hodd\hodd.toml")
    } else {
        PathBuf::from("/etc/hodd/hodd.toml")
    }
}

#[derive(Deserialize)]
struct ConfigVersion {
    version: Option<toml::Value>,
}

// Lightweight commands project just the fields they use. The TOML and format version
// must still be valid, but unrelated backup settings can be under repair.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct StateLocation {
    state_dir: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
struct StatusLocation {
    file: Option<PathBuf>,
}

#[derive(Deserialize)]
struct StatusPaths {
    #[serde(default)]
    backup: StateLocation,
    #[serde(default)]
    status: StatusLocation,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PasswordSettings {
    password_file: PathBuf,
    #[serde(default)]
    password_format: PasswordFormat,
    #[serde(flatten)]
    http: HttpSettings,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct HttpSettings {
    http_user: Option<String>,
    http_password_file: Option<PathBuf>,
}

impl HttpSettings {
    /// The one reading of the two keys, for every loader: a loader that skipped them would
    /// send requests without credentials.
    fn resolve(self, dir: &Path) -> Result<Option<HttpLogin>> {
        let (user, file) = match (self.http_user, self.http_password_file) {
            (None, None) => return Ok(None),
            (Some(user), Some(file)) => (user, file),
            _ => bail!("[repository] http-user and http-password-file must be set together"),
        };
        // Basic authentication ends the user name at the first colon.
        if user.is_empty() || user.contains(':') {
            bail!("[repository] http-user must not be empty or contain a colon");
        }
        let file = resolve_config_path(dir, &file).context("[repository] http-password-file")?;
        Ok(Some(HttpLogin {
            user,
            password_file: state::normalize(&file),
        }))
    }
}

#[derive(Deserialize)]
struct PasswordConfig {
    #[serde(flatten)]
    paths: StatusPaths,
    repository: PasswordRepository,
}

#[derive(Deserialize)]
struct PasswordRepository {
    /// Only read to check that a separate HTTP login can be used with it.
    url: Option<String>,
    #[serde(flatten)]
    password: PasswordSettings,
}

#[derive(Deserialize)]
struct SnapshotConfig {
    repository: SnapshotRepository,
}

#[derive(Deserialize)]
struct SnapshotRepository {
    url: String,
    #[serde(flatten)]
    password: PasswordSettings,
    #[serde(default)]
    options: toml::Table,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawConfig {
    // The version gate has checked the value. Keep the key for derived test configs.
    #[serde(deserialize_with = "read_gated_version")]
    version: i64,
    repository: RawRepositoryConfig,
    backup: BackupConfig,
    #[serde(default)]
    exclude: ExcludeConfig,
    #[serde(default, rename = "hook")]
    hooks: Vec<HookConfig>,
    #[serde(default)]
    status: StatusConfig,
}

fn read_gated_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(SUPPORTED_VERSIONS[0])
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawRepositoryConfig {
    /// `rest:https://...` or a local path (tests).
    pub url: String,
    pub password_file: PathBuf,
    /// The format of `password-file` and `http-password-file`.
    #[serde(default)]
    pub password_format: PasswordFormat,
    /// HTTP Basic credentials kept out of `url`: set together, and never beside URL
    /// userinfo, which is the older way to give them.
    http_user: Option<String>,
    http_password_file: Option<PathBuf>,
    /// Snapshot hostname; default: the machine's host name, lower-case, resolved only by
    /// the commands that need it (`Config::snapshot_host`).
    pub host: Option<String>,
    /// Backend options are quoted strings in TOML. A local repository accepts no options.
    #[serde(default)]
    options: toml::Table,
}

#[derive(Debug, Clone)]
pub struct RepositoryConfig {
    /// Without the HTTP password when that has its own file, so it is private: only
    /// [`Self::unlock`] hands out a target to connect to.
    target: RepoTarget,
    url_holds_password: bool,
    pub password_file: PathBuf,
    pub password_format: PasswordFormat,
    pub http: Option<HttpLogin>,
    pub host: Option<String>,
}

/// HTTP Basic credentials whose password is in a file of its own.
#[derive(Debug, Clone)]
pub struct HttpLogin {
    pub user: String,
    pub password_file: PathBuf,
}

/// A repository's target and password with every secret read from its file.
pub struct Unlocked {
    pub target: RepoTarget,
    pub password: Zeroizing<Vec<u8>>,
}

/// Where `password set` writes.
#[derive(Debug, PartialEq, Eq)]
pub struct PasswordFiles {
    pub repository: PathBuf,
    pub http: Option<PathBuf>,
    pub format: PasswordFormat,
}

impl RepositoryConfig {
    /// Reads the password files.
    pub fn unlock(&self) -> Result<Unlocked> {
        let password = crate::password::load(&self.password_file, self.password_format)?;
        let target = match (&self.target, &self.http) {
            (RepoTarget::Rest(target), Some(http)) => {
                let secret = crate::password::load(&http.password_file, self.password_format)?;
                let target = target
                    .clone()
                    .authorize(&http.user, &secret)
                    .with_context(|| {
                        format!("HTTP password file {}", http.password_file.display())
                    })?;
                RepoTarget::Rest(target)
            }
            (target, _) => target.clone(),
        };
        Ok(Unlocked { target, password })
    }

    /// The repository's location as shown to people, never with credentials.
    pub fn location(&self) -> impl std::fmt::Display + '_ {
        &self.target
    }

    /// `None` for a local repository.
    pub fn rest_options(&self) -> Option<&RestOptions> {
        match &self.target {
            RepoTarget::Rest(target) => Some(target.options()),
            RepoTarget::Local(_) => None,
        }
    }

    pub fn url_holds_password(&self) -> bool {
        self.url_holds_password
    }

    /// Every configured secret file.
    pub fn secret_files(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.password_file.as_path())
            .chain(self.http.iter().map(|http| http.password_file.as_path()))
    }
}

/// The quoted option values accepted in hodd.toml.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawRestOptions {
    timeout: Option<String>,
    http_connect_timeout: Option<String>,
    retry: Option<String>,
}

fn resolve_rest_options(table: toml::Table) -> Result<RestOptions> {
    let raw: RawRestOptions = toml::Value::Table(table).try_into()?;
    let defaults = RestOptions::default();
    let retry = match raw.retry.as_deref() {
        None | Some("default") => defaults.retry,
        Some("false" | "off") => 0,
        Some(value) => value
            .parse()
            .with_context(|| format!("invalid value `{value}` for option `retry`"))?,
    };
    Ok(RestOptions {
        retry,
        timeout: raw
            .timeout
            .as_deref()
            .map(|value| {
                parse_duration(value)
                    .with_context(|| format!("invalid value `{value}` for option `timeout`"))
            })
            .transpose()?
            .unwrap_or(defaults.timeout),
        http_connect_timeout: raw
            .http_connect_timeout
            .as_deref()
            .map(|value| {
                parse_duration(value).with_context(|| {
                    format!("invalid value `{value}` for option `http-connect-timeout`")
                })
            })
            .transpose()?,
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordFormat {
    /// DPAPI machine-scope blob (Windows). The decrypted UTF-8 text is normalised as a
    /// UTF-8 plain file is: a leading BOM is stripped, surrounding whitespace trimmed
    /// (Go's `strings.TrimSpace`) and interior newlines kept.
    #[default]
    Dpapi,
    /// Restic-style plain text, used by the integration tests. Trims surrounding whitespace and
    /// keeps interior newlines.
    Plain,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum VssMode {
    #[default]
    Required,
    Preferred,
    Off,
}

/// `strict` | `lenient` | `["SqlServerWriter", ...]`, mapped to `hodd_vss::WriterPolicy`
/// by `vss::writer_policy`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum VssWriters {
    Named(WriterPreset),
    List(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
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

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BackupConfig {
    /// Backup roots. See hodd_source::Roots for syntax and overlap checks.
    pub paths: Vec<String>,
    #[serde(default)]
    pub vss: VssMode,
    #[serde(default)]
    pub vss_writers: VssWriters,
    /// Run budget for deadline-aware work, including hooks and VSS cleanup.
    #[serde(
        default = "d_max_runtime",
        deserialize_with = "deserialize_positive_duration",
        serialize_with = "serialize_duration"
    )]
    pub max_runtime: Duration,
    /// Portion of max-runtime reserved for cleanup after the worker stops.
    #[serde(
        default = "d_cleanup_budget",
        deserialize_with = "deserialize_positive_duration",
        serialize_with = "serialize_duration"
    )]
    pub cleanup_budget: Duration,
    /// Maximum wait for VSS completion or abort, also bounded by the run deadline.
    #[serde(
        default = "d_vss_cleanup",
        deserialize_with = "deserialize_positive_duration",
        serialize_with = "serialize_duration"
    )]
    pub vss_cleanup_timeout: Duration,
    /// Daily maintenance window in the system time zone, checked even on manual runs.
    pub no_start_after: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub state_dir: Option<PathBuf>,
}

fn d_max_runtime() -> Duration {
    Duration::from_secs(6 * 3600)
}
fn d_cleanup_budget() -> Duration {
    Duration::from_secs(15 * 60)
}
pub(crate) fn d_vss_cleanup() -> Duration {
    Duration::from_secs(5 * 60)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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

crate::status::display_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
    pub enum HookWhen {
        BeforeSnapshot => "before-snapshot",
        AfterSuccess => "after-success",
        AlwaysAfter => "always-after",
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnFailure {
    #[default]
    Abort,
    Warn,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct HookConfig {
    pub name: String,
    pub when: HookWhen,
    /// argv, never a shell string.
    pub command: Vec<String>,
    /// A cap, not a promise: the time actually left is decided at spawn (the soft
    /// deadline before the snapshot, max-runtime after it), so a timeout longer than
    /// max-runtime is valid and simply never reached.
    #[serde(
        default = "d_hook_timeout",
        deserialize_with = "deserialize_positive_duration",
        serialize_with = "serialize_duration"
    )]
    pub timeout: Duration,
    #[serde(default)]
    pub on_failure: OnFailure,
    #[serde(default)]
    /// Before-snapshot only. Requires a manifest for this run at `HODD_MANIFEST`.
    /// A failure under `on-failure = "warn"` lets the run continue as partial.
    pub manifest: bool,
}

fn d_hook_timeout() -> Duration {
    Duration::from_secs(3600)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct StatusConfig {
    /// Defaults to `<state-dir>/status.json`. Configs targeting the same status file
    /// must use the same state directory so they serialize writes under the same run lock,
    /// and so the same repository: a state directory's journal is bound to one.
    pub file: Option<PathBuf>,
    /// Windows event log entry per run.
    #[serde(default)]
    pub event_log: bool,
}

/// A validated hook.
#[derive(Debug, Clone)]
pub struct Hook {
    pub name: String,
    pub when: HookWhen,
    pub command: HookCommand,
    pub timeout: Duration,
    pub on_failure: OnFailure,
    pub manifest: bool,
}

/// The roots after [`ValidatedRoots::new`]: in
/// on-disk spelling where it could be read, in `Roots` form, and with no overlap among
/// the identities the alias check could inspect (incomplete checks were warned about).
/// VSS, parent selection, the worker job and before-snapshot hook manifests take this,
/// never the configured `Roots`.
/// The job carries only the inner `Roots`: a receiver cannot re-establish the alias check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRoots(Roots);

impl ValidatedRoots {
    pub fn new(roots: &Roots, mut warn: impl FnMut(String)) -> Result<Self> {
        let roots = hodd_source::canonical_roots(roots)?;
        for skipped in hodd_source::check_aliases(&roots)? {
            warn(skipped.to_string());
        }
        Ok(Self(roots))
    }

    /// Unit tests whose providers never look at the roots.
    #[cfg(test)]
    pub(crate) fn unchecked(roots: Roots) -> Self {
        Self(roots)
    }

    #[must_use]
    pub fn roots(&self) -> &Roots {
        &self.0
    }

    #[must_use]
    pub fn as_paths(&self) -> &[PathBuf] {
        self.0.as_paths()
    }
}

/// The validated configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    // The check-config JSON report exposes the validated version.
    pub version: i64,
    pub repository: RepositoryConfig,
    pub roots: Roots,
    pub vss: VssMode,
    pub vss_writers: VssWriters,
    pub max_runtime: Duration,
    pub cleanup_budget: Duration,
    pub vss_cleanup_timeout: Duration,
    pub no_start_after: Option<TimeWindow>,
    pub tags: Vec<String>,
    /// Configured tags left out of `tags`; `check-config` warns about them.
    pub ignored_tags: Vec<String>,
    /// The configured rules without host inputs; callers clone `rules()` to add them.
    pub excludes: ValidatedExcludes,
    pub hooks: Vec<Hook>,
    /// The configured spelling. A backup takes its paths from the run lock's resolved one.
    pub state: StateDir,
    /// `[status] file`; `None` puts the status file in the state directory.
    pub status_override: Option<PathBuf>,
    pub event_log: bool,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(&read_config(path)?, path)
    }

    pub fn locate_status(path: &Path) -> Result<PathBuf> {
        let (path, config): (_, StatusPaths) = load_fields(path)?;
        let (state, status) = resolve_status_paths(
            &path,
            config.backup.state_dir.as_deref(),
            config.status.file.as_deref(),
        )?;
        Ok(status.unwrap_or_else(|| state.default_status()))
    }

    pub fn locate_passwords(path: &Path) -> Result<PasswordFiles> {
        let (path, config): (_, PasswordConfig) = load_fields(path)?;
        let (state, status) = resolve_status_paths(
            &path,
            config.paths.backup.state_dir.as_deref(),
            config.paths.status.file.as_deref(),
        )?;
        let dir = config_directory(&path)?;
        let PasswordRepository { url, password } = config.repository;
        let format = password.password_format;
        let http = password.http.resolve(dir)?;
        let http = http.map(|http| http.password_file);
        // Otherwise the password would be stored for a config that no backup can load.
        if http.is_some() {
            let url = url.context("[repository] http-user and http-password-file need a url")?;
            _ = url_credentials(&url, true)?;
        }
        let password = resolve_password_path(dir, &password.password_file)?;
        // Password setup writes to disk, so check the same collisions as a backup.
        Layout::new(
            &state,
            status.as_deref().unwrap_or(&state.default_status()),
            &password,
            http.as_deref(),
            &path,
        )
        .check()?;
        Ok(PasswordFiles {
            repository: password,
            http,
            format,
        })
    }

    pub fn load_snapshot_repository(path: &Path) -> Result<RepositoryConfig> {
        let (path, config): (_, SnapshotConfig) = load_fields(path)?;
        let repository = config.repository;
        let dir = config_directory(&path)?;
        let password_file = resolve_password_path(dir, &repository.password.password_file)?;
        let http = repository.password.http.resolve(dir)?;
        let (target, url_holds_password) =
            resolve_repository(dir, &repository.url, repository.options, http.is_some())?;
        Ok(RepositoryConfig {
            target,
            url_holds_password,
            password_file,
            password_format: repository.password.password_format,
            http,
            host: None,
        })
    }

    pub fn parse(text: &str, path: &Path) -> Result<Self> {
        let path = absolute_config_path(path)?;
        Self::from_raw(read_raw(text, &path)?, path)
    }

    fn from_raw(mut raw: RawConfig, path: PathBuf) -> Result<Self> {
        let config_dir = config_directory(&path)?;
        let roots = parse_roots(&raw.backup.paths).context("[backup] paths")?;
        let max_runtime = raw.backup.max_runtime;
        // register-task.ps1 reads the rounded limit, including the margin, as an Int32.
        if i32::try_from(crate::supervisor::task_time_limit_minutes(max_runtime)).is_err() {
            bail!("max-runtime exceeds the supported task time limit");
        }
        if Instant::now().checked_add(max_runtime).is_none() {
            bail!("max-runtime exceeds the supported monotonic deadline");
        }
        let cleanup_budget = raw.backup.cleanup_budget;
        if cleanup_budget >= max_runtime {
            bail!("cleanup-budget must be shorter than max-runtime");
        }
        // The VSS timeout caps one wait. Actual release time and worker reap time
        // determine the remaining after-hook budget, regardless of the two configured caps.
        // It is deliberately not compared with cleanup-budget: that budget only moves the
        // soft deadline earlier, and completion and abort share one release path whose wait
        // is clamped to what is left of max-runtime. An early finish leaves more than the
        // budget, a late worker reap less, so neither ordering of the two is wrong.
        let vss_cleanup_timeout = raw.backup.vss_cleanup_timeout;
        // Writer names and class IDs are checked against the live VSS inventory, which
        // only a VSS session on the backup host can read: `vss-test` is that probe, and
        // check-config does not open one.
        if let VssWriters::List(names) = &raw.backup.vss_writers
            && names.iter().any(|name| name.trim().is_empty())
        {
            bail!("vss-writers entries must be nonblank");
        }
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
            host_paths: Default::default(),
        };
        let excludes = ValidatedExcludes::try_from(excludes).context("[exclude]")?;
        let mut kept_tags = Vec::new();
        let mut ignored_tags = Vec::new();
        for t in &raw.backup.tags {
            // Tags are stored literally, so a padded tag is kept as written; only one
            // with no text is refused.
            if t.trim().is_empty() {
                bail!("tags must not be empty or blank");
            }
            if t.contains(',') {
                bail!("tag `{t}` must not contain commas");
            }
            // Reserved, but ignored rather than refused: configs that list it have always
            // loaded, and refusing one would stop that server's backups at an upgrade. It
            // never had an effect either, since the archiver sets or removes the tag by
            // its own count of unrepaired trees.
            if t == hodd_repo::UNREPAIRED_TREES_TAG {
                ignored_tags.push(t.clone());
                continue;
            }
            // Config owns this gate before the supervisor adds run metadata.
            if tags::is_reserved(t) {
                bail!("tag `{t}` is reserved");
            }
            kept_tags.push(t.clone());
        }
        let mut hooks = Vec::new();
        for h in &raw.hooks {
            // Checked before path resolution, which would turn "" into the config directory.
            let Some((program, args)) = h.command.split_first().filter(|(p, _)| !p.is_empty())
            else {
                bail!("hook `{}`: empty command", h.name);
            };
            if h.name.is_empty()
                || !h
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("hook name `{}`: use [A-Za-z0-9_-]", h.name);
            }
            // The name is a file stem in the run directory (`<name>.log`): a DOS device
            // name would open the device, and names that differ only in letter case are
            // one file on NTFS. The allowed alphabet is ASCII, so ASCII folding is exact.
            if hodd_vss::path::is_reserved_name(&h.name.encode_utf16().collect::<Vec<_>>()) {
                bail!("hook name `{}` is a reserved DOS device name", h.name);
            }
            if crate::state::RunDir::reserves_hook_name(&h.name) {
                bail!(
                    "hook name `{}` is reserved: the run's own log uses it",
                    h.name
                );
            }
            if hooks
                .iter()
                .any(|x: &Hook| x.name.eq_ignore_ascii_case(&h.name))
            {
                bail!("hook `{}` defined twice", h.name);
            }
            // Manifest artifacts are checked by the worker in the committed snapshot,
            // which only before-snapshot hooks can feed.
            if h.manifest && h.when != HookWhen::BeforeSnapshot {
                bail!(
                    "hook `{}`: manifest = true needs when = \"before-snapshot\"",
                    h.name
                );
            }
            let executable = Path::new(program);
            // Bare program names use the platform's executable search. Files may be
            // provisioned by the time a hook runs, and spawn failures follow on-failure.
            // Whether the program exists is decided at spawn and nowhere earlier: Windows
            // may pick an `.exe` sibling of the named path, and the task account's view of
            // the filesystem and search path is not the caller's, so a load-time or
            // check-config probe would answer a different question.
            let program = if !executable.is_absolute()
                && (!matches!(executable.components().next(), Some(Component::Normal(_)))
                    || program.contains(['/', '\\']))
            {
                let resolved = resolve_config_path(config_dir, executable)
                    .with_context(|| format!("hook `{}` executable", h.name))?;
                resolved.into_os_string().into_string().map_err(|_| {
                    anyhow::anyhow!("hook `{}` executable path is not UTF-8", h.name)
                })?
            } else {
                program.clone()
            };
            let command = HookCommand::new(program, args.to_vec())
                .with_context(|| format!("hook `{}`", h.name))?;
            // The other arguments belong to the executable. Hooks are capped by
            // the remaining run budget at spawn time.
            hooks.push(Hook {
                name: h.name.clone(),
                when: h.when,
                command,
                timeout: h.timeout,
                on_failure: h.on_failure,
                manifest: h.manifest,
            });
        }
        let (state, status_override) = resolve_status_paths(
            &path,
            raw.backup.state_dir.as_deref(),
            raw.status.file.as_deref(),
        )?;
        raw.repository.password_file =
            resolve_password_path(config_dir, &raw.repository.password_file)?;
        let http = HttpSettings {
            http_user: raw.repository.http_user.take(),
            http_password_file: raw.repository.http_password_file.take(),
        }
        .resolve(config_dir)?;
        Layout::new(
            &state,
            status_override
                .as_deref()
                .unwrap_or(&state.default_status()),
            &raw.repository.password_file,
            http.as_ref().map(|http| http.password_file.as_path()),
            &path,
        )
        .check()?;
        let RawRepositoryConfig {
            url,
            password_file,
            password_format,
            host: configured_host,
            options,
            ..
        } = raw.repository;
        let (target, url_holds_password) =
            resolve_repository(config_dir, &url, options, http.is_some())?;
        if let Some(host) = &configured_host {
            let canonical = canonical_host(host);
            if canonical.is_empty() {
                bail!(
                    "[repository] host: must not be empty; omit it to use the machine's host name"
                );
            }
            // The host selects the parent chain, so it is refused rather than folded: a
            // silent fold could pick up a lineage another spelling already started.
            if *host != canonical {
                bail!(
                    "[repository] host `{host}`: write it as `{canonical}` (trimmed, lower-case, like the machine-name default)"
                );
            }
        }
        Ok(Self {
            path,
            version: raw.version,
            roots,
            vss: raw.backup.vss,
            vss_writers: raw.backup.vss_writers.clone(),
            max_runtime,
            cleanup_budget,
            vss_cleanup_timeout,
            no_start_after,
            tags: kept_tags,
            ignored_tags,
            excludes,
            hooks,
            state,
            status_override,
            event_log: raw.status.event_log,
            repository: RepositoryConfig {
                target,
                url_holds_password,
                password_file,
                password_format,
                http,
                host: configured_host,
            },
        })
    }

    /// The status file: `[status] file`, else `status.json` in `state`, which is the
    /// configured state directory for commands without the run lock and the lock's
    /// resolved one for a backup.
    pub fn status_file(&self, state: &StateDir) -> PathBuf {
        self.status_override
            .clone()
            .unwrap_or_else(|| state.default_status())
    }

    /// Every path this config names or implies, with its local repository.
    fn layout(&self) -> Layout {
        let http = self.repository.http.as_ref();
        let layout = Layout::new(
            &self.state,
            &self.status_file(&self.state),
            &self.repository.password_file,
            http.map(|http| http.password_file.as_path()),
            &self.path,
        );
        match &self.repository.target {
            RepoTarget::Local(path) => layout.with_local_repository(path),
            RepoTarget::Rest(_) => layout,
        }
    }

    /// Resolve on-disk spelling and reject overlapping roots, including filesystem aliases.
    /// Report incomplete identity checks as warnings, as some roots may be unavailable.
    pub fn validated_roots(&self, warn: impl FnMut(String)) -> Result<ValidatedRoots> {
        ValidatedRoots::new(&self.roots, warn)
    }

    /// The snapshot host: `[repository] host`, else the machine's host name, lower-case.
    /// Parsing never reads it, so commands that do not stamp or select snapshots (status,
    /// snapshots, password, vss-test) work on a machine whose name cannot be read. The
    /// host selects the parent chain, so a lookup failure is an error, never a placeholder.
    pub fn snapshot_host(&self) -> Result<String> {
        if let Some(host) = &self.repository.host {
            return Ok(host.clone());
        }
        let name =
            crate::platform::machine_host_name().context("reading the machine's host name")?;
        let name = canonical_host(&name);
        if name.is_empty() {
            bail!("the machine's host name is empty; set [repository] host");
        }
        Ok(name)
    }
}

fn read_config(path: &Path) -> Result<String> {
    // The local administrator provisions this file, so read it whole and uncapped.
    std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))
}

fn load_fields<T: DeserializeOwned>(path: &Path) -> Result<(PathBuf, T)> {
    let text = read_config(path)?;
    let path = absolute_config_path(path)?;
    let config = read_fields(&text, &path)?;
    Ok((path, config))
}

fn config_directory(path: &Path) -> Result<&Path> {
    path.parent().context("config path has no parent directory")
}

fn resolve_status_paths(
    path: &Path,
    state_dir: Option<&Path>,
    status_file: Option<&Path>,
) -> Result<(StateDir, Option<PathBuf>)> {
    let dir = config_directory(path)?;
    // Use the normalized spelling that the layout check compares.
    let state = StateDir::new(state::normalize(
        &state_dir
            .map(|state| resolve_config_path(dir, state))
            .transpose()
            .context("[backup] state-dir")?
            .unwrap_or_else(|| dir.to_path_buf()),
    ));
    let status = status_file
        .map(|file| resolve_config_path(dir, file).map(|f| state::normalize(&f)))
        .transpose()
        .context("[status] file")?;
    Ok((state, status))
}

fn resolve_password_path(dir: &Path, file: &Path) -> Result<PathBuf> {
    let file = resolve_config_path(dir, file).context("[repository] password-file")?;
    Ok(state::normalize(&file))
}

/// What the repository URL's userinfo holds. Refuses a separate HTTP login beside it, or
/// for a local repository.
fn url_credentials(url: &str, separate_login: bool) -> Result<UrlCredentials> {
    let Some(rest) = rest_url(url) else {
        if separate_login {
            bail!(
                "[repository] http-user and http-password-file need a `rest:` url; a local repository has no HTTP login"
            );
        }
        return Ok(UrlCredentials::None);
    };
    let in_url = UrlCredentials::of(rest).context("[repository] url")?;
    if separate_login && in_url != UrlCredentials::None {
        bail!(
            "[repository] url: remove its user name and password; http-user and http-password-file give them"
        );
    }
    Ok(in_url)
}

/// The target, and whether its URL holds an HTTP password. `separate_login` says that
/// HTTP credentials are configured apart from the URL.
fn resolve_repository(
    dir: &Path,
    url: &str,
    options: toml::Table,
    separate_login: bool,
) -> Result<(RepoTarget, bool)> {
    let in_url = url_credentials(url, separate_login)?;
    if let Some(url) = rest_url(url) {
        let options = resolve_rest_options(options).context("[repository.options]")?;
        let target = RestTarget::new(url, options).context("[repository] url")?;
        return Ok((RepoTarget::Rest(target), in_url == UrlCredentials::Password));
    }
    let local = Path::new(local_path(url).context("[repository] url")?);
    if let Some(key) = options.keys().next() {
        bail!("[repository.options] a local repository does not accept option `{key}`");
    }
    let path = resolve_config_path(dir, local).context("[repository] url")?;
    Ok((RepoTarget::Local(path), false))
}

fn absolute_config_path(path: &Path) -> Result<PathBuf> {
    // Keep the non-verbatim Windows spelling so joined paths still recognize '/'.
    std::path::absolute(path).with_context(|| format!("resolving config {}", path.display()))
}

/// The version gate, then this release's schema.
fn read_raw(text: &str, path: &Path) -> Result<RawConfig> {
    read_fields(text, path)
}

fn read_fields<T: DeserializeOwned>(text: &str, path: &Path) -> Result<T> {
    // TOML's rendered errors include source excerpts. An inline table or malformed
    // URL line can contain REST credentials, so report the location and reason only.
    let parse_error = |error: toml::de::Error| {
        let line = error.span().map(|span| {
            1 + text
                .bytes()
                .take(span.start)
                .filter(|&c| c == b'\n')
                .count()
        });
        let reason = error.message();
        match line {
            Some(line) => anyhow!("parsing config {} at line {line}: {reason}", path.display()),
            None => anyhow!("parsing config {}: {reason}", path.display()),
        }
    };
    // Read the version before applying the requested schema.
    let header: ConfigVersion = toml::from_str(text).map_err(parse_error)?;
    let Some(version) = header.version else {
        bail!(
            "config {} is missing a top-level version; add `version = {}` before any table",
            path.display(),
            SUPPORTED_VERSIONS[0]
        );
    };
    if !version
        .as_integer()
        .is_some_and(|v| SUPPORTED_VERSIONS.contains(&v))
    {
        let supported = SUPPORTED_VERSIONS.map(|v| v.to_string()).join(", ");
        let version = version
            .as_integer()
            .map_or_else(|| "a non-integer".to_owned(), |version| version.to_string());
        bail!(
            "config {} was written for a different hodd: unsupported version {version}; this hodd supports config versions: {supported}",
            path.display()
        );
    }
    toml::from_str(text).map_err(parse_error)
}

/// The one spelling of a snapshot host: trimmed and lower-case. The machine-name default
/// is folded into it; a configured host must already be in it.
fn canonical_host(host: &str) -> String {
    host.trim().to_lowercase()
}

/// The repository password file of a derived test config, beside it. The name says
/// nothing about the format, which the test config inherits from production.
pub const TEST_PASSWORD_FILE: &str = "repository-password";
/// The HTTP password file of a derived test config that has an HTTP login, likewise.
pub const TEST_HTTP_PASSWORD_FILE: &str = "http-password";

/// What a test config changes about the production one it is derived from.
pub struct TestProfile {
    /// The test repository. It must not be the production repository's endpoint, or hold a
    /// login: it arrives on a command line, which other processes can read.
    pub repository_url: String,
    /// The user name of the test server's HTTP login, whose password file is
    /// [`TEST_HTTP_PASSWORD_FILE`]. `None` for a server without one.
    pub http_user: Option<String>,
    /// Replacement backup roots. When set, the production `[exclude]` table is dropped
    /// whole before `extra_excludes` are added: its rules were written for other roots.
    pub paths: Vec<String>,
    /// Globs added to the test config's excludes, for the test's own private inputs.
    pub extra_excludes: Vec<String>,
    /// Replacement VSS mode, for a test that must prove a shadow copy whatever
    /// production allows.
    pub vss: Option<VssMode>,
}

/// Derives a test config from the production config `text` read from `source`, to be
/// written at `output`. The production config is validated first, from the same text.
/// The test config keeps the production roots (unless replaced), excludes, host,
/// repository options, tags, durations and VSS policy, and changes only what a test run
/// must not share with production: the repository, its password file (named
/// [`TEST_PASSWORD_FILE`] beside the output), the HTTP login (production's is not for the
/// test repository, which gets the profile's or none), the state directory (the output's
/// directory), the status file (its default in that directory). It drops every hook, the
/// maintenance window and the event log entry. The result is parsed again as the config
/// at `output`, so a key this release no longer accepts fails here.
///
/// The guard for a REST repository is endpoint equality: the same scheme, host, effective
/// port and path, with the trailing slash the backend adds (userinfo, query and fragment
/// ignored, nothing decoded). A different endpoint that reaches the same storage (a DNS
/// alias, a proxy, a local directory also served over REST) is not detected; a dedicated
/// test repository remains the caller's precondition.
///
/// The guard for paths, a local repository's among them, is [`Layout::check_apart`]:
/// neither config's files may be in the way of the other's, as a test config in
/// production's cache or run directories would be, also through the links there are now. The
/// existing part of each of those paths therefore has to resolve: production's drives must
/// be there, and the caller must be able to look up its files.
pub fn derive_test_config(
    text: &str,
    source: &Path,
    output: &Path,
    profile: &TestProfile,
) -> Result<String> {
    // `Path` drops a trailing separator or `.`, with which the name is a directory's.
    let written = output.as_os_str().as_encoded_bytes();
    if !output
        .file_name()
        .is_some_and(|name| written.ends_with(name.as_encoded_bytes()))
    {
        bail!("{} does not name a file", output.display());
    }
    let source = absolute_config_path(source)?;
    let output = absolute_config_path(output)?;
    let mut raw = read_raw(text, &source)?;
    let production =
        Config::from_raw(raw.clone(), source.clone()).context("the production config")?;

    if let Some(url) = rest_url(&profile.repository_url)
        && UrlCredentials::of(url).context("the test repository")? != UrlCredentials::None
    {
        bail!(
            "the test repository's url must not hold a user name or password: name the user with --http-user and store the password with `hodd password set --http`"
        );
    }
    let same_backend = rest_url(&profile.repository_url).is_some()
        == matches!(production.repository.target, RepoTarget::Rest(_));
    if !same_backend && !raw.repository.options.is_empty() {
        bail!(
            "the production [repository.options] belong to another backend type than the test repository's; use a test repository of the same type"
        );
    }
    raw.repository.url = profile.repository_url.clone();
    raw.repository.password_file = PathBuf::from(TEST_PASSWORD_FILE);
    raw.repository.http_user = profile.http_user.clone();
    raw.repository.http_password_file = profile
        .http_user
        .as_ref()
        .map(|_| PathBuf::from(TEST_HTTP_PASSWORD_FILE));
    raw.backup.state_dir = Some(PathBuf::from("."));
    raw.backup.no_start_after = None;
    if let Some(vss) = profile.vss {
        raw.backup.vss = vss;
    }
    if !profile.paths.is_empty() {
        raw.backup.paths = profile.paths.clone();
        raw.exclude = ExcludeConfig::default();
    }
    let mut globs = profile.extra_excludes.clone();
    globs.append(&mut raw.exclude.globs);
    raw.exclude.globs = globs;
    raw.hooks.clear();
    raw.status = StatusConfig::default();

    let derived_text = toml::to_string(&raw).context("writing the test config")?;
    let derived = Config::parse(&derived_text, &output).context("the derived test config")?;
    let output_dir = output
        .parent()
        .context("test config path has no parent directory")?;
    // The edits above name keys by field, so these hold unless the schema itself moved.
    if derived.state.path() != state::normalize(output_dir)
        || !derived.hooks.is_empty()
        || derived.no_start_after.is_some()
        || derived.event_log
        || derived.status_override.is_some()
    {
        bail!("the derived test config does not have the test profile's shape");
    }
    if let (RepoTarget::Rest(test), RepoTarget::Rest(production)) =
        (&derived.repository.target, &production.repository.target)
        && test.base() == production.base()
    {
        bail!("the test repository is the production repository's endpoint");
    }
    // The test config is written in its state directory, which is lexically normalized.
    // After a link, `..` in the output names another directory, and a later command given
    // the output as its config would read what is there.
    if !state::same_place(output_dir, derived.state.path())? {
        bail!(
            "{}: `..` after a link names another directory than it reads; write the output without it",
            output.display()
        );
    }
    // Production's files may not exist yet, so an empty output directory proves nothing.
    derived.layout().check_apart(&production.layout())?;
    Ok(format!(
        "# Derived by `hodd derive-test-config` from {}. Do not edit; derive it again.\n{derived_text}",
        source.display()
    ))
}

fn serialize_duration<S: Serializer>(
    duration: &Duration,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // Durations are whole seconds (`parse_duration`), so this reads back unchanged.
    serializer.serialize_str(&format!("{}s", duration.as_secs()))
}

/// Resolve a configured file or directory against the config directory.
fn resolve_config_path(config_dir: &Path, path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
        bail!(
            "use a fully qualified or config-relative path: {}",
            path.display()
        );
    }
    Ok(config_dir.join(path))
}

fn deserialize_positive_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    let duration = parse_duration(&value).map_err(serde::de::Error::custom)?;
    if duration.is_zero() {
        return Err(serde::de::Error::custom(
            "duration must be greater than zero",
        ));
    }
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Root spellings in the grammar of the host the tests run on: a Windows-shaped root
    /// is refused off Windows.
    #[cfg(windows)]
    macro_rules! root {
        (a) => {
            r"C:\"
        };
        (b) => {
            r"D:\Shares\Data"
        };
        (under_a) => {
            r"C:\Users"
        };
        (fixture) => {
            r"C:\fixture"
        };
    }
    #[cfg(not(windows))]
    macro_rules! root {
        (a) => {
            "/data"
        };
        (b) => {
            "/srv/data"
        };
        (under_a) => {
            "/data/users"
        };
        (fixture) => {
            "/fixture"
        };
    }

    /// `[backup] paths` with the one root `root!(a)`.
    const ONE_ROOT: &str = concat!("paths = ['", root!(a), "']");

    // Includes cleanup-budget, vss-cleanup-timeout and tags absent from the README.
    const EXAMPLE: &str = concat!(
        r#"
version = 1

[repository]
url = "rest:https://nas.example.ts.net:8000/db/"
password-file = 'C:\ProgramData\hodd\repo-password.dpapi'
password-format = "dpapi"
host = "db"

[backup]
paths = ['"#,
        root!(a),
        "', '",
        root!(b),
        r#"']
vss = "required""#,
        r#"
vss-writers = "strict"
max-runtime = "6h"
cleanup-budget = "15m"
vss-cleanup-timeout = "5m"
no-start-after = "04:00-07:00"
tags = ["site"]

[exclude]
presets = ["windows-system", "user-caches", "onedrive", "pst", "sql-data"]
globs = ['D:\Shares\Data\Temp\**']
if-present = [".nobackup"]
larger-than = "50GiB"

[[hook]]
name = "sql-copy-only"
when = "before-snapshot"
command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
           '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1',
           '-Instance', '.', '-Stage', 'D:\Shares\Data\HoddStage\sql']
timeout = "1h"
on-failure = "abort"
manifest = true

[status]
file = 'C:\ProgramData\hodd\status.json'
event-log = true
"#
    );

    #[test]
    fn config_requires_a_top_level_version() -> Result<()> {
        let path = Path::new("hodd.toml");
        let no_version = EXAMPLE.replace("version = 1\n", "");
        let nested_version = no_version.replace("[repository]", "[repository]\nversion = 1");
        for text in [no_version, nested_version] {
            let Err(error) = Config::parse(&text, path) else {
                panic!("accepted a config without a top-level version");
            };
            assert!(error.to_string().contains("add `version = 1`"), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn config_refuses_unsupported_versions_before_checking_the_schema() -> Result<()> {
        let path = Path::new("hodd.toml");
        for version in ["0", "2", "\"1\"", "-1"] {
            let text = format!("version = {version}\nfuture-key = true\n{EXAMPLE}");
            let text = text.replacen("\nversion = 1\n", "\n", 1);
            let Err(error) = Config::parse(&text, path) else {
                panic!("accepted config version {version}");
            };
            let message = format!("{error:#}");
            assert!(
                message.contains("written for a different hodd"),
                "{message}"
            );
            assert!(message.contains("supports config versions: 1"), "{message}");
        }

        let text = format!("{EXAMPLE}\n[future-table]\n");
        let Err(error) = Config::parse(&text, path) else {
            panic!("accepted an unknown table in version 1");
        };
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
        Ok(())
    }

    #[test]
    fn lightweight_repository_reads_keep_password_write_collision_checks() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let path = absolute_config_path(&dir.path().join("hodd.toml"))?;
        let parent = config_directory(&path)?;
        let text = concat!(
            "version = 1\n",
            "[repository]\n",
            "url = 'local:repo'\n",
            "password-file = 'secret'\n",
            "[backup]\n",
            "state-dir = 'state'\n",
            "paths = false\n",
        );
        std::fs::write(&path, text)?;
        assert!(Config::load(&path).is_err());
        let repository = Config::load_snapshot_repository(&path)?;
        assert_eq!(repository.password_file, parent.join("secret"));
        assert!(
            matches!(repository.target, RepoTarget::Local(path) if path == parent.join("repo"))
        );
        assert_eq!(
            Config::locate_passwords(&path)?,
            PasswordFiles {
                repository: repository.password_file,
                http: None,
                format: repository.password_format,
            }
        );

        std::fs::write(&path, text.replace("'secret'", "'hodd.toml'"))?;
        let Err(error) = Config::locate_passwords(&path) else {
            panic!("password setup accepted the config file as the password file");
        };
        assert!(format!("{error:#}").contains("the config file"));
        Ok(())
    }

    #[test]
    fn repository_url_is_validated_by_full_and_snapshot_config() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let path = dir.path().join("hodd.toml");
        for url in [
            "rest:",
            "rest:https://",
            "rest:ftp://example.test/db",
            "rest:https://%FF:password-marker@example.test/db",
        ] {
            let text = EXAMPLE.replace("rest:https://nas.example.ts.net:8000/db/", url);
            std::fs::write(&path, &text)?;
            let full = Config::parse(&text, &path).expect_err("invalid config URL");
            let snapshot =
                Config::load_snapshot_repository(&path).expect_err("invalid snapshots URL");
            for error in [full, snapshot] {
                let diagnostic = format!("{error:#}");
                assert!(diagnostic.contains("[repository] url"), "{diagnostic}");
                assert!(!diagnostic.contains("password-marker"), "{diagnostic}");
            }
        }

        let text = concat!(
            "version = 1\n",
            "repository = { url = 'rest:https://user:password-marker@nas/db', unknown = 1 }",
        );
        let error = Config::parse(text, &path).expect_err("invalid inline repository table");
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("line 2"), "{diagnostic}");
        assert!(!diagnostic.contains("password-marker"), "{diagnostic}");
        Ok(())
    }

    #[test]
    fn backend_options_are_checked_by_config_parse() -> Result<()> {
        let path = Path::new("hodd.toml");
        let rest = format!(
            "{EXAMPLE}\n[repository.options]\ntimeout = '1m30s'\nhttp-connect-timeout = '2s'\nretry = 'off'\n"
        );
        let config = Config::parse(&rest, path)?;
        let RepoTarget::Rest(target) = config.repository.target else {
            panic!("expected a REST repository");
        };
        let RestOptions {
            timeout,
            http_connect_timeout,
            retry,
        } = *target.options();
        assert_eq!(timeout, Duration::from_secs(90));
        assert_eq!(http_connect_timeout, Some(Duration::from_secs(2)));
        assert_eq!(retry, 0);

        let local = EXAMPLE.replace("rest:https://nas.example.ts.net:8000/db/", "local:repo");
        for (config, key) in [(EXAMPLE, "timout"), (&local, "timeout")] {
            let text = format!("{config}\n[repository.options]\n{key} = '10s'\n");
            let Err(error) = Config::parse(&text, path) else {
                panic!("`{key}` should be rejected");
            };
            let message = format!("{error:#}");
            assert!(message.contains("[repository.options]"), "{message}");
            assert!(message.contains(key), "{message}");
        }
        for (key, value) in [
            ("timeout", "10"),
            ("http-connect-timeout", ""),
            ("retry", "many"),
        ] {
            let text = format!("{EXAMPLE}\n[repository.options]\n{key} = '{value}'\n");
            let Err(error) = Config::parse(&text, path) else {
                panic!("`{key}` should reject `{value}`");
            };
            let message = format!("{error:#}");
            assert!(message.contains("[repository.options]"), "{message}");
            assert!(
                message.contains(&format!("invalid value `{value}` for option `{key}`")),
                "{message}"
            );
        }

        Ok(())
    }

    #[test]
    fn readme_example_parses() -> Result<()> {
        let readme = include_str!("../../../README.md").replace("\r\n", "\n");
        let (_, fenced) = readme
            .split_once("\n```toml\n")
            .context("README TOML fence")?;
        let (example, _) = fenced
            .split_once("\n```\n")
            .context("closing README TOML fence")?;
        let path = std::env::current_dir()?.join("example/hodd.toml");
        let raw = read_raw(example, &path)?;
        // Linux uses Unix root syntax. Read the README block through the schema,
        // then substitute host roots before running the rest of config validation.
        #[cfg(not(windows))]
        let raw = RawConfig {
            backup: BackupConfig {
                paths: vec![root!(a).into(), root!(b).into()],
                ..raw.backup
            },
            ..raw
        };
        let config = Config::from_raw(raw, path)?;
        let [hook] = config.hooks.as_slice() else {
            panic!("expected one SQL hook in the README example");
        };
        assert!(hook.manifest);
        assert!(hook.command.args().windows(2).any(|pair| {
            pair[0] == "-Stage" && !pair[1].trim().is_empty() && !pair[1].starts_with('-')
        }));
        Ok(())
    }

    #[test]
    fn extended_example_parses() -> Result<()> {
        let dir = std::env::current_dir()?.join("example");
        let c = Config::parse(EXAMPLE, &dir.join("hodd.toml"))?;
        assert_eq!(c.version, 1);
        assert_eq!(c.snapshot_host()?, "db");
        let blank = EXAMPLE.replace("host = \"db\"", "host = \" \"");
        assert_ne!(blank, EXAMPLE);
        let Err(err) = Config::parse(&blank, &dir.join("hodd.toml")) else {
            panic!("a blank host should be rejected");
        };
        assert!(format!("{err:#}").contains("must not be empty"), "{err:#}");
        assert_eq!(c.roots.as_paths().len(), 2);
        assert_eq!(c.max_runtime, Duration::from_secs(6 * 3600));
        assert_eq!(c.excludes.rules().larger_than, Some(50 << 30));
        assert_eq!(c.hooks.len(), 1);
        assert!(c.hooks[0].manifest);
        assert_eq!(c.vss_writers, VssWriters::Named(WriterPreset::Strict));
        assert_eq!(c.state.path(), dir);
        Ok(())
    }

    #[test]
    fn rejects_max_runtime_beyond_the_task_limit() -> Result<()> {
        let path = std::env::current_dir()?.join("hodd.toml");
        for value in ["100000000000000d", "2147483617m1s"] {
            let text = EXAMPLE.replace(
                "max-runtime = \"6h\"",
                &format!("max-runtime = \"{value}\""),
            );
            let Err(err) = Config::parse(&text, &path) else {
                panic!("accepted max-runtime {value}");
            };
            assert!(
                format!("{err:#}").contains("max-runtime exceeds the supported task time limit"),
                "{err:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn relative_paths_use_the_config_directory() -> Result<()> {
        let dir = std::env::current_dir()?.join("example");
        let text = r#"
version = 1

[repository]
url = "rest:https://example.com/repo"
password-file = "secrets/password"

[backup]
{ONE_ROOT}
state-dir = "state"

[[hook]]
name = "export"
when = "before-snapshot"
command = ["./hooks/export.exe", "relative-argument"]

[[hook]]
name = "shell"
when = "always-after"
command = ["pwsh", "-NoProfile"]

[status]
file = "reports/status.json"
"#
        .replace("{ONE_ROOT}", ONE_ROOT);
        let text = text.as_str();
        let path = dir.join("hodd.toml");
        let c = Config::parse(text, &path)?;
        assert_eq!(c.path, path);
        assert_eq!(c.state.path(), dir.join("state"));
        assert_eq!(c.status_file(&c.state), dir.join("reports/status.json"));
        assert_eq!(c.repository.password_file, dir.join("secrets/password"));
        assert_eq!(
            Path::new(c.hooks[0].command.program()),
            dir.join("hooks/export.exe")
        );
        assert_eq!(c.hooks[0].command.args()[0], "relative-argument");
        assert_eq!(c.hooks[1].command.program(), "pwsh");
        Ok(())
    }

    #[test]
    fn hook_names_are_file_stems_on_ntfs() -> Result<()> {
        let path = std::env::current_dir()?.join("example").join("hodd.toml");
        let config = |a: &str, b: &str| {
            let text = format!(
                r#"
version = 1

[repository]
url = "rest:https://example.com/repo"
password-file = "password"

[backup]
{ONE_ROOT}
state-dir = "state"

[[hook]]
name = "{a}"
when = "before-snapshot"
command = ["x"]

[[hook]]
name = "{b}"
when = "always-after"
command = ["x"]
"#
            );
            Config::parse(&text, &path).map_err(|e| format!("{e:#}"))
        };
        assert!(config("sql", "export").is_ok());
        assert!(config("SQL", "sql").is_err_and(|e| e.contains("defined twice")));
        for device in ["con", "NUL", "Aux", "prn", "com1", "LPT9"] {
            assert!(
                config("sql", device).is_err_and(|e| e.contains("reserved DOS device")),
                "{device}"
            );
        }
        assert!(config("sql", "console").is_ok());
        assert!(config("sql", "HODD").is_err_and(|e| e.contains("run's own log")));
        assert!(config("sql", "hodd-dump").is_ok());
        Ok(())
    }

    #[test]
    fn status_lock_namespace_is_reserved() -> Result<()> {
        let dir = std::env::current_dir()?.join("example");
        let base = r#"
version = 1

[repository]
url = "rest:https://example.com/repo"
password-file = "PASSWORD"

[backup]
{ONE_ROOT}
"#
        .replace("{ONE_ROOT}", ONE_ROOT);
        for (password, status) in [
            (".hodd-status.lock", "status.json"),
            ("password", ".HODD-STATUS.tmp-x"),
            (".hodd-password.lock", "status.json"),
            ("password", ".hodd-journal.tmp-x"),
        ] {
            let text =
                base.replace("PASSWORD", password) + &format!("\n[status]\nfile = \"{status}\"\n");
            let Err(err) = Config::parse(&text, &dir.join("hodd.toml")) else {
                panic!("a reserved name should be rejected");
            };
            assert!(format!("{err:#}").contains("reserved"), "{err:#}");
        }
        Ok(())
    }

    #[test]
    fn configured_files_cannot_take_state_paths() -> Result<()> {
        let dir = std::env::current_dir()?.join("example");
        let base = r#"
version = 1

[repository]
url = "rest:https://example.com/repo"
password-file = "PASSWORD"

[backup]
{ONE_ROOT}
"#
        .replace("{ONE_ROOT}", ONE_ROOT);
        for (password, status) in [
            ("password", "runs.jsonl"),
            ("password", "runs/x/status.json"),
            ("password", "cache"),
            ("status.json", "status.json"),
            ("sub/../runs.jsonl/secret", "status.json"),
            ("password", "hodd.toml"),
        ] {
            let text =
                base.replace("PASSWORD", password) + &format!("\n[status]\nfile = \"{status}\"\n");
            let Err(err) = Config::parse(&text, &dir.join("hodd.toml")) else {
                panic!("{password} and {status} should be rejected");
            };
            let err = format!("{err:#}");
            assert!(
                err.contains("is inside") || err.contains("same path"),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn manifest_needs_a_before_snapshot_hook() -> Result<()> {
        let dir = std::env::current_dir()?.join("example");
        let text = EXAMPLE.replace(r#"when = "before-snapshot""#, r#"when = "after-success""#);
        let Err(err) = Config::parse(&text, &dir.join("hodd.toml")) else {
            panic!("a manifest on an after-success hook should be rejected");
        };
        assert!(format!("{err:#}").contains("before-snapshot"), "{err:#}");
        Ok(())
    }

    #[test]
    fn writer_list_and_errors() -> Result<()> {
        let t = EXAMPLE.replace(
            r#"vss-writers = "strict""#,
            r#"vss-writers = ["SqlServerWriter"]"#,
        );
        let c = Config::parse(&t, Path::new("x.toml"))?;
        assert_eq!(
            c.vss_writers,
            VssWriters::List(vec!["SqlServerWriter".into()])
        );

        let bad = EXAMPLE.replace(root!(b), root!(under_a));
        assert!(Config::parse(&bad, Path::new("x.toml")).is_err(), "overlap");
        let bad = EXAMPLE.replace("pst", "nope");
        assert!(Config::parse(&bad, Path::new("x.toml")).is_err(), "preset");
        let bad = EXAMPLE.replace("[status]", "[status]\nbogus = 1");
        assert!(
            Config::parse(&bad, Path::new("x.toml")).is_err(),
            "unknown key"
        );
        let bad = EXAMPLE.replace(r#"timeout = "1h""#, r#"timeout = "0s""#);
        assert!(
            Config::parse(&bad, Path::new("x.toml")).is_err(),
            "zero timeout"
        );
        Ok(())
    }

    #[test]
    fn configured_tags_cannot_set_run_metadata() -> Result<()> {
        let path = Path::new("x.toml");
        for tag in [
            tags::run_tag(""),
            tags::run_tag("x"),
            tags::MANIFEST_FAILURE_TAG.to_owned(),
            tags::ARTIFACT_CHECKS_TAG.to_owned(),
        ] {
            let text = EXAMPLE.replace(r#"tags = ["site"]"#, &format!(r#"tags = ["{tag}"]"#));
            let Err(error) = Config::parse(&text, path) else {
                panic!("accepted reserved tag `{tag}`");
            };
            assert!(format!("{error:#}").contains(&format!("tag `{tag}` is reserved")));
        }
        let text = EXAMPLE.replace(r#"tags = ["site"]"#, r#"tags = ["hodd", " hodd-run=x"]"#);
        assert_eq!(Config::parse(&text, path)?.tags, ["hodd", " hodd-run=x"]);
        // An existing config that lists this one must go on loading.
        let text = EXAMPLE.replace(
            r#"tags = ["site"]"#,
            &format!(r#"tags = ["{}", "site"]"#, hodd_repo::UNREPAIRED_TREES_TAG),
        );
        let config = Config::parse(&text, path)?;
        assert_eq!(config.tags, ["site"]);
        assert_eq!(config.ignored_tags, [hodd_repo::UNREPAIRED_TREES_TAG]);
        Ok(())
    }

    #[test]
    fn http_credentials_have_one_place() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let path = absolute_config_path(&dir.path().join("hodd.toml"))?;
        let parent = config_directory(&path)?;
        let url = "rest:https://nas.example.ts.net:8000/db/";
        let config = |url: &str, keys: &str| {
            EXAMPLE
                .replace("rest:https://nas.example.ts.net:8000/db/", url)
                .replace(r#"host = "db""#, &format!("host = \"db\"\n{keys}"))
                .replace(
                    r#"password-format = "dpapi""#,
                    r#"password-format = "plain""#,
                )
        };
        let both = "http-user = 'db'\nhttp-password-file = 'http'";
        for (url, keys, expected) in [
            (url, "http-user = 'db'", "must be set together"),
            (url, "http-password-file = 'http'", "must be set together"),
            (url, "http-user = ''\nhttp-password-file = 'http'", "colon"),
            (
                url,
                "http-user = 'a:b'\nhttp-password-file = 'http'",
                "colon",
            ),
            ("rest:https://db@nas/db/", both, "remove its user name"),
            (
                "rest:https://db:marker@nas/db/",
                both,
                "remove its user name",
            ),
            ("local:repo", both, "need a `rest:` url"),
        ] {
            let text = config(url, keys);
            std::fs::write(&path, &text)?;
            let full = Config::parse(&text, &path).expect_err(keys);
            let snapshot = Config::load_snapshot_repository(&path).expect_err(keys);
            let set = Config::locate_passwords(&path).expect_err(keys);
            for error in [full, snapshot, set] {
                let error = format!("{error:#}");
                assert!(error.contains(expected), "{error}");
                assert!(!error.contains("marker"), "{error}");
            }
        }
        let text = config(url, both).replace(&format!("url = \"{url}\"\n"), "");
        std::fs::write(&path, &text)?;
        let error = Config::locate_passwords(&path).expect_err("no url");
        assert!(format!("{error:#}").contains("need a url"), "{error:#}");
        // The new file is a slot of the layout like the repository password file.
        for file in ["hodd.toml", ".hodd-password.lock"] {
            let text = config(url, &both.replace("'http'", &format!("'{file}'")));
            std::fs::write(&path, &text)?;
            assert!(Config::parse(&text, &path).is_err(), "{file}");
            assert!(Config::locate_passwords(&path).is_err(), "{file}");
        }

        let text = config(url, both).replace(
            r"password-file = 'C:\ProgramData\hodd\repo-password.dpapi'",
            "password-file = 'repo'",
        );
        std::fs::write(&path, &text)?;
        let files = Config::locate_passwords(&path)?;
        assert_eq!(files.http, Some(parent.join("http")));
        crate::password::store(&files.repository, files.format, "repository")?;
        for repository in [
            Config::parse(&text, &path)?.repository,
            Config::load_snapshot_repository(&path)?,
        ] {
            assert!(!repository.url_holds_password());
            assert_eq!(repository.secret_files().count(), 2);
            // A missing HTTP password is an error, never a request without one.
            _ = std::fs::remove_file(parent.join("http"));
            assert!(repository.unlock().is_err());
            crate::password::store(&parent.join("http"), files.format, "secret")?;
            let unlocked = repository.unlock()?;
            assert_eq!(unlocked.password.as_slice(), b"repository");
            // `db:secret`
            assert!(serde_json::to_string(&unlocked.target)?.contains("Basic ZGI6c2VjcmV0"));
            assert!(!format!("{:?}", unlocked.target).contains("ZGI6"));
        }

        for (url, holds) in [
            ("rest:https://db:pw@nas/db/", true),
            ("rest:https://db@nas/db/", false),
        ] {
            let repository = Config::parse(&config(url, ""), &path)?.repository;
            assert_eq!(repository.url_holds_password(), holds, "{url}");
        }
        Ok(())
    }

    #[test]
    fn derived_test_config_stays_clear_of_production_secrets() -> Result<()> {
        let source = Path::new("prod/hodd.toml");
        let test = profile("rest:https://nas.example.ts.net:8000/smoke/");
        let production = EXAMPLE.replace(
            r#"host = "db""#,
            &format!(
                "host = \"db\"\nhttp-user = 'db'\nhttp-password-file = '../smoke/{TEST_PASSWORD_FILE}'"
            ),
        );
        let text = derive_test_config(&production, source, Path::new("other/t.toml"), &test)?;
        assert!(!text.contains("http-"), "{text}");
        for output in [
            "smoke/t.toml".to_owned(),
            format!("smoke/{TEST_PASSWORD_FILE}"),
        ] {
            assert!(derive_test_config(&production, source, Path::new(&output), &test).is_err());
        }
        // The config itself would take the secret's place.
        let production = production.replace(TEST_PASSWORD_FILE, "t.toml");
        for output in ["smoke/t.toml", "smoke/T.toml"] {
            let Err(error) = derive_test_config(&production, source, Path::new(output), &test)
            else {
                panic!("{output} is a production secret");
            };
            assert!(
                format!("{error:#}").contains("http-password-file"),
                "{error:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn derived_test_config_takes_its_own_http_login() -> Result<()> {
        let source = Path::new("prod/hodd.toml");
        let output = Path::new("smoke/t.toml");
        // A login in the production URL is a config that has to keep working.
        let production = EXAMPLE.replace("https://nas", "https://db:prod-secret@nas");
        assert!(production.contains("prod-secret"));
        let url = "rest:https://nas.example.ts.net:8000/smoke/";
        let text = derive_test_config(&production, source, output, &profile(url))?;
        assert!(!text.contains("prod-secret"), "{text}");
        assert!(!text.contains("http-"), "{text}");
        let same = profile("rest:https://nas.example.ts.net:8000/db/");
        assert!(derive_test_config(&production, source, output, &same).is_err());

        let with_login = TestProfile {
            http_user: Some("smoke".into()),
            ..profile(url)
        };
        let text = derive_test_config(&production, source, output, &with_login)?;
        assert!(!text.contains("prod-secret"), "{text}");
        let http = Config::parse(&text, output)?.repository.http;
        let http = http.context("no login")?;
        assert_eq!(http.user, "smoke");
        assert_eq!(
            http.password_file,
            std::path::absolute("smoke")?.join(TEST_HTTP_PASSWORD_FILE)
        );

        for login in ["smoke:marker@", "smoke@", ":marker@"] {
            let url = url.replace("https://", &format!("https://{login}"));
            let Err(error) = derive_test_config(EXAMPLE, source, output, &profile(&url)) else {
                panic!("accepted {url}");
            };
            let error = format!("{error:#}");
            assert!(error.contains("--http-user"), "{error}");
            assert!(!error.contains("marker"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn derived_test_config_stays_clear_of_production_paths() {
        let source = Path::new("prod/hodd.toml");
        let test = profile("rest:https://nas.example.ts.net:8000/smoke/");
        let production = |state: &str| {
            EXAMPLE
                .replace("[backup]", &format!("[backup]\nstate-dir = '{state}'"))
                .replace(r"C:\ProgramData\hodd\status.json", "../reports/status.json")
        };
        let text = production("state");
        for output in [
            "prod/state/t.toml",
            "prod/state/cache/t.toml",
            "prod/state/cache/x/t.toml",
            "prod/state/Runs/x/t.toml",
            "prod/state/runs.jsonl/t.toml",
            "prod/state/.hodd-journal.x/t.toml",
            "prod/hodd.toml/t.toml",
            "reports/t.toml",
            "reports/.hodd-status.x/t.toml",
        ] {
            let Err(error) = derive_test_config(&text, source, Path::new(output), &test) else {
                panic!("{output} is in production's way");
            };
            assert!(format!("{error:#}").contains("production"), "{error:#}");
        }
        // The state directory is shared with whatever else the operator keeps there.
        for output in ["prod/state/smoke/t.toml", "prod/smoke/t.toml"] {
            let derived = derive_test_config(&text, source, Path::new(output), &test);
            assert!(derived.is_ok(), "{output}: {derived:?}");
        }
        // Production's state where the test would prune its runs.
        let text = production("../smoke/runs/state");
        assert!(derive_test_config(&text, source, Path::new("smoke/t.toml"), &test).is_err());
    }

    #[test]
    fn host_must_be_canonical_and_tags_nonblank() {
        for host in ["DB", "db ", " db"] {
            let text = EXAMPLE.replace(r#"host = "db""#, &format!(r#"host = "{host}""#));
            let Err(error) = Config::parse(&text, Path::new("x.toml")) else {
                panic!("accepted host `{host}`");
            };
            assert!(
                format!("{error:#}").contains("write it as `db`"),
                "{error:#}"
            );
        }
        for tags in [r#"tags = [""]"#, r#"tags = [" "]"#] {
            let text = EXAMPLE.replace(r#"tags = ["site"]"#, tags);
            assert!(Config::parse(&text, Path::new("x.toml")).is_err(), "{tags}");
        }
    }

    fn profile(url: &str) -> TestProfile {
        TestProfile {
            repository_url: url.into(),
            http_user: None,
            paths: Vec::new(),
            extra_excludes: vec!["/private/**".into()],
            vss: None,
        }
    }

    #[test]
    fn derived_test_config_keeps_production_policy_and_drops_shared_state() -> Result<()> {
        let source = Path::new("prod/hodd.toml");
        let output = Path::new("smoke/run/smoke.toml");
        let production = format!("{EXAMPLE}\n[repository.options]\ntimeout = '1m30s'\n");
        let text = derive_test_config(
            &production,
            source,
            output,
            &profile("rest:https://nas.example.ts.net:8000/smoke/"),
        )?;
        let derived = Config::parse(&text, output)?;
        let original = Config::parse(&production, source)?;
        assert_eq!(derived.repository.host.as_deref(), Some("db"));
        assert!(matches!(
            derived.repository.target,
            RepoTarget::Rest(target) if target.options().timeout == Duration::from_secs(90)
        ));
        assert_eq!(derived.roots, original.roots);
        assert_eq!(derived.tags, original.tags);
        assert_eq!(derived.max_runtime, original.max_runtime);
        assert_eq!(derived.vss_writers, original.vss_writers);
        assert!(derived.hooks.is_empty());
        assert!(derived.no_start_after.is_none());
        assert!(!derived.event_log);
        assert!(derived.status_override.is_none());
        let dir = std::path::absolute("smoke/run")?;
        assert_eq!(derived.state.path(), dir);
        assert_eq!(
            derived.repository.password_file,
            dir.join(TEST_PASSWORD_FILE)
        );
        let (set, _) = hodd_source::ExcludeSet::compile(derived.excludes.rules())?;
        assert!(set.patterns().iter().any(|(_, g)| g == "/private/**"));
        assert_eq!(
            set.patterns().len(),
            hodd_source::ExcludeSet::compile(original.excludes.rules())?
                .0
                .patterns()
                .len()
                + 1
        );

        // Replacing the roots drops the production excludes whole.
        let small = derive_test_config(
            &production,
            source,
            output,
            &TestProfile {
                paths: vec![root!(fixture).into()],
                vss: Some(VssMode::Off),
                ..profile("rest:https://nas.example.ts.net:8000/smoke/")
            },
        )?;
        let small = Config::parse(&small, output)?;
        assert_eq!(small.roots.as_paths().len(), 1);
        assert_eq!(small.vss, VssMode::Off);
        assert!(small.excludes.rules().presets.is_empty());
        assert!(small.excludes.rules().larger_than.is_none());
        Ok(())
    }

    #[test]
    fn derived_test_config_refuses_the_production_endpoint() {
        let source = Path::new("prod/hodd.toml");
        let output = Path::new("smoke/run/smoke.toml");
        for url in [
            "rest:https://nas.example.ts.net:8000/db/",
            "rest:https://NAS.example.ts.net:8000/db",
            "rest:https://nas.example.ts.net:8000/db/?x=1",
        ] {
            let Err(error) = derive_test_config(EXAMPLE, source, output, &profile(url)) else {
                panic!("derived a test config for the production endpoint {url}");
            };
            assert!(format!("{error:#}").contains("production"), "{error:#}");
        }
        // Another port or path is another endpoint.
        for url in [
            "rest:https://nas.example.ts.net:8001/db/",
            "rest:https://nas.example.ts.net:8000/db//",
        ] {
            assert!(
                derive_test_config(EXAMPLE, source, output, &profile(url)).is_ok(),
                "{url}"
            );
        }
        let local = EXAMPLE.replace("rest:https://nas.example.ts.net:8000/db/", "local:repo");
        assert!(
            derive_test_config(&local, source, output, &profile("local:../../prod/repo")).is_err()
        );
        // Options written for one backend type cannot follow the repository to another.
        let with_options = format!("{EXAMPLE}\n[repository.options]\nretry = 'off'\n");
        let Err(error) = derive_test_config(&with_options, source, output, &profile("local:other"))
        else {
            panic!("carried REST options to a local repository");
        };
        assert!(format!("{error:#}").contains("backend type"), "{error:#}");
    }
}
