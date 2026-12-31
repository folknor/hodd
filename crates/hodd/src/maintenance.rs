//! Offline repository maintenance using stock restic on the NAS.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args as ClapArgs;

use hodd_repo::backends::LocalBackend;
use hodd_repo::{FileType, ReadBackend};

use crate::config::PasswordFormat;
use crate::repo::RepoTarget;
use crate::{exit::Exit, protocol::tags::HODD_TAG};
use retention::Period;

mod retention;

/// How long a temporary file must have gone unwritten to count as left by a killed upload.
const LEFTOVER_AGE: Duration = Duration::from_hours(24);

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Absolute path to the local restic repository on the NAS.
    #[arg(long)]
    repository: PathBuf,
    /// File containing the repository password.
    #[arg(long)]
    password_file: PathBuf,
    /// Stock restic executable.
    #[arg(long, default_value = "restic")]
    restic: PathBuf,
    /// Keep snapshots within this duration of the newest non-future snapshot per group (e.g. 1m7d).
    #[arg(long, default_value = "30d", value_parser = parse_keep_within)]
    keep_within: String,
    /// Minimum number of recent snapshots to keep per host and path group.
    #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
    keep_last: u32,
    /// Daily snapshots to keep per group.
    #[arg(long, default_value_t = 14)]
    keep_daily: u32,
    /// Weekly snapshots to keep per group.
    #[arg(long, default_value_t = 8)]
    keep_weekly: u32,
    /// Monthly snapshots to keep per group.
    #[arg(long, default_value_t = 12)]
    keep_monthly: u32,
    /// Yearly snapshots to keep per group.
    #[arg(long, default_value_t = 0)]
    keep_yearly: u32,
    /// Read and verify all indexed pack data in every check. With `--apply`, the check before
    /// retention always does; this adds a second full read after prune.
    #[arg(long)]
    read_data: bool,
    /// Apply retention and prune, and remove temporary files of interrupted uploads. By
    /// default, preview all three.
    #[arg(long)]
    apply: bool,
}

fn parse_keep_within(value: &str) -> Result<String, &'static str> {
    const INVALID: &str =
        "use a positive duration with distinct y, m, d or h units and counts of 1 to 65535";
    let mut seen = [false; 4];
    if value.is_empty() {
        return Err(INVALID);
    }
    for component in value
        .as_bytes()
        .split_inclusive(|byte| !byte.is_ascii_digit())
    {
        let (&unit, count) = component.split_last().ok_or(INVALID)?;
        let index = match unit {
            b'y' => 0,
            b'm' => 1,
            b'd' => 2,
            b'h' => 3,
            _ => return Err(INVALID),
        };
        let count = std::str::from_utf8(count)
            .ok()
            .and_then(|count| count.parse::<u16>().ok());
        if seen[index] || !matches!(count, Some(1..)) {
            return Err(INVALID);
        }
        seen[index] = true;
    }
    Ok(value.to_owned())
}

pub fn run(args: &Args) -> Result<Exit> {
    log::info!("Starting maintenance of {}", args.repository.display());
    ensure!(
        args.repository.is_absolute() && args.repository.is_dir(),
        "--repository must name an existing absolute local directory"
    );
    ensure!(
        args.password_file.is_file(),
        "--password-file must name an existing file"
    );

    // Serialize hodd maintenance on the directory across all steps, even when invoked
    // through different paths. Each restic command also takes its usual repository lock.
    let directory = File::open(&args.repository).context("open repository directory")?;
    directory
        .try_lock()
        .context("lock repository directory for hodd maintenance")?;

    let had_snapshots = has_snapshots(&args.repository)?;

    if args.apply {
        log::info!(
            "Before deleting anything, maintenance will read every indexed pack. This can take hours."
        );
    }
    let supported = include_str!("../../../scripts/interop-versions.env")
        .lines()
        .find_map(|line| line.strip_prefix("RESTIC_VERSION="))
        .context("missing restic version in build pins")?;
    report_version(&args.restic, supported);

    let check = |read_data: bool| restic(args, "check", read_data.then_some("--read-data"), false);
    let plan = |preflight| {
        retain(args, preflight)
            .with_context(|| format!("snapshot retention (hodd supports restic {supported})"))
    };
    let full_read = args.apply || args.read_data;
    if full_read {
        // Reject unusable restic output before reading every pack. Discard this plan:
        // a direct writer could change snapshots during the read, so list and plan again.
        plan(true)?;
    }
    // Prune picks which copy of a duplicated blob survives from the index alone, so a rotted
    // or forged copy can outlive the good one, and a structural check does not notice. Read
    // every indexed pack while the originals still exist: then any copy prune keeps was good.
    check(full_read).context("pre-maintenance integrity check")?;

    // Before prune, which needs room for the packs it writes.
    leftover_uploads(&args.repository, args.apply);

    plan(false)?;

    // The steps above can take hours, and retention keeps a snapshot of every group. Restic
    // lists the directories once more itself, so this cannot rule out a volume that goes
    // away right now.
    ensure!(
        has_snapshots(&args.repository)? || !had_snapshots,
        "all snapshots in {} disappeared during maintenance. Check that its volumes are mounted. Nothing was pruned.",
        args.repository.display()
    );
    // Restic may remove unindexed packs before it repacks. The initial check
    // therefore has to establish coverage of all referenced blobs from the
    // indexes alone, even if an unindexed pack still holds a recoverable copy.
    restic(args, "prune", [], !args.apply).context("repository prune")?;
    if args.apply {
        // Reading here can only report damage, no longer prevent it, and costs a second pass
        // over the whole repository. It covers the packs prune wrote, so it stays available.
        check(args.read_data).context("post-maintenance integrity check")?;
    }

    Ok(Exit::Ok)
}

