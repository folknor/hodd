//! Command output for operators and monitoring consumers.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::Result;
use hodd_repo::repofile::SnapshotFile;
use hodd_source::ExcludeSet;

use crate::config::Config;
use crate::exit::Exit;
use crate::protocol::ResolverSpec;
use crate::status::Status;
use crate::vss::{Created, Cutoff, Failure, Release};

fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(io::stdout().lock(), "{text}")?;
    Ok(())
}

pub(super) fn status(st: &Status, as_json: bool) -> Result<()> {
    if as_json {
        return json(st);
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "host       {}",
        st.host
            .as_deref()
            .unwrap_or("(unknown: host name lookup failed)")
    )?;
    writeln!(
        out,
        "run        {} ({} .. {})",
        st.run_id, st.started, st.finished
    )?;
    writeln!(
        out,
        "result     exit {} commit {} quality {} cleanup {}",
        st.exit_code,
        st.commit,
        st.quality
            .map_or_else(|| "-".into(), |quality| quality.to_string()),
        st.cleanup
    )?;
    writeln!(
        out,
        "snapshot   {}",
        st.snapshot_id.as_deref().unwrap_or("-")
    )?;
    match &st.last_success {
        Some(l) => writeln!(
            out,
            "last ok    {} {}",
            l.time,
            l.snapshot_id.as_deref().unwrap_or("-")
        )?,
        None => writeln!(out, "last ok    never")?,
    }
    for e in &st.errors {
        writeln!(out, "error      {e}")?;
    }
    for w in &st.warnings {
        writeln!(out, "warning    {w}")?;
    }
    for r in &st.unresolved_runs {
        writeln!(out, "unresolved {r}")?;
    }
    Ok(())
}

pub(super) fn snapshots(snaps: &[SnapshotFile], as_json: bool) -> Result<()> {
    if as_json {
        return json(snaps);
    }
    let mut out = io::stdout().lock();
    for s in snaps {
        let errors = s.summary.as_ref().map_or(0, |x| x.error_count);
        writeln!(
            out,
            "{}  {}  {:<12} errors={:<3} {}  [{}]",
            s.id.to_hex().as_str(),
            s.time.timestamp(),
            s.hostname,
            errors,
            s.paths.iter().cloned().collect::<Vec<_>>().join(" "),
            s.tags.iter().cloned().collect::<Vec<_>>().join(",")
        )?;
    }
    Ok(())
}

/// Task Scheduler's outer backstop for a run of `max_runtime` (design §6.5), in whole
/// minutes rounded up.
///
/// The registered task holds this value from the moment it was registered; `backup`
/// rereads the config every run and never sees the task's setting. Raising `max-runtime`
/// past what the registered limit covers lets Task Scheduler kill runs the config allows,
/// so the operator re-registers (design §6.5). A run-start check against a limit passed
/// on the task's command line would enforce this; it does not exist yet.
fn task_time_limit_minutes(max_runtime: Duration) -> u64 {
    const BACKSTOP_MARGIN_MINUTES: u64 = 30;
    max_runtime.as_secs().div_ceil(60) + BACKSTOP_MARGIN_MINUTES
}

pub(super) fn task_time_limit(max_runtime: Duration) -> io::Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        task_time_limit_minutes(max_runtime)
    )
}

pub(super) fn event_source() -> io::Result<()> {
    writeln!(io::stdout().lock(), "{}", crate::eventlog::SOURCE)
}

