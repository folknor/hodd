//! Command line. Clap handles argument errors before command dispatch.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use hodd_repo::jiff::SignedDuration;

#[derive(Parser)]
#[command(name = "hodd", version, about = "Backup to a restic-format repository")]
pub struct Cli {
    /// More log output from hodd: -v debug, -vv trace. Other crates log warnings only.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, clap::Args)]
pub struct ConfigArg {
    /// Configuration file.
    #[arg(long, default_value_os_t = crate::config::default_path())]
    pub config: PathBuf,
}

#[derive(Subcommand)]
pub enum Command {
    /// Check a local repository, preview retention and prune, or apply them offline.
    #[cfg(target_os = "linux")]
    Maintenance(crate::maintenance::Args),
    /// Build a bootable Linux recovery ISO with an embedded full backup.
    #[cfg(target_os = "linux")]
    Iso(crate::iso::Args),
    /// Image C: locally, capture a WIM to a share or build a VHDX from a WIM.
    #[cfg(any(windows, test))]
    Image(crate::image::Args),
    /// The scheduled run (supervisor).
    Backup {
        #[command(flatten)]
        config: ConfigArg,
        /// Read and chunk everything, write nothing to the repository.
        #[arg(long)]
        dry_run: bool,
        /// Read live files even if the config asks for VSS.
        #[arg(long)]
        no_vss: bool,
        /// The scheduled task's execution time limit in minutes, as registered by
        /// register-task.ps1; the run refuses to start when the config needs more.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        task_time_limit_minutes: Option<u64>,
    },
    /// Show the last run's status.
    Status {
        #[command(flatten)]
        config: ConfigArg,
        /// Print the raw status JSON.
        #[arg(long)]
        json: bool,
        /// Exit 30 (stale) unless the last complete backup is no older than this (e.g.
        /// `24h`); exit 1 if freshness cannot be judged.
        #[arg(long, value_parser = parse_max_age)]
        max_age: Option<SignedDuration>,
    },
    /// Manage the repository password file and the HTTP password file.
    Password {
        #[command(subcommand)]
        action: PasswordAction,
    },
    /// Initialise the repository (owner only).
    Init {
        #[command(flatten)]
        config: ConfigArg,
    },
    /// List snapshots.
    Snapshots {
        #[command(flatten)]
        config: ConfigArg,
        /// Print the snapshot listing as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Validate the config, snapshot host, backup roots and readability of the password files.
    /// Show compiled excludes by default.
    CheckConfig {
        #[command(flatten)]
        config: ConfigArg,
        /// Original paths to test against the excludes.
        #[arg(long = "test-path")]
        test_paths: Vec<String>,
        /// Print the scheduled task's execution time limit as a single integer in minutes.
        #[arg(long, conflicts_with = "test_paths")]
        task_time_limit: bool,
        /// Override the runtime used to calculate the task limit (at least the configured max-runtime).
        #[arg(long, requires = "task_time_limit", value_parser = parse_task_max_runtime)]
        task_max_runtime: Option<Duration>,
        /// Print the Application event log source name on a single line.
        #[arg(long, conflicts_with_all = ["test_paths", "task_time_limit"])]
        event_source: bool,
        /// Print every effective value and the state layout as one JSON document, for
        /// scripts. Warnings stay on stderr.
        #[arg(long, conflicts_with_all = ["test_paths", "task_time_limit", "event_source"])]
        json: bool,
    },
    /// Write a test config derived from the production config: another repository, the
    /// output's directory as state directory, no hooks, no maintenance window, no event log.
    DeriveTestConfig {
        #[command(flatten)]
        config: ConfigArg,
        /// Where to write the test config. Its directory must be empty or absent; it
        /// becomes the test's state directory and holds the test password files. Refused
        /// where the two configs' files would be in each other's way, also through links
        /// that exist now, or where a path cannot be resolved, as on an absent drive.
        #[arg(long)]
        output: PathBuf,
        /// The test repository. Refused if it is the production repository's endpoint or
        /// holds a user name or password.
        #[arg(long)]
        repository_url: String,
        /// The user name of the test server's HTTP login. Store its password with
        /// `hodd password set --http`.
        #[arg(long)]
        http_user: Option<String>,
        /// Replace the backup roots; the production excludes are then dropped.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Add an exclude glob, for example the test's own private files.
        #[arg(long = "extra-exclude")]
        extra_excludes: Vec<String>,
        /// Replace the VSS mode.
        #[arg(long, value_enum)]
        vss: Option<crate::config::VssMode>,
    },
    /// Create and abort a VSS snapshot set and print writers.
    VssTest {
        #[command(flatten)]
        config: ConfigArg,
    },
    /// Internal: the archive worker; reads its job from stdin.
    #[command(hide = true)]
    Worker,
}

#[derive(Debug, Subcommand)]
pub enum PasswordAction {
    /// Read the password from stdin or the console and write the password file.
    Set {
        #[command(flatten)]
        config: ConfigArg,
        /// Write the rest-server's HTTP password to `[repository] http-password-file`
        /// instead of the repository password.
        #[arg(long)]
        http: bool,
    },
}

fn parse_max_age(value: &str) -> anyhow::Result<SignedDuration> {
    Ok(SignedDuration::try_from(crate::units::parse_duration(
        value,
    )?)?)
}

fn parse_task_max_runtime(value: &str) -> anyhow::Result<Duration> {
    let runtime = crate::units::parse_duration(value)?;
    if i32::try_from(crate::supervisor::task_time_limit_minutes(runtime)).is_err() {
        anyhow::bail!("--task-max-runtime exceeds the supported task time limit");
    }
    Ok(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_age_rejects_signed_duration_overflow() {
        let value = "18446744073709551615s";
        assert!(crate::units::parse_duration(value).is_ok());
        assert!(parse_max_age(value).is_err());
    }

    #[test]
    fn task_max_runtime_uses_the_registered_task_limit_bound() -> Result<(), clap::Error> {
        let cli = Cli::try_parse_from([
            "hodd",
            "check-config",
            "--task-time-limit",
            "--task-max-runtime",
            "6h",
        ])?;
        assert!(matches!(
            cli.command,
            Command::CheckConfig {
                task_max_runtime: Some(runtime),
                ..
            } if runtime == Duration::from_secs(6 * 3600)
        ));

        assert!(
            Cli::try_parse_from([
                "hodd",
                "check-config",
                "--task-time-limit",
                "--task-max-runtime",
                "18446744073709551615s",
            ])
            .is_err()
        );
        Ok(())
    }
}
