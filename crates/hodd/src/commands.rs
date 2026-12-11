//! Subcommand dispatch and the small commands (docs/design.md §10).

// Command rendering goes through report and diagnostics go through the logger.
// The password prompt owns its interactive stderr exchange.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod report;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use hodd_repo::{ConfigOptions, KeyOptions, Repository, jiff::SignedDuration};

use crate::cli::{Cli, Command, PasswordAction};
use crate::config::Config;
use crate::exit::Exit;

pub fn dispatch(cli: Cli) -> Exit {
    let r = match cli.command {
        Command::Worker => return crate::worker::run(),
        Command::Backup {
            config,
            dry_run,
            no_vss,
        } => {
            return match Config::load(&config.config) {
                Ok(cfg) => {
                    crate::supervisor::backup(&cfg, crate::supervisor::Args { dry_run, no_vss })
                }
                Err(e) => {
                    log::error!("{e:#}");
                    Exit::Fatal
                }
            };
        }
        Command::Status {
            config,
            json,
            max_age,
        } => status(&config.config, json, max_age),
        Command::Password {
            action: PasswordAction::Set { config },
        } => password_set(&config.config),
        Command::Init { config } => init(&config.config),
        Command::Snapshots { config, json } => snapshots(&config.config, json),
        Command::CheckConfig {
            config,
            test_paths,
            task_time_limit,
            task_max_runtime,
        } => check_config(
            &config.config,
            &test_paths,
            task_time_limit,
            task_max_runtime,
        ),
        Command::VssTest { config } => vss_test(&config.config),
    };
    match r {
        Ok(e) => e,
        Err(e) => {
            log::error!("{e:#}");
            Exit::Fatal
        }
    }
}

/// Monitoring checks use exit 1 if the status file is unreadable or if `--max-age`
/// is set and the last complete backup is missing or too old.
fn status(path: &Path, json: bool, max_age: Option<SignedDuration>) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let st = crate::status::read(&cfg.status_file)?;
    report::status(&st, json)?;
    let Some(max) = max_age else {
        return Ok(Exit::Ok);
    };
    let Some(last) = &st.last_success else {
        return Ok(Exit::Fatal);
    };
    let t: hodd_repo::jiff::Timestamp = last
        .time
        .parse()
        .with_context(|| format!("last_success time `{}`", last.time))?;
    let age = hodd_repo::jiff::Timestamp::now().duration_since(t);
    Ok(if age <= max { Exit::Ok } else { Exit::Fatal })
}

fn password_set(path: &Path) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let pw = crate::password::read_new()?;
    crate::password::store(
        &cfg.repository.password_file,
        cfg.repository.password_format,
        &pw,
    )?;
    log::info!("wrote {}", cfg.repository.password_file.display());
    Ok(Exit::Ok)
}

fn init(path: &Path) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let pw = crate::password::load(
        &cfg.repository.password_file,
        cfg.repository.password_format,
    )?;
    let be = cfg.repository_location.backends(&cfg.repository.options)?;
    let repo =
        Repository::new(&crate::repo::options(None), &be).map_err(|e| anyhow!(e.display_log()))?;
    let repo = repo
        .init(
            &pw,
            &KeyOptions::default().hostname(cfg.host.clone()),
            &ConfigOptions::default(),
        )
        .map_err(|e| anyhow!(e.display_log()))?;
    log::info!("initialised repository {}", repo.name);
    Ok(Exit::Ok)
}

fn snapshots(path: &Path, json: bool) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let pw = crate::password::load(
        &cfg.repository.password_file,
        cfg.repository.password_format,
    )?;
    let repo = match crate::repo::open(
        &cfg.repository.url,
        &cfg.repository.options,
        &pw,
        Some(cfg.cache_dir()),
        hodd_repo::NoProgressBars,
    ) {
        Ok(r) => r,
        Err((code, msg)) => {
            log::error!("{msg}");
            return Ok(code);
        }
    };
    if let Some(warning) = crate::repo::passed_over_keys_warning(&repo) {
        log::warn!("{warning}");
    }
    let listing = repo
        .get_all_snapshots()
        .map_err(|e| anyhow!(e.display_log()))?;
    let mut snaps = listing.snapshots;
    snaps.sort_by_key(|s| s.time.timestamp());
    report::snapshots(&snaps, json)?;
    // The readable ones are printed; the damaged ones are named and fail the command.
    for (id, e) in &listing.unreadable {
        log::error!(
            "snapshot file {} is unreadable: {}",
            id.to_hex().as_str(),
            e.display_log()
        );
    }
    Ok(if listing.unreadable.is_empty() {
        Exit::Ok
    } else {
        Exit::Fatal
    })
}

/// Creates a snapshot set for the configured roots with the configured writer policy,
/// prints devices and writers, and aborts it. Exit 22 if creation fails.
fn vss_test(path: &Path) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let writers = crate::vss::writer_policy(&cfg.vss_writers);
    let opts = crate::vss::Options::with_default_timeout(writers);
    let provider = crate::vss::system();
    let set = match provider.create(&cfg.roots, &opts) {
        Ok(s) => s,
        Err(f) => {
            report::vss_failure(&f);
            return Ok(Exit::VssFailed);
        }
    };
    let output = report::vss_created(set.created());
    let release = crate::vss::release(set, false, cfg.vss_cleanup_timeout);
    output?;
    report::vss_release(release, cfg.vss_cleanup_timeout)
}

fn check_config(
    path: &Path,
    tests: &[String],
    task_time_limit: bool,
    task_max_runtime: Option<Duration>,
) -> Result<Exit> {
    let cfg = Config::load(path)?;
    // Resolve host-rooted preset patterns as a backup on this host would, so the
    // exclude report matches the real run.
    let mut rules = cfg.excludes.clone();
    rules.host_paths = crate::platform::exclude_host_paths();
    if cfg!(windows) && !task_time_limit {
        for warning in crate::supervisor::lost_host_patterns(&rules) {
            log::warn!("{warning}");
        }
    }
    let set = hodd_source::ExcludeSet::compile(&rules)?;
    if task_time_limit {
        report::task_time_limit(task_max_runtime.unwrap_or(cfg.max_runtime))?;
    } else {
        report::check_config(&cfg, &set, tests)?;
    }
    Ok(Exit::Ok)
}
