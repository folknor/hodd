//! hodd: backup of Windows servers into restic-format repositories.
//!
//! `hodd backup` is the supervisor: run lock, journal, hooks, deadline, status. The
//! archive runs in a `hodd worker` child that reads its job from stdin.
//! The repository layer is hodd-repo, an in-process fork of rustic_core and the
//! rustic_backend local backend. Stock restic must be able to restore what hodd writes.
//! Use stock restic for restore. The Linux `rest_server` integration test exercises
//! that contract.

#![deny(unsafe_code)]

mod cli;
mod commands;
mod config;
mod deadline;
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
mod repo;
mod rest;
mod run_id;
mod state;
mod status;
mod supervisor;
mod units;
mod vss;
mod worker;

use clap::Parser;

fn main() -> std::process::ExitCode {
    let cli = cli::Cli::parse();
    let role = if matches!(cli.command, cli::Command::Worker) {
        logging::Role::Relayed
    } else {
        logging::Role::Owner
    };
    logging::init(cli.verbose, role);
    let code = commands::dispatch(cli);
    std::process::ExitCode::from(code.code())
}
