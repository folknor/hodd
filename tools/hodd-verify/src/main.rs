//! Behaviour checks for the hodd repository backup pipelines.

use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
    path::Path,
    process::{Command, ExitCode},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use hodd_repo::verify::{ACTIVE_GATE_PREFIX, CASES, Case, run_case};
use hodd_test_fixture::TestDir;

fn supervise(case: &str) -> Result<()> {
    let work = TestDir::new()?;
    // The case stays in the supervisor's process group, so a terminal interrupt still
    // reaches it.
    let mut child = Command::new(env::current_exe()?)
        .arg("--case-child")
        .arg(case)
        .arg(work.path())
        .env("RUST_BACKTRACE", "0")
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "case exited with {status}");
            return Ok(());
        }
        if Instant::now() >= deadline {
            // Kill the stock restic processes the case started before the case itself, so
            // a hung restic is not orphaned.
            let descendants = kill_descendants(child.id());
            let _ = child.kill();
            let _ = child.wait();
            let timeout = match active_gates(work.path()) {
                Ok(gates) => match gates.as_slice() {
                    [] => "watchdog timed out".to_owned(),
                    [gate] => format!("watchdog timed out at gate {gate}"),
                    _ => format!("watchdog timed out at gates {}", gates.join(", ")),
                },
                Err(err) => {
                    format!("watchdog timed out; could not read active gate markers: {err:#}")
                }
            };
            match descendants {
                Ok(()) => bail!("{timeout}"),
                Err(err) => bail!("{timeout}; descendants may survive: {err:#}"),
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn active_gates(work: &Path) -> Result<Vec<String>> {
    let mut gates = Vec::new();
    for entry in std::fs::read_dir(work)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(ACTIVE_GATE_PREFIX)
        {
            continue;
        }
        let gate = std::fs::read_to_string(entry.path())?;
        if !gate.is_empty() {
            gates.push(gate);
        }
    }
    gates.sort();
    gates.dedup();
    Ok(gates)
}

/// Every process below `pid`, from Linux procfs `children` lists. A task or process that
/// exits during the walk is skipped, not an error.
fn descendants(pid: u32, found: &mut Vec<u32>) -> Result<()> {
    let tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        tasks => tasks?,
    };
    for task in tasks {
        let children = match std::fs::read_to_string(task?.path().join("children")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            children => children?,
        };
        for child in children.split_whitespace() {
            let child: u32 = child.parse()?;
            found.push(child);
            descendants(child, found)?;
        }
    }
    Ok(())
}

/// Whether every thread of `pid` is in procfs state `T` (stopped). The state follows the
/// parenthesised command name in `stat`.
fn stopped(pid: u32) -> Result<bool> {
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        let stat = match std::fs::read_to_string(task?.path().join("stat")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            stat => stat?,
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .context("unparsable procfs stat")?;
        // Stopped, or a thread already exiting that can spawn nothing.
        if !matches!(state, "T" | "t" | "Z" | "X") {
            return Ok(false);
        }
    }
    Ok(true)
}

fn signal(name: &str, pids: &[u32]) -> Result<()> {
    let status = Command::new("kill")
        .arg(format!("-{name}"))
        .arg("--")
        .args(pids.iter().map(u32::to_string))
        .status()
        .context("run kill")?;
    ensure!(
        status.success(),
        "kill -{name} {pids:?} exited with {status}"
    );
    Ok(())
}

/// Stop the case first, so it cannot start another restic while its descendants are
/// listed, then kill every descendant. The caller kills the case itself.
fn kill_descendants(pid: u32) -> Result<()> {
    signal("STOP", &[pid])?;
    // Delivery is asynchronous: list nothing until every thread of the case reports stopped.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !stopped(pid)? {
        ensure!(Instant::now() < deadline, "case {pid} did not stop");
        thread::sleep(Duration::from_millis(5));
    }
    let mut found = Vec::new();
    descendants(pid, &mut found)?;
    if found.is_empty() {
        return Ok(());
    }
    signal("KILL", &found)
}

fn find_case(name: &OsStr) -> Result<&'static Case> {
    let name = name.to_str().context("non-Unicode case name")?;
    Case::find(name).with_context(|| format!("unknown case {name}"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the standalone verifier reports its case list, progress, and observations to stdout"
)]
fn run() -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "parse verifier argv and preserve the scratch path"
    )]
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [flag, case, work] = args.as_slice()
        && flag == "--case-child"
    {
        let result = run_case(find_case(case)?, Path::new(work))?;
        for observation in result.observations {
            writeln!(io::stdout().lock(), "{observation}")?;
        }
        return Ok(());
    }
    if args.as_slice() == ["--list"] || args.as_slice() == ["--help"] {
        writeln!(
            io::stdout().lock(),
            "Usage: brokkr run verify [all | CASE ...]"
        )?;
        for case in CASES {
            writeln!(io::stdout().lock(), "  {}", case.name())?;
        }
        return Ok(());
    }
    let cases = if args.is_empty() || args.as_slice() == ["all"] {
        CASES.iter().collect()
    } else {
        args.iter()
            .map(|name| find_case(name))
            .collect::<Result<Vec<_>>>()?
    };
    hodd_test_fixture::interop::restic()
        .context("the verifier checks every case with stock restic")?;
    let mut failures = 0;
    for case in cases.into_iter().map(Case::name) {
        writeln!(io::stdout().lock(), "RUN  {case}")?;
        match supervise(case) {
            Ok(()) => writeln!(io::stdout().lock(), "PASS {case}")?,
            Err(err) => {
                failures += 1;
                eprintln!("FAIL {case}: {err:#}");
            }
        }
    }
    ensure!(failures == 0, "{failures} case(s) failed");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}
