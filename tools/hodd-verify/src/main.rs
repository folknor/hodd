//! Behaviour checks for the hodd repository backup pipelines.

use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    process::{Command, ExitCode},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use hodd_repo::verify::{CASES, run_case};

fn supervise(case: &str, root: &Path) -> Result<()> {
    let work = tempfile::Builder::new()
        .prefix("hodd-verify-")
        .tempdir_in(root)?;
    let mut child = Command::new(env::current_exe()?)
        .arg("--case-child")
        .arg(case)
        .arg(work.path())
        .env("RUST_BACKTRACE", "0")
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "case exited with {status}");
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("watchdog timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn run() -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "parse verifier argv and preserve the scratch path"
    )]
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [flag, case, work] = args.as_slice()
        && flag == "--case-child"
    {
        return run_case(
            case.to_str().context("non-Unicode case name")?,
            Path::new(work),
        );
    }
    if args.as_slice() == ["--list"] || args.as_slice() == ["--help"] {
        writeln!(
            io::stdout().lock(),
            "Usage: brokkr run verify [all | CASE ...]"
        )?;
        for case in CASES {
            writeln!(io::stdout().lock(), "  {case}")?;
        }
        return Ok(());
    }
    let cases = if args.is_empty() || args.as_slice() == ["all"] {
        CASES.to_vec()
    } else {
        args.iter()
            .map(|name| {
                let name = name.to_str().context("non-Unicode case name")?;
                ensure!(CASES.contains(&name), "unknown case {name}");
                Ok(name)
            })
            .collect::<Result<Vec<_>>>()?
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/verify");
    fs::create_dir_all(&root)?;
    let mut failures = 0;
    for case in cases {
        writeln!(io::stdout().lock(), "RUN  {case}")?;
        match supervise(case, &root) {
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