/// Whether the repository lists any snapshot file, readable or not. Fails if prune would take
/// a part of the repository that is not there for an empty one.
///
/// Restic and hodd both list a missing directory as empty. Without snapshots every pack is
/// unused, so prune would delete all data, and the check before it finds nothing wrong. An
/// unmounted volume can look like that, with the directory missing or empty. So can a
/// repository whose first backup never finished. The two cannot be told apart, and keeping
/// the data is right for both.
///
/// This catches total loss of the snapshot listing. Detecting an individual
/// disappearance would require an independent record of publications and
/// deliberate removals. No backup host's bounded journal supplies that.
fn has_snapshots(repository: &Path) -> Result<bool> {
    for tpe in [
        FileType::Key,
        FileType::Snapshot,
        FileType::Index,
        FileType::Pack,
    ] {
        let dir = repository.join(tpe.dirname());
        let meta = std::fs::metadata(&dir).with_context(|| {
            format!(
                "the repository has no usable directory {}. Check that its volume is mounted",
                dir.display()
            )
        })?;
        ensure!(meta.is_dir(), "{} is not a directory", dir.display());
    }
    let backend = LocalBackend::new(repository);
    let is_empty = |tpe| -> Result<bool> {
        let files = backend
            .list_with_size(tpe)
            .map_err(|err| anyhow!(err.display_log()))?;
        Ok(files.is_empty())
    };
    if !is_empty(FileType::Snapshot)? {
        return Ok(true);
    }
    ensure!(
        is_empty(FileType::Pack)?,
        "{} holds backup data but no snapshots, so prune would delete all of it. Check that every volume of the repository is mounted. If no backup has finished yet, run maintenance after the first one has",
        repository.display()
    );
    Ok(false)
}

/// Deletes the snapshots that restic's policy removes, without those that [`retention`]
/// spares. Reports every decision, and without `--apply` does no more than that.
fn retain(args: &Args, preflight: bool) -> Result<()> {
    let periods = [
        ("--keep-daily", args.keep_daily, Period::Day),
        ("--keep-weekly", args.keep_weekly, Period::Week),
        ("--keep-monthly", args.keep_monthly, Period::Month),
        ("--keep-yearly", args.keep_yearly, Period::Year),
    ];
    let mut options = vec![
        "--json".to_owned(),
        "--tag".to_owned(),
        HODD_TAG.to_owned(),
        "--group-by=host,paths".to_owned(),
        format!("--keep-within={}", args.keep_within),
        format!("--keep-last={}", args.keep_last),
    ];
    options.extend(
        periods
            .iter()
            .map(|(option, count, _)| format!("{option}={count}")),
    );
    let mut command = restic_command(args, "forget", options.iter().map(String::as_str), true);
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("run restic forget ({})", args.restic.display()))?;
    ensure!(
        output.status.success(),
        "restic forget exited with {}",
        output.status
    );

    let password = crate::password::load(&args.password_file, PasswordFormat::Plain)?;
    let repo = crate::repo::open_typed(
        &RepoTarget::Local(args.repository.clone()),
        &hodd_repo::Credentials::password(&*password),
        None,
        Arc::new(hodd_repo::log_read_warning),
        None,
    )
    .map_err(|err| anyhow!(err.into_report().1))?;
    let listing = repo
        .get_all_snapshots()
        .map_err(|err| anyhow!(err.display_log()))?;
    let selected: Vec<Period> = periods
        .iter()
        .filter(|(_, count, _)| *count > 0)
        .map(|&(_, _, period)| period)
        .collect();
    let plan = retention::plan(&output.stdout, &listing, &selected)?;
    if preflight {
        return Ok(());
    }

    let mut remove = Vec::new();
    for decisions in plan.iter().map(|group| &group.decisions) {
        if let Some(newest) = decisions.last() {
            log::info!(
                "Snapshots of host {:?}, paths {}",
                newest.snapshot.hostname,
                newest.snapshot.paths
            );
        }
        for decision in decisions {
            let (id, time) = (decision.id(), decision.snapshot.time.timestamp());
            let quality = decision.quality();
            if decision.reasons.is_empty() {
                log::info!("remove {id} {time} ({quality})");
                remove.push(id);
            } else {
                let reasons = decision.reasons.join(", ");
                log::info!("keep   {id} {time} ({quality}): {reasons}");
            }
        }
    }
    log::info!(
        "Retention {} {} snapshots",
        if args.apply {
            "removes"
        } else {
            "would remove"
        },
        remove.len()
    );
    if args.apply {
        // Restic applies no policy to named snapshots. The batches keep the command line
        // within the system's limit.
        for ids in remove.chunks(1000) {
            restic(args, "forget", ids.iter().map(String::as_str), false)?;
        }
    }
    Ok(())
}

