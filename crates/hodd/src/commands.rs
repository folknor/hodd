//! Subcommand dispatch and the small commands (docs/design.md §10).

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use hodd_repo::{ConfigOptions, KeyOptions, Repository};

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
        } => status(&config.config, json, max_age.as_deref()),
        Command::Password {
            action: PasswordAction::Set { config },
        } => password_set(&config.config),
        Command::Init { config } => init(&config.config),
        Command::Snapshots { config, json } => snapshots(&config.config, json),
        Command::CheckConfig { config, test_paths } => check_config(&config.config, &test_paths),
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

/// Exit 0/1 for `scripts/check.sh`: 1 if the file is unreadable or, with `--max-age`, the
/// last complete backup is missing or too old.
fn status(path: &Path, json: bool, max_age: Option<&str>) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let st = crate::status::read(&cfg.status_file)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&st)?);
    } else {
        println!("host       {}", st.host);
        println!(
            "run        {} ({} .. {})",
            st.run_id, st.started, st.finished
        );
        println!(
            "result     exit {} commit {:?} quality {:?} cleanup {}",
            st.exit_code, st.commit, st.quality, st.cleanup
        );
        println!("snapshot   {}", st.snapshot_id.as_deref().unwrap_or("-"));
        match &st.last_success {
            Some(l) => println!(
                "last ok    {} {}",
                l.time,
                l.snapshot_id.as_deref().unwrap_or("-")
            ),
            None => println!("last ok    never"),
        }
        for e in &st.errors {
            println!("error      {e}");
        }
        for w in &st.warnings {
            println!("warning    {w}");
        }
        for r in &st.unresolved_runs {
            println!("unresolved {r}");
        }
    }
    let Some(max) = max_age else {
        return Ok(Exit::Ok);
    };
    let max = crate::units::parse_duration(max)?;
    let Some(last) = &st.last_success else {
        return Ok(Exit::Fatal);
    };
    let t: hodd_repo::jiff::Timestamp = last
        .time
        .parse()
        .with_context(|| format!("last_success time `{}`", last.time))?;
    let age = hodd_repo::jiff::Timestamp::now().duration_since(t);
    let max = hodd_repo::jiff::SignedDuration::try_from(max)?;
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
    eprintln!("wrote {}", cfg.repository.password_file.display());
    Ok(Exit::Ok)
}

fn init(path: &Path) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let pw = crate::password::load(
        &cfg.repository.password_file,
        cfg.repository.password_format,
    )?;
    let be = crate::repo::backends(&cfg.repository.url, &cfg.repository.options)?;
    let repo =
        Repository::new(&crate::repo::options(None), &be).map_err(|e| anyhow!(e.display_log()))?;
    let repo = repo
        .init(
            &pw,
            &KeyOptions::default().hostname(cfg.host.clone()),
            &ConfigOptions::default(),
        )
        .map_err(|e| anyhow!(e.display_log()))?;
    eprintln!("initialised repository {}", repo.name);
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
    if json {
        println!("{}", serde_json::to_string_pretty(&snaps)?);
    } else {
        for s in &snaps {
            let errors = s.summary.as_ref().map_or(0, |x| x.error_count);
            println!(
                "{}  {}  {:<12} errors={:<3} {}  [{}]",
                &s.id.to_string()[..8],
                s.time.timestamp(),
                s.hostname,
                errors,
                s.paths.iter().cloned().collect::<Vec<_>>().join(" "),
                s.tags.iter().cloned().collect::<Vec<_>>().join(",")
            );
        }
    }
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
    let opts = crate::vss::Options {
        writers: crate::vss::writer_policy(&cfg.vss_writers),
        timeout: std::time::Duration::from_secs(600),
    };
    let provider = crate::vss::system();
    let set = match provider.create(&cfg.roots, &opts) {
        Ok(s) => s,
        Err(f) => {
            for x in &f.findings {
                println!("finding     {x}");
            }
            log::error!("VSS snapshot set failed: {}", f.message);
            return Ok(Exit::VssFailed);
        }
    };
    let mut out = std::io::stdout().lock();
    crate::vss::print_created(set.created(), &mut out)?;
    drop(out);
    match crate::vss::release(set, false, cfg.vss_cleanup_timeout) {
        crate::vss::Release::Aborted(f) if f.ok => {
            println!("aborted     ok");
            Ok(Exit::Ok)
        }
        crate::vss::Release::Aborted(f) | crate::vss::Release::Completed(f) => {
            for m in &f.messages {
                println!("cleanup     {m}");
            }
            Ok(Exit::Fatal)
        }
        crate::vss::Release::Unfinished { .. } => {
            println!(
                "cleanup     abort did not return within {}s",
                cfg.vss_cleanup_timeout.as_secs()
            );
            Ok(Exit::Fatal)
        }
    }
}

fn check_config(path: &Path, tests: &[String]) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let set = hodd_source::ExcludeSet::compile(&cfg.excludes)?;
    println!("config     {}", cfg.path.display());
    println!("host       {}", cfg.host);
    println!("state dir  {}", cfg.state_dir.display());
    println!("status     {}", cfg.status_file.display());
    for r in &cfg.roots {
        println!("root       {}", r.display());
    }
    for (origin, glob) in set.patterns() {
        println!("exclude    {glob:<60} ({origin})");
    }
    for m in set.if_present() {
        println!("if-present {m}");
    }
    if let Some(n) = set.larger_than() {
        println!("larger-than {n} bytes");
    }
    for h in &cfg.hooks {
        println!(
            "hook       {} {} {:?} timeout {}s",
            h.name,
            crate::hooks::phase(h.when),
            h.command,
            h.timeout.as_secs()
        );
    }
    for t in tests {
        let m = set.matching(t);
        if m.is_empty() {
            println!("test       {t}: included");
        } else {
            for (origin, glob) in m {
                println!("test       {t}: excluded by {glob} ({origin})");
            }
        }
    }
    Ok(Exit::Ok)
}
