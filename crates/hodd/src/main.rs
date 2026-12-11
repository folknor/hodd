//! hodd: backup of Windows servers into restic-format repositories (docs/design.md).
//!
//! `hodd backup` is the supervisor (§6.1): run lock, journal, hooks, deadline, status. The
//! archive runs in a `hodd worker` child that reads its job from stdin.

#![deny(unsafe_code)]

mod cli;
mod commands;
mod config;
mod eventlog;
mod exit;
mod hooks;
mod interrupt;
mod journal;
mod lock;
mod logging;
mod password;
mod platform;
mod protocol;
mod replace;
mod repo;
mod rest;
mod status;
mod supervisor;
mod units;
mod vss;
mod worker;

use clap::Parser;

fn main() -> std::process::ExitCode {
    let cli = cli::Cli::parse();
    logging::init(cli.verbose);
    let code = commands::dispatch(cli);
    std::process::ExitCode::from(code.code())
}