pub(super) fn check_config(
    cfg: &Config,
    host: &str,
    set: &ExcludeSet,
    tests: &[String],
) -> io::Result<()> {
    const CONFIG_LABEL_WIDTH: usize = "larger-than".len();
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} {}",
        "config",
        cfg.path.display()
    )?;
    writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {}", "host", host)?;
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} {}",
        "state dir",
        cfg.state_dir.display()
    )?;
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} {}",
        "status",
        cfg.status_file.display()
    )?;
    // What the scheduled task needs, not what it has: check-config never reads the task.
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} at least {} min (re-run register-task.ps1 if the task's is lower)",
        "task limit",
        task_time_limit_minutes(cfg.max_runtime)
    )?;
    // As recorded in `snapshot.paths`: the on-disk casing a run would use.
    for r in &hodd_source::canonical_roots(&cfg.roots) {
        writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {}", "root", r.display())?;
    }
    for (origin, glob) in set.patterns() {
        writeln!(
            out,
            "{:<CONFIG_LABEL_WIDTH$} {glob:<60} ({origin})",
            "exclude"
        )?;
    }
    for m in set.if_present() {
        writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {m}", "if-present")?;
    }
    if let Some(n) = set.larger_than() {
        writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {n} bytes", "larger-than")?;
    }
    for h in &cfg.hooks {
        // Arguments may carry credentials and this output gets pasted into tickets: show
        // the program and how many arguments follow, never their values.
        let mut argv = h.command.argv();
        let program = serde_json::to_string(&argv.next()).map_err(io::Error::other)?;
        let args = argv.count();
        writeln!(
            out,
            "{:<CONFIG_LABEL_WIDTH$} {} {} {program} ({args} arguments) timeout {}s",
            "hook",
            h.name,
            crate::hooks::phase(h.when),
            h.timeout.as_secs()
        )?;
    }
    for t in tests {
        let m = set.matching(t);
        if m.is_empty() {
            writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {t}: included", "test")?;
        } else {
            for (origin, glob) in m {
                writeln!(
                    out,
                    "{:<CONFIG_LABEL_WIDTH$} {t}: excluded by {glob} ({origin})",
                    "test"
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn vss_created(c: &Created) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "created     {}", c.label())?;
    match &c.resolver {
        ResolverSpec::Shadow { map } => {
            writeln!(
                out,
                "shadow map  {}",
                serde_json::to_string(map).map_err(io::Error::other)?
            )?;
        }
        ResolverSpec::Live => writeln!(out, "resolver    live files")?,
        ResolverSpec::Prefix { maps } => {
            for (root, mapped) in maps {
                writeln!(
                    out,
                    "root        {} mapped to {}",
                    root.display(),
                    mapped.display()
                )?;
            }
        }
    }
    for w in &c.writers {
        writeln!(
            out,
            "writer      {:<40} {:<28} {}{}",
            w.name,
            w.state,
            w.phase.as_deref().unwrap_or(""),
            w.failure
                .as_deref()
                .map(|f| format!(" failure {f}"))
                .unwrap_or_default()
        )?;
    }
    for f in &c.findings {
        writeln!(out, "finding     {f}")?;
    }
    for w in &c.warnings {
        writeln!(out, "warning     {w}")?;
    }
    Ok(())
}

pub(super) fn vss_failure(failure: &Failure) {
    // Keep the findings and the failure together on stderr when stdout is redirected.
    for finding in &failure.findings {
        log::error!("finding: {finding}");
    }
    log::error!("VSS snapshot set failed: {}", failure.message);
}

pub(super) fn vss_release(release: Release, label: &str, timeout: Duration) -> Result<Exit> {
    let mut out = io::stdout().lock();
    match release {
        Release::Aborted(f) if f.ok => {
            writeln!(out, "aborted     ok ({label})")?;
            Ok(Exit::Ok)
        }
        Release::Aborted(f) | Release::Completed(f) => {
            for message in &f.messages {
                writeln!(out, "cleanup     {label}: {message}")?;
            }
            Ok(Exit::Fatal)
        }
        Release::SpawnFailed(err) => {
            writeln!(
                out,
                "cleanup     {label}: could not start the release thread; abort was \
                 signalled without waiting: {err}"
            )?;
            Ok(Exit::Fatal)
        }
        Release::Unfinished { cutoff, .. } => {
            let bound = match cutoff {
                Cutoff::ConsoleClose => "the console close grace".to_string(),
                Cutoff::Timeout => format!("{}s", timeout.as_secs()),
            };
            writeln!(
                out,
                "cleanup     {label}: abort did not return within {bound}"
            )?;
            Ok(Exit::Fatal)
        }
    }
}