/// Reports the temporary files that killed uploads left in the repository, and with `apply`
/// removes them. Restic's prune leaves them alone, and a backup may not touch them.
///
/// What makes this safe is the same as for prune: nothing else uses the repository. The age
/// is a margin on top. A file that stays only costs space, so no failure here stops
/// maintenance.
fn leftover_uploads(repository: &Path, apply: bool) {
    let found = LocalBackend::new(repository).leftover_uploads(LEFTOVER_AGE);
    for err in &found.errors {
        log::warn!("Could not look for leftover temporary files in {err}");
    }
    if found.files.is_empty() {
        return;
    }
    let size: u64 = found.files.iter().map(|file| file.size).sum();
    log::info!(
        "Temporary files of interrupted uploads: {} files, {size} bytes",
        found.files.len()
    );
    if !apply {
        return;
    }
    let mut removed = 0;
    for file in &found.files {
        log::info!("Removing temporary upload file {}", file.path.display());
        match std::fs::remove_file(&file.path) {
            Ok(()) => removed += 1,
            Err(err) => log::warn!("Could not remove {}: {err}", file.path.display()),
        }
    }
    log::info!("Removed {removed} temporary files");
}

fn report_version(executable: &Path, supported: &str) {
    match restic_process(executable).arg("version").output() {
        Ok(output) if output.status.success() => {
            let line = String::from_utf8_lossy(&output.stdout);
            let mut words = line.split_whitespace();
            if words.next() == Some("restic") && words.next() == Some(supported) {
                log::info!("{}", line.trim());
            } else {
                log::warn!(
                    "Unexpected restic version output {:?}. Hodd supports restic {supported}. Continuing maintenance.",
                    line.trim()
                );
            }
        }
        Ok(output) => log::warn!(
            "restic version exited with {}. Hodd supports restic {supported}. Continuing maintenance.",
            output.status
        ),
        Err(err) => log::warn!(
            "Could not run restic version: {err}. Hodd supports restic {supported}. Continuing maintenance."
        ),
    }
}

fn restic<'a>(
    args: &Args,
    action: &str,
    options: impl IntoIterator<Item = &'a str>,
    dry_run: bool,
) -> Result<()> {
    let status = restic_command(args, action, options, dry_run)
        .status()
        .with_context(|| format!("run restic {action} ({})", args.restic.display()))?;
    ensure!(status.success(), "restic {action} exited with {status}");
    Ok(())
}

fn restic_command<'a>(
    args: &Args,
    action: &str,
    options: impl IntoIterator<Item = &'a str>,
    dry_run: bool,
) -> Command {
    let mut repository = OsString::from("local:");
    repository.push(&args.repository);
    let mut command = restic_process(&args.restic);
    command
        .arg("--no-cache")
        .arg("--repo")
        .arg(repository)
        .arg("--password-file")
        .arg(&args.password_file)
        .arg(action)
        .args(options)
        .args(dry_run.then_some("--dry-run"))
        .stdin(Stdio::null());
    command
}

fn restic_process(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command.env_clear();
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        command.env("TMPDIR", tmpdir);
    }
    command.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
}
