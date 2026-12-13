//! Command line. Clap handles argument errors before command dispatch.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use hodd_repo::jiff::SignedDuration;

#[derive(Debug, Parser)]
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

#[derive(Debug, Subcommand)]
pub enum Command {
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
        /// Exit 1 unless the last complete backup is younger than this (e.g. `24h`).
        #[arg(long, value_parser = parse_max_age)]
        max_age: Option<SignedDuration>,
    },
    /// Manage the repository password file.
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
    /// Validate the config, snapshot host, backup roots and password file readability.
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
        #[arg(long, requires = "task_time_limit", value_parser = crate::units::parse_duration)]
        task_max_runtime: Option<Duration>,
        /// Print the Application event log source name on a single line.
        #[arg(long, conflicts_with_all = ["test_paths", "task_time_limit"])]
        event_source: bool,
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
    },
}

fn parse_max_age(value: &str) -> anyhow::Result<SignedDuration> {
    Ok(SignedDuration::try_from(crate::units::parse_duration(
        value,
    )?)?)
}
