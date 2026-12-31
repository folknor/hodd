//! Single-run driver for the opt-in production pipeline benchmark.

use std::{
    io::{self, Write},
    path::PathBuf,
};

use anyhow::Result;
use clap::Parser;
use hodd_repo::bench::{Scenario, run_pipeline};

#[derive(Parser)]
struct Args {
    fixture: PathBuf,
    scenario: Scenario,
    cycles: usize,
}

#[expect(
    clippy::disallowed_methods,
    reason = "hodd-bench writes its command result as JSON to stdout"
)]
fn main() -> Result<()> {
    let args = Args::parse();
    let report = run_pipeline(&args.fixture, args.scenario, args.cycles)?;
    writeln!(io::stdout().lock(), "{report}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use anyhow::Context;
    use hodd_repo::bench::MAX_CYCLES;

    use super::*;

    /// Brokkr refuses a bad parameter before a release build, so it has its own copy of what the
    /// programs accept.
    #[test]
    fn bench_parameters_match_the_programs() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |path: &str| fs::read_to_string(root.join(path)).context(path.to_owned());
        let benches: toml::Table = read("brokkr.d/benches.toml")?.parse()?;
        let param = |bench: &str, name: &str| {
            benches["bench"][bench]["params"][name]
                .as_table()
                .context("parameter table")
                .cloned()
        };

        let choices = param("pipeline", "scenario")?["choices"].clone();
        assert_eq!(
            choices.try_into::<Vec<String>>()?,
            Scenario::ALL.map(Scenario::name)
        );
        for scenario in Scenario::ALL {
            assert_eq!(scenario.name().parse::<Scenario>()?, scenario);
        }
        let cycles = param("pipeline", "cycles")?["max"].as_integer();
        assert_eq!(cycles, Some(i64::try_from(MAX_CYCLES)?));

        let recipe =
            |name: &str| -> Result<serde_json::Value> { Ok(serde_json::from_str(&read(name)?)?) };
        let files = param("backup", "files")?["max"].as_integer();
        assert_eq!(
            files,
            recipe("benches/fixtures/small-v1.json")?["files"].as_i64()
        );
        let mib = param("backup", "mib")?["max"].as_integer();
        let file_bytes = recipe("benches/fixtures/large-mixed-v1.json")?["file_bytes"].as_i64();
        assert_eq!(mib.map(|mib| mib * 1024 * 1024), file_bytes);
        Ok(())
    }
}
