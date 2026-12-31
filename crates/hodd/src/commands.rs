//! Subcommand dispatch and the small commands.

// Command rendering goes through report and diagnostics go through the logger.
// The password prompt owns its interactive stderr exchange.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod config_json;
mod report;

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use hodd_repo::{ConfigOptions, KeyOptions, Repository, jiff::SignedDuration};

use crate::cli::{Cli, Command, PasswordAction};
use crate::config::Config;
use crate::exit::Exit;

pub fn dispatch(cli: Cli, seams: crate::worker::seams::Seams) -> Exit {
    let verbosity = cli.verbose;
    let r = match cli.command {
        #[cfg(target_os = "linux")]
        Command::Maintenance(args) => crate::maintenance::run(&args),
        #[cfg(target_os = "linux")]
        Command::Iso(args) => crate::iso::run(&args.output),
        #[cfg(any(windows, test))]
        Command::Image(args) => crate::image::run(&args, &seams.vss),
        Command::Worker => return crate::worker::run(&seams.worker),
        Command::Backup {
            config,
            dry_run,
            no_vss,
            task_time_limit_minutes,
        } => {
            return match Config::load(&config.config) {
                Ok(cfg) => crate::supervisor::backup(
                    &cfg,
                    crate::supervisor::Args {
                        dry_run,
                        no_vss,
                        task_time_limit_minutes,
                        verbosity,
                        vss_seams: seams.vss,
                        close_on_sigterm: seams.close_on_sigterm,
                        binary: seams.binary,
                    },
                ),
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
            action: PasswordAction::Set { config, http },
        } => password_set(&config.config, http),
        Command::Init { config } => init(&config.config),
        Command::Snapshots { config, json } => snapshots(&config.config, json),
        Command::CheckConfig {
            config,
            test_paths,
            task_time_limit,
            task_max_runtime,
            event_source,
            json,
        } => {
            if event_source {
                check_config(&config.config, &[], Report::EventSource, None)
            } else if json {
                check_config(&config.config, &[], Report::Json, None)
            } else if task_time_limit {
                check_config(&config.config, &[], Report::TaskTimeLimit, task_max_runtime)
            } else {
                check_config(&config.config, &test_paths, Report::Config, None)
            }
        }
        Command::DeriveTestConfig {
            config,
            output,
            repository_url,
            http_user,
            paths,
            extra_excludes,
            vss,
        } => derive_test_config(
            &config.config,
            &output,
            &crate::config::TestProfile {
                repository_url,
                http_user,
                paths,
                extra_excludes,
                vss,
            },
        ),
        Command::VssTest { config } => vss_test(&config.config, &seams.vss),
    };
    match r {
        Ok(e) => e,
        Err(e) => {
            log::error!("{e:#}");
            Exit::Fatal
        }
    }
}

/// Plain `status` is a report: it exits 0 once the report is printed, whatever the last
/// run did. `--max-age` checks the last complete backup recorded in the status file,
/// even if a later attempt failed. It exits 0 when the record is within the limit,
/// 30 (stale) when the record is absent or older, and 1 when freshness cannot be judged
/// (unreadable or missing status file, config error, unsupported status version,
/// malformed or future time). A backup whose snapshot was forgotten counts until a run
/// that lists the whole repository notices.
/// Age is measured from `last_success.time`: when the run recorded its commit, or, for a
/// run reconciled later, the snapshot's own time. The report prints before the verdict.
/// The config supplies the status location. The configured repository's identity is
/// unverified by this command.
fn status(path: &Path, json: bool, max_age: Option<SignedDuration>) -> Result<Exit> {
    let st = crate::status::read(&Config::locate_status(path)?)?;
    report::status(&st, json)?;
    let Some(max) = max_age else {
        return Ok(Exit::Ok);
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "--max-age measures against the reader's wall clock"
    )]
    let now = hodd_repo::jiff::Timestamp::now();
    Ok(match freshness(st.last_success.as_ref(), now, max) {
        Freshness::Fresh => Exit::Ok,
        Freshness::NoRecordedSuccess => {
            log::error!("no complete backup recorded; --max-age fails");
            Exit::Stale
        }
        Freshness::Stale(age) => {
            log::error!("last complete backup is {age:#} old, more than --max-age {max:#}");
            Exit::Stale
        }
        Freshness::Future => {
            // A clock that went backwards, or a snapshot stamped ahead: freshness is unknown.
            log::error!("last_success time is in the future; cannot judge --max-age");
            Exit::Fatal
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Freshness {
    Fresh,
    Stale(SignedDuration),
    /// The status attributes no complete backup to this history.
    NoRecordedSuccess,
    Future,
}

/// The `--max-age` decision over the recorded last success and the reader's clock. The
/// boundary is inclusive: a backup exactly `max` old is fresh. A malformed time was
/// already refused when the status was read.
fn freshness(
    last: Option<&crate::status::LastSuccess>,
    now: hodd_repo::jiff::Timestamp,
    max: SignedDuration,
) -> Freshness {
    let Some(last) = last else {
        return Freshness::NoRecordedSuccess;
    };
    let age = now.duration_since(last.time);
    if age.is_negative() {
        Freshness::Future
    } else if age <= max {
        Freshness::Fresh
    } else {
        Freshness::Stale(age)
    }
}

/// Reads a new password from stdin or an interactive console and stores it using the
/// configured password format. See `crate::password` for the Windows file protection.
fn password_set(path: &Path, http: bool) -> Result<Exit> {
    let files = Config::locate_passwords(path)?;
    let password_format = files.format;
    let (password_file, label) = if http {
        let file = files
            .http
            .context("--http needs [repository] http-user and http-password-file")?;
        (file, "HTTP password")
    } else {
        (files.repository, "repository password")
    };
    let pw = crate::password::read_new(label)?;
    crate::password::store(&password_file, password_format, &pw)?;
    log::info!("wrote {}", password_file.display());
    Ok(Exit::Ok)
}

/// Every failure exits 1: no table code describes creating a repository. 10 and 12 are
/// outcomes of opening one, and resuming an interrupted init checks the password only to
/// decide whether the lone existing key is this host's.
fn init(path: &Path) -> Result<Exit> {
    let cfg = Config::load(path)?;
    let host = cfg.snapshot_host()?;
    let crate::config::Unlocked {
        target,
        password: pw,
    } = cfg.repository.unlock()?;
    let be = target.backend()?;
    let repo = Repository::new(&hodd_repo::RepositoryOptions::default(), be)
        .init(
            pw.as_slice(),
            &KeyOptions::default().hostname(host),
            &ConfigOptions::default(),
        )
        .map_err(|e| anyhow!(e.display_log()))?;
    log::info!("initialised repository {}", repo.name);
    Ok(Exit::Ok)
}

fn snapshots(path: &Path, json: bool) -> Result<Exit> {
    let crate::config::Unlocked {
        target,
        password: pw,
    } = Config::load_snapshot_repository(path)?.unlock()?;
    // Listing can run alongside a backup or under another account. Leave its cache off.
    let repo = match crate::repo::open(
        &target,
        &hodd_repo::Credentials::password(&*pw),
        None,
        std::sync::Arc::new(hodd_repo::log_read_warning),
        None,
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
    let complete = listing.is_complete();
    let mut snaps = listing.snapshots;
    snaps.sort_by_key(|s| (s.time.timestamp(), s.id));
    report::snapshots(&snaps, json)?;
    // The readable ones are printed; unreadable files fail the command.
    for (id, e) in &listing.unreadable {
        log::error!(
            "snapshot file {} is unreadable: {}",
            id.to_hex().as_str(),
            e.display_log()
        );
    }
    if listing.omitted_unreadable != 0 {
        log::error!(
            "{} additional snapshot file(s) unreadable",
            listing.omitted_unreadable
        );
    }
    Ok(if complete { Exit::Ok } else { Exit::Fatal })
}

/// Creates a snapshot set for the configured roots with the configured writer policy,
/// prints devices and writers, and aborts it. Exits 22 on create failure, 1 on abort
/// problems or timeout, and 130 if interrupted. The interrupt handler stays installed
/// through the bounded abort wait.
fn vss_test(path: &Path, seams: &crate::worker::seams::VssSeams) -> Result<Exit> {
    let cfg = Config::load(path)?;
    // Installed before the set exists, so an interrupt cannot end the process with the
    // set held. `take()` ends the operation and reports a recorded interrupt in one
    // atomic swap, so no interrupt is lost between the check and the reset.
    crate::interrupt::install();
    let result = vss_test_inner(&cfg, &*crate::vss::system(seams));
    let interrupted = crate::interrupt::take();
    if interrupted {
        if let Err(e) = &result {
            log::error!("{e:#}");
        }
        log::warn!("interrupted");
        return Ok(Exit::Interrupted);
    }
    result
}

fn vss_test_inner(cfg: &Config, provider: &dyn crate::vss::Provider) -> Result<Exit> {
    let roots = cfg.validated_roots(|warning| log::warn!("{warning}"))?;
    let writers = crate::vss::writer_policy(&cfg.vss_writers);
    // No run deadline: hodd-vss's own default budget bounds the create, and a console
    // close ends the wait.
    let opts = crate::vss::Options {
        writers,
        deadline: crate::deadline::Deadline::never(),
    };
    let set = match provider.create_for(&roots, &opts, hodd_vss::BelowPartlyPresent::Refuse) {
        Ok(s) => s,
        Err(f) => {
            report::vss_failure(&f);
            return Ok(Exit::VssFailed);
        }
    };
    let label = set.created().label();
    if crate::interrupt::requested() {
        // Skip the report; the set is still released.
        return report::vss_release(abort(set, cfg), &label, cfg.vss_cleanup_timeout);
    }
    let output = report::vss_created(set.created());
    let release = abort(set, cfg);
    // A failed write of the set may still leave stdout able to report cleanup.
    let outcome = report::vss_release(release, &label, cfg.vss_cleanup_timeout)?;
    output?;
    Ok(outcome)
}

/// Aborts `set`, waiting at most `vss-cleanup-timeout`.
fn abort(set: Box<dyn crate::vss::ShadowSet>, cfg: &Config) -> crate::vss::Release {
    let wait = crate::deadline::Deadline::after(std::time::Instant::now(), cfg.vss_cleanup_timeout);
    crate::vss::release(set, crate::vss::Finish::Abort, wait)
}

/// What `check-config` prints after validating.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Report {
    /// The human-readable config and exclude report.
    Config,
    /// One integer: the scheduled task's time limit in minutes.
    TaskTimeLimit,
    /// One line: the event log source name.
    EventSource,
    /// One JSON document: every effective value and the state layout.
    Json,
}

/// Validates configuration and reads the password files under the calling account
/// without decrypting them. The human report expands host-rooted exclusions without the
/// FilesNotToBackup registry rules and shows hook programs and argument counts.
/// Script reports emit one value for the task time limit or event source, or the JSON
/// document of every effective value and state path. It opens no repository connection,
/// so the TLS trust the task account will see is proven only by something run under that
/// account against the repository (`snapshots` as SYSTEM, or the first backup).
fn check_config(
    path: &Path,
    tests: &[String],
    output: Report,
    task_max_runtime: Option<Duration>,
) -> Result<Exit> {
    // Single-value output gets no exclude warnings; JSON's go to stderr like the report's.
    let machine_output = matches!(output, Report::TaskTimeLimit | Report::EventSource);
    let cfg = Config::load(path)?;
    let host = cfg.snapshot_host()?;
    let roots = cfg.validated_roots(|warning| log::warn!("{warning}"))?;
    check_state_shape(&cfg)?;
    for password_file in cfg.repository.secret_files() {
        File::open(password_file)
            .and_then(|mut file| io::copy(&mut file, &mut io::sink()))
            .with_context(|| format!("reading password file {}", password_file.display()))?;
    }
    if !machine_output {
        // Only here, not on every backup: both configs work, and a warning that comes
        // with each run would teach its reader to skip warnings.
        if cfg.repository.url_holds_password() {
            log::warn!(
                "[repository] url holds the HTTP password in plain text; move it to http-user and http-password-file, and write that file with `hodd password set --http`"
            );
        }
        for tag in &cfg.ignored_tags {
            log::warn!("[backup] tags: `{tag}` is ignored; hodd sets it itself where it applies");
        }
    }

    let task_runtime = task_max_runtime.unwrap_or(cfg.max_runtime);
    if task_runtime < cfg.max_runtime {
        bail!(
            "--task-max-runtime ({task_runtime:?}) must be at least the configured max-runtime ({:?})",
            cfg.max_runtime
        );
    }

    // Resolve host-rooted preset patterns as a backup on this host would, so the
    // exclude report matches the real run.
    let mut rules = cfg.excludes.rules().clone();
    rules.host_paths = crate::platform::exclude_host_paths(|warning| {
        if !machine_output {
            log::warn!("{warning}");
        }
    });
    let (set, rejected) = hodd_source::ExcludeSet::compile(&rules)?;
    if cfg!(windows) && !machine_output {
        for warning in rejected {
            log::warn!("{warning}");
        }
    }
    match output {
        Report::Config => report::check_config(&cfg, &host, roots.as_paths(), &set, tests)?,
        Report::TaskTimeLimit => report::task_time_limit(task_runtime)?,
        Report::EventSource => report::event_source()?,
        Report::Json => config_json::print(&cfg, &host, roots.as_paths(), &set)?,
    }
    Ok(Exit::Ok)
}

/// Shape errors in the state layout that no account could get past: the state directory
/// existing as something other than a directory, or the status file as a directory.
/// Writability is not probed: check-config runs as the caller, not the task account, and
/// a probe would write into the production state directory.
fn check_state_shape(cfg: &Config) -> Result<()> {
    let state = cfg.state.path();
    if state.exists() && !state.is_dir() {
        bail!("state directory {} is not a directory", state.display());
    }
    let status = cfg.status_file(&cfg.state);
    if status.is_dir() {
        bail!("status file {} is a directory", status.display());
    }
    Ok(())
}

/// Writes the test config `derive_test_config` makes from the production config. The
/// output's directory must be empty or absent, so a test never inherits state or a
/// password file it did not create.
fn derive_test_config(
    path: &Path,
    output: &Path,
    profile: &crate::config::TestProfile,
) -> Result<Exit> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    let derived = crate::config::derive_test_config(&text, path, output, profile)?;
    // The same place as the output as written, which the derivation checked. Creating that
    // one could make directories the path only passes through, `cache/x` in `cache/x/../..`.
    let output = &crate::state::normalize(&std::path::absolute(output)?);
    let dir = output
        .parent()
        .context("test config path has no parent directory")?;
    crate::platform::create_private_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    if std::fs::read_dir(dir)?.next().is_some() {
        bail!(
            "{} is not empty; derive a test config into a fresh directory",
            dir.display()
        );
    }
    // The parameters of the test repository's URL may hold a secret.
    let mut file = crate::platform::create_private(output)
        .with_context(|| format!("creating {}", output.display()))?;
    io::Write::write_all(&mut file, derived.as_bytes())?;
    file.sync_all()?;
    log::info!("wrote {}", output.display());
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn status_command_fixture() -> Result<(hodd_test_fixture::TestDir, PathBuf, PathBuf)> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source)?;
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state)?;
        let config = dir.path().join("hodd.toml");
        let text = format!(
            concat!(
                "version = 1\n\n",
                "[repository]\n",
                "url = 'local:repo'\n",
                "password-file = 'password'\n",
                "host = 'test'\n\n",
                "[backup]\n",
                "paths = [{:?}]\n",
                "state-dir = 'state'\n",
            ),
            source.display().to_string()
        );
        std::fs::write(&config, text)?;
        Ok((dir, config, state.join("status.json")))
    }

    fn run_status_command(path: &Path, max_age: Option<SignedDuration>) -> Exit {
        dispatch(
            Cli {
                verbose: 0,
                command: Command::Status {
                    config: crate::cli::ConfigArg {
                        config: path.to_path_buf(),
                    },
                    json: false,
                    max_age,
                },
            },
            crate::worker::seams::Seams::default(),
        )
    }

    #[test]
    fn status_command_exits_fatal_for_status_version_mismatch() -> Result<()> {
        let (_dir, config, status_file) = status_command_fixture()?;
        std::fs::write(
            &status_file,
            format!(r#"{{"version":{}}}"#, crate::status::STATUS_VERSION + 1),
        )?;
        assert_eq!(
            run_status_command(&config, Some(SignedDuration::from_hours(24))).code(),
            Exit::Fatal.code()
        );
        Ok(())
    }

    #[test]
    fn status_command_exits_fatal_for_malformed_last_success_time() -> Result<()> {
        let (_dir, config, status_file) = status_command_fixture()?;
        let mut status = crate::status::Status::new(
            Some("test".into()),
            "run".into(),
            "started".into(),
            "finished".into(),
            0,
            crate::status::Commit::Committed,
        );
        status.last_success = Some(crate::status::LastSuccess {
            time: hodd_repo::jiff::Timestamp::UNIX_EPOCH,
            snapshot_id: Some("snapshot".into()),
        });
        let mut value = serde_json::to_value(&status)?;
        value["last_success"]["time"] = "not-a-time".into();
        std::fs::write(&status_file, serde_json::to_vec(&value)?)?;
        assert_eq!(
            run_status_command(&config, Some(SignedDuration::from_hours(24))).code(),
            Exit::Fatal.code()
        );
        Ok(())
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the max-age check compares against the real wall clock"
    )]
    fn status_max_age_accepts_a_recent_partial_run_with_a_prior_complete_success() -> Result<()> {
        let (_dir, config, status_file) = status_command_fixture()?;
        let last_success_time = hodd_repo::jiff::Timestamp::now();
        std::thread::sleep(Duration::from_millis(2));
        let partial_time = hodd_repo::jiff::Timestamp::now().to_string();
        let mut status = crate::status::Status::new(
            Some("test".into()),
            "recent-partial".into(),
            partial_time.clone(),
            partial_time,
            3,
            crate::status::Commit::Committed,
        );
        status.quality = Some(crate::journal::Quality::Partial);
        status.last_success = Some(crate::status::LastSuccess {
            time: last_success_time,
            snapshot_id: Some("older-complete".into()),
        });
        std::fs::write(&status_file, serde_json::to_vec(&status)?)?;
        assert_eq!(
            run_status_command(&config, Some(SignedDuration::from_hours(24))).code(),
            Exit::Ok.code()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_derived_test_config_is_private() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (dir, config, _) = status_command_fixture()?;
        let output = dir.path().join("smoke/smoke.toml");
        let profile = crate::config::TestProfile {
            repository_url: "local:other".into(),
            http_user: None,
            paths: Vec::new(),
            extra_excludes: Vec::new(),
            vss: None,
        };
        derive_test_config(&config, &output, &profile)?;
        let mode = std::fs::metadata(&output)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_test_config_is_not_derived_through_an_alias() -> Result<()> {
        use std::os::unix::fs::symlink;
        let (dir, config, _) = status_command_fixture()?;
        let at = |p: &str| dir.path().join(p);
        std::fs::create_dir_all(at("other/deep"))?;
        std::fs::create_dir(at("repo"))?;
        symlink(at("state"), at("alias"))?;
        symlink(at("other/deep"), at("link"))?;
        symlink(at("repo"), at("repo-alias"))?;
        let derive = |output: &str, repository: &str| {
            let profile = crate::config::TestProfile {
                repository_url: format!("local:{}", at(repository).display()),
                http_user: None,
                paths: Vec::new(),
                extra_excludes: Vec::new(),
                vss: None,
            };
            derive_test_config(&config, &at(output), &profile)
        };
        assert!(derive("alias/cache/t.toml", "test-repo").is_err());
        assert!(!at("state/cache").exists());
        assert!(derive("smoke/t.toml", "repo-alias").is_err());
        assert!(derive("smoke/t.toml", "repo-alias/nested").is_err());
        // As written this is `other/x`, normalized `x`.
        assert!(derive("link/../x/t.toml", "test-repo").is_err());
        assert!(!at("x").exists() && !at("other/x").exists() && !at("smoke").exists());

        for output in ["fresh/..", "fresh/t.toml/", "fresh/t.toml/."] {
            assert!(derive(output, "test-repo").is_err(), "{output}");
            assert!(!at("fresh").exists(), "{output}");
        }

        // Nothing is created where the path only passes through.
        derive("state/cache/probe/../../smoke/t.toml", "test-repo")?;
        assert!(at("state/smoke/t.toml").exists() && !at("state/cache").exists());
        derive("other/../smoke/t.toml", "test-repo")?;
        assert!(at("smoke/t.toml").exists());
        derive("link/t.toml", "test-repo")?;
        assert!(at("other/deep/t.toml").exists());
        Ok(())
    }

    #[test]
    fn status_command_accepts_an_invalid_exclude() -> Result<()> {
        let (_dir, config, status_file) = status_command_fixture()?;
        let text = std::fs::read_to_string(&config)?;
        std::fs::write(
            &config,
            format!("{text}\n[exclude]\nlarger-than = 'invalid'\n"),
        )?;
        let Err(error) = Config::load(&config) else {
            panic!("full config accepted an invalid exclude");
        };
        assert!(format!("{error:#}").contains("[exclude] larger-than"));
        let status = crate::status::Status::new(
            Some("test".into()),
            "run".into(),
            "started".into(),
            "finished".into(),
            0,
            crate::status::Commit::Committed,
        );
        std::fs::write(status_file, serde_json::to_vec(&status)?)?;
        assert_eq!(run_status_command(&config, None).code(), Exit::Ok.code());
        assert_eq!(
            run_status_command(&config, Some(SignedDuration::from_hours(24))).code(),
            Exit::Stale.code()
        );
        Ok(())
    }

    #[test]
    fn freshness_covers_every_branch() -> Result<()> {
        let now: hodd_repo::jiff::Timestamp = "2026-12-13T12:00:00Z".parse()?;
        let max = SignedDuration::from_hours(24);
        let at = |time: &str| -> Result<crate::status::LastSuccess> {
            Ok(crate::status::LastSuccess {
                time: time.parse()?,
                snapshot_id: None,
            })
        };
        assert_eq!(freshness(None, now, max), Freshness::NoRecordedSuccess);
        assert_eq!(
            freshness(Some(&at("2026-12-13T11:00:00Z")?), now, max),
            Freshness::Fresh
        );
        // Inclusive: exactly max old is fresh.
        assert_eq!(
            freshness(Some(&at("2026-12-12T12:00:00Z")?), now, max),
            Freshness::Fresh
        );
        assert_eq!(
            freshness(Some(&at("2026-12-11T12:00:00Z")?), now, max),
            Freshness::Stale(SignedDuration::from_hours(48))
        );
        assert_eq!(
            freshness(Some(&at("2026-12-13T12:00:01Z")?), now, max),
            Freshness::Future
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn config_reports_and_vss_test_reject_root_aliases() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let data = dir.path().join("source");
        let alias = dir.path().join("alias");
        std::fs::create_dir_all(data.join("child"))?;
        std::os::unix::fs::symlink(&data, &alias)?;
        std::fs::write(dir.path().join("password"), "password")?;
        let path = dir.path().join("hodd.toml");
        std::fs::write(
            &path,
            format!(
                "version = 1\n\n[repository]\nurl = 'local:repo'\npassword-file = 'password'\nhost = 'test'\n\
                 [backup]\npaths = ['{}', '{}']\n",
                data.display(),
                alias.join("child").display()
            ),
        )?;

        for output in [
            Report::Config,
            Report::TaskTimeLimit,
            Report::EventSource,
            Report::Json,
        ] {
            let Err(error) = check_config(&path, &[], output, None) else {
                panic!("check-config accepted overlapping roots");
            };
            assert!(
                matches!(
                    error.downcast_ref::<hodd_source::RootError>(),
                    Some(hodd_source::RootError::Alias(..))
                ),
                "{error:#}"
            );
        }
        let provider = crate::vss::system(&crate::worker::seams::VssSeams::default());
        let Err(error) = vss_test_inner(&Config::load(&path)?, &*provider) else {
            panic!("vss-test accepted overlapping roots");
        };
        assert!(
            matches!(
                error.downcast_ref::<hodd_source::RootError>(),
                Some(hodd_source::RootError::Alias(..))
            ),
            "{error:#}"
        );
        Ok(())
    }
}
