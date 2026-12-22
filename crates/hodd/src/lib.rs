//! hodd: backup of Windows servers into restic-format repositories.
//!
//! `hodd backup` is the supervisor: run lock, journal, hooks, deadline, status. The
//! archive runs in a `hodd worker` child that reads its job from stdin.
//! The repository layer is hodd-repo, an in-process fork of rustic_core and the
//! rustic_backend local backend. Stock restic must be able to restore what hodd writes.
//! Use stock restic for restore. The Linux `rest_server` integration test exercises
//! that contract.
//!
//! The program lives in this library; the `hodd` and `hodd-test` binaries are entry
//! points that call [`main`] with the [`Binary`] they are.

#![deny(unsafe_code)]

mod cli;
mod commands;
mod config;
mod deadline;
mod eventlog;
mod exit;
mod hooks;
#[cfg(any(windows, test))]
mod image;
mod interrupt;
mod journal;
mod lock;
mod logging;
#[cfg(target_os = "linux")]
mod maintenance;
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

/// Which executable is running: it decides whether the test seams are read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Binary {
    /// `hodd`, the shipped binary: it never reads a seam variable.
    #[default]
    Shipped,
    /// `hodd-test`, the end-to-end and benchmark driver: `hodd` plus the
    /// environment-selected test seams. Its worker child is the same driver.
    Driver,
}

/// Runs the command line of the process as `binary`.
pub fn main(binary: Binary) -> std::process::ExitCode {
    let cli = cli::Cli::parse();
    let role = if matches!(cli.command, cli::Command::Worker) {
        logging::Role::Relayed
    } else {
        logging::Role::Owner
    };
    logging::init(cli.verbose, role);
    #[cfg(windows)]
    if binary == Binary::Driver
        && matches!(
            cli.command,
            cli::Command::Worker | cli::Command::Backup { .. }
        )
    {
        interrupt::trace_driver(role == logging::Role::Relayed);
    }
    // Before any command does work; `hodd` itself has none and always gets the defaults.
    let code = match worker::seams::read(binary) {
        Ok(seams) => commands::dispatch(cli, seams),
        // A worker reports it on the protocol too, for the supervisor that spawned it.
        Err(e) if role == logging::Role::Relayed => worker::fatal(e),
        Err(e) => {
            log::error!("{e}");
            exit::Exit::Fatal
        }
    };
    std::process::ExitCode::from(code.code())
}
