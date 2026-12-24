//! Offline repository maintenance using stock restic on the NAS.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Args as ClapArgs;

use hodd_repo::backends::LocalBackend;

use crate::{exit::Exit, protocol::tags::HODD_TAG};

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

    let check = |read_data: bool| restic(args, "check", read_data.then_some("--read-data"), false);
    // Prune picks which copy of a duplicated blob survives from the index alone, so a rotted
    // or forged copy can outlive the good one, and a structural check does not notice. Read
    // every indexed pack while the originals still exist: then any copy prune keeps was good.
    check(args.apply || args.read_data).context("pre-maintenance integrity check")?;

    // Before prune, which needs room for the packs it writes.
    leftover_uploads(&args.repository, args.apply);

    // One policy for complete and partial snapshots, on purpose. Restic cannot tell them
    // apart (it does not know hodd's error counts), so sparing the complete one of a period
    // would mean that hodd picks what to delete, and that the repository grows by a second
    // copy per period. The docs say what a partial snapshot can displace.
    let keep_last = args.keep_last.to_string();
    let keep_daily = args.keep_daily.to_string();
    let keep_weekly = args.keep_weekly.to_string();
    let keep_monthly = args.keep_monthly.to_string();
    let keep_yearly = args.keep_yearly.to_string();
    restic(
        args,
        "forget",
        [
            "--tag",
            HODD_TAG,
            "--group-by",
            "host,paths",
            "--keep-within",
            &args.keep_within,
            "--keep-last",
            &keep_last,
            "--keep-daily",
            &keep_daily,
            "--keep-weekly",
            &keep_weekly,
            "--keep-monthly",
            &keep_monthly,
            "--keep-yearly",
            &keep_yearly,
        ],
        !args.apply,
    )
    .context("snapshot retention")?;

    restic(args, "prune", [], !args.apply).context("repository prune")?;
    if args.apply {
        // Reading here can only report damage, no longer prevent it, and costs a second pass
        // over the whole repository. It covers the packs prune wrote, so it stays available.
        check(args.read_data).context("post-maintenance integrity check")?;
    }

    Ok(Exit::Ok)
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
        match std::fs::remove_file(&file.path) {
            Ok(()) => removed += 1,
            Err(err) => log::warn!("Could not remove {}: {err}", file.path.display()),
        }
    }
    log::info!("Removed {removed} temporary files");
}

fn restic<'a>(
    args: &Args,
    action: &str,
    options: impl IntoIterator<Item = &'a str>,
    dry_run: bool,
) -> Result<()> {
    let mut repository = OsString::from("local:");
    repository.push(&args.repository);
    let mut command = Command::new(&args.restic);
    command.env_clear();
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        command.env("TMPDIR", tmpdir);
    }
    let status = command
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("--no-cache")
        .arg("--repo")
        .arg(repository)
        .arg("--password-file")
        .arg(&args.password_file)
        .arg(action)
        .args(options)
        .args(dry_run.then_some("--dry-run"))
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("run restic {action} ({})", Path::display(&args.restic)))?;
    ensure!(status.success(), "restic {action} exited with {status}");
    Ok(())
}
