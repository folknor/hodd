//! Single-run driver for the opt-in production pipeline benchmark.

use std::{
    io::{self, Write},
    path::PathBuf,
};

use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
struct Args {
    fixture: PathBuf,
    scenario: String,
    cycles: usize,
}

#[expect(
    clippy::disallowed_methods,
    reason = "hodd-bench writes its command result as JSON to stdout"
)]
fn main() -> Result<()> {
    let args = Args::parse();
    let report = hodd_repo::bench::run_pipeline(&args.fixture, &args.scenario, args.cycles)?;
    writeln!(io::stdout().lock(), "{report}")?;
    Ok(())
}
