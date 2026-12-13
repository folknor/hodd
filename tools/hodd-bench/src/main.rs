//! Single-run driver for the opt-in production pipeline benchmark.

use std::{
    io::{self, Write},
    path::PathBuf,
};

use anyhow::Result;
use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, ValueEnum)]
enum Scenario {
    Steady,
    SlowHead,
    SlowSink,
    Cancel,
}

impl Scenario {
    fn as_str(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::SlowHead => "slow-head",
            Self::SlowSink => "slow-sink",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Parser)]
struct Args {
    fixture: PathBuf,
    #[arg(value_enum)]
    scenario: Scenario,
    cycles: usize,
}

#[expect(
    clippy::disallowed_methods,
    reason = "hodd-bench writes its command result as JSON to stdout"
)]
fn main() -> Result<()> {
    let args = Args::parse();
    let report =
        hodd_repo::bench::run_pipeline(&args.fixture, args.scenario.as_str(), args.cycles)?;
    writeln!(io::stdout().lock(), "{report}")?;
    Ok(())
}
