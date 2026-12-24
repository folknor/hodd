//! `check-config --json`: the validated config's effective values and the state layout,
//! as one document scripts read by field instead of restating names or scraping the
//! human report. Field names are this document's contract; the human report is not one.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use hodd_source::ExcludeSet;
use serde::Serialize;

use crate::config::{Config, HookWhen, OnFailure, PasswordFormat, VssMode, VssWriters};
use crate::rest::RestOptions;

#[derive(Serialize)]
struct Document<'a> {
    config: &'a Path,
    version: i64,
    /// The resolved snapshot host: configured, or the machine's name.
    host: &'a str,
    /// Best-effort on-disk spelling, as a backup on this host would record them. A root
    /// whose alias check could not complete is still listed, with a warning on stderr.
    roots: &'a [PathBuf],
    repository: Repository<'a>,
    /// Every path in the configured state directory, from the state layout's owner.
    state: State,
    backup: Backup<'a>,
    /// Preflight excludes: host-rooted presets resolved for this host, without the
    /// FilesNotToBackup registry rules a backup adds.
    excludes: Excludes<'a>,
    hooks: Vec<Hook<'a>>,
    event_log: EventLog,
    /// The scheduled task's execution time limit in minutes for the configured
    /// max-runtime (`--task-time-limit` takes an override; this does not).
    task_time_limit_minutes: u64,
    /// Every process exit code by its machine name, from `crate::exit`'s table.
    exit_codes: std::collections::BTreeMap<&'static str, u8>,
}

#[derive(Serialize)]
struct Repository<'a> {
    /// `rest:` URLs without userinfo, query or fragment; local repositories as resolved.
    url: String,
    password_file: &'a Path,
    /// The format of both password files.
    password_format: PasswordFormat,
    /// `null` unless HTTP credentials are configured apart from the URL.
    http_user: Option<&'a str>,
    http_password_file: Option<&'a Path>,
    options: BackendOptions<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum BackendOptions<'a> {
    Rest(&'a RestOptions),
    Local {},
}

#[derive(Serialize)]
struct State {
    dir: PathBuf,
    status_file: PathBuf,
    journal: PathBuf,
    runs: PathBuf,
    cache: PathBuf,
    run_lock: PathBuf,
}

#[derive(Serialize)]
struct Backup<'a> {
    vss: VssMode,
    vss_writers: &'a VssWriters,
    max_runtime_secs: u64,
    cleanup_budget_secs: u64,
    vss_cleanup_timeout_secs: u64,
    no_start_after: Option<String>,
    tags: &'a [String],
}

#[derive(Serialize)]
struct Excludes<'a> {
    patterns: Vec<Pattern<'a>>,
    if_present: &'a [String],
    larger_than_bytes: Option<u64>,
}

#[derive(Serialize)]
struct Pattern<'a> {
    glob: &'a str,
    origin: &'a str,
}

/// Program and argument count only: arguments may carry credentials, and this output
/// gets pasted into tickets.
#[derive(Serialize)]
struct Hook<'a> {
    name: &'a str,
    phase: HookWhen,
    program: Option<&'a str>,
    arguments: usize,
    timeout_secs: u64,
    on_failure: OnFailure,
    manifest: bool,
}

#[derive(Serialize)]
struct EventLog {
    enabled: bool,
    source: &'static str,
    log: &'static str,
}

#[expect(
    clippy::disallowed_methods,
    reason = "check-config --json emits its configuration document as standalone command output"
)]
pub(super) fn print(cfg: &Config, host: &str, roots: &[PathBuf], set: &ExcludeSet) -> Result<()> {
    let state = &cfg.state;
    let document = Document {
        config: &cfg.path,
        version: cfg.version,
        host,
        roots,
        repository: Repository {
            url: cfg.repository.location().to_string(),
            password_file: &cfg.repository.password_file,
            password_format: cfg.repository.password_format,
            http_user: cfg.repository.http.as_ref().map(|h| h.user.as_str()),
            http_password_file: cfg
                .repository
                .http
                .as_ref()
                .map(|h| h.password_file.as_path()),
            options: cfg
                .repository
                .rest_options()
                .map_or(BackendOptions::Local {}, BackendOptions::Rest),
        },
        state: State {
            dir: state.path().to_path_buf(),
            status_file: cfg.status_file(state),
            journal: state.journal(),
            runs: state.runs(),
            cache: state.cache(),
            run_lock: state.lock_file(),
        },
        backup: Backup {
            vss: cfg.vss,
            vss_writers: &cfg.vss_writers,
            max_runtime_secs: cfg.max_runtime.as_secs(),
            cleanup_budget_secs: cfg.cleanup_budget.as_secs(),
            vss_cleanup_timeout_secs: cfg.vss_cleanup_timeout.as_secs(),
            no_start_after: cfg.no_start_after.map(|w| w.to_string()),
            tags: &cfg.tags,
        },
        excludes: Excludes {
            patterns: set
                .patterns()
                .iter()
                .map(|(origin, glob)| Pattern { glob, origin })
                .collect(),
            if_present: set.if_present(),
            larger_than_bytes: set.larger_than(),
        },
        hooks: cfg
            .hooks
            .iter()
            .map(|h| {
                let mut argv = h.command.argv();
                Hook {
                    name: &h.name,
                    phase: h.when,
                    program: argv.next(),
                    arguments: argv.count(),
                    timeout_secs: h.timeout.as_secs(),
                    on_failure: h.on_failure,
                    manifest: h.manifest,
                }
            })
            .collect(),
        event_log: EventLog {
            enabled: cfg.event_log,
            source: crate::eventlog::SOURCE,
            log: crate::eventlog::LOG,
        },
        task_time_limit_minutes: crate::supervisor::task_time_limit_minutes(cfg.max_runtime),
        exit_codes: crate::exit::Exit::ALL
            .iter()
            .map(|e| (e.name(), e.code()))
            .collect(),
    };
    let text = serde_json::to_string_pretty(&document)?;
    writeln!(io::stdout().lock(), "{text}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_json_uses_the_config_phase_spelling() -> Result<()> {
        for (phase, spelling) in [
            (HookWhen::BeforeSnapshot, "before-snapshot"),
            (HookWhen::AfterSuccess, "after-success"),
            (HookWhen::AlwaysAfter, "always-after"),
        ] {
            let hook = Hook {
                name: "example",
                phase,
                program: None,
                arguments: 0,
                timeout_secs: 1,
                on_failure: OnFailure::Abort,
                manifest: false,
            };
            assert_eq!(serde_json::to_value(hook)?["phase"], spelling);
        }
        Ok(())
    }
}
