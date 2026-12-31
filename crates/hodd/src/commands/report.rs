//! Command output for operators and monitoring consumers.

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use hodd_repo::repofile::SnapshotFile;
use hodd_source::ExcludeSet;
use hodd_vss::Created;

use crate::config::Config;
use crate::exit::Exit;
use crate::status::Status;
use crate::supervisor::task_time_limit_minutes;
use crate::vss::{Failure, Release};

fn json<W: Write, T: serde::Serialize + ?Sized>(out: &mut W, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(out, "{text}")?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "status is operator output from the standalone hodd command"
)]
pub(super) fn status(st: &Status, as_json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    write_status(&mut out, st, as_json)
}

fn write_status<W: Write>(out: &mut W, st: &Status, as_json: bool) -> Result<()> {
    if as_json {
        return json(out, st);
    }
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
        crate::journal::Quality::label(st.quality),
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
    for f in &st.writer_findings {
        writeln!(out, "finding    {f}")?;
    }
    for h in st.hooks.iter().filter(|h| !h.ok) {
        writeln!(
            out,
            "hook log   {} {}",
            h.name,
            h.log
                .as_deref()
                .unwrap_or("(none: no output file was created)")
        )?;
    }
    for r in &st.unresolved_runs {
        writeln!(out, "unresolved {r}")?;
    }
    if st.omitted_unresolved_runs != 0 {
        writeln!(out, "unresolved {} more run(s)", st.omitted_unresolved_runs)?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "snapshot listings are operator output from the standalone hodd command"
)]
pub(super) fn snapshots(snaps: &[SnapshotFile], as_json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    write_snapshots(&mut out, snaps, as_json)
}

fn write_snapshots<W: Write>(out: &mut W, snaps: &[SnapshotFile], as_json: bool) -> Result<()> {
    if as_json {
        // Scripts read `original` as an id that survives a rewrite, so every snapshot has one
        // here: its own, unless restic rewrote it. In hodd itself its absence means that the
        // snapshot is as its backup wrote it.
        let mut snaps = snaps.to_vec();
        for s in &mut snaps {
            _ = s.original.get_or_insert(s.id);
        }
        return json(out, &snaps);
    }
    for s in snaps {
        // A rewrite by restic drops the count, so its absence there is not a zero.
        let errors = match &s.summary {
            Some(summary) if s.original.is_none() => summary.error_count.to_string(),
            _ => "?".to_string(),
        };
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

#[expect(
    clippy::disallowed_methods,
    reason = "the scheduled task consumes this hodd command output"
)]
pub(super) fn task_time_limit(max_runtime: Duration) -> io::Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        task_time_limit_minutes(max_runtime)
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "the event source is operator output from the standalone hodd command"
)]
pub(super) fn event_source() -> io::Result<()> {
    writeln!(io::stdout().lock(), "{}", crate::eventlog::SOURCE)
}

#[expect(
    clippy::disallowed_methods,
    reason = "configuration diagnostics are operator output from the standalone hodd command"
)]
pub(super) fn check_config(
    cfg: &Config,
    host: &str,
    roots: &[PathBuf],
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
    writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {}", "version", cfg.version)?;
    writeln!(out, "{:<CONFIG_LABEL_WIDTH$} {}", "host", host)?;
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} {}",
        "state dir",
        cfg.state.path().display()
    )?;
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} {}",
        "status",
        cfg.status_file(&cfg.state).display()
    )?;
    // What the scheduled task needs, not what it has: check-config never reads the task.
    writeln!(
        out,
        "{:<CONFIG_LABEL_WIDTH$} at least {} min (re-run register-task.ps1 if the task's is lower)",
        "task limit",
        task_time_limit_minutes(cfg.max_runtime)
    )?;
    // As recorded in `snapshot.paths`: the on-disk casing a run would use.
    for r in roots {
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
            h.when,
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

#[expect(
    clippy::disallowed_methods,
    reason = "VSS creation details are operator output from the standalone hodd command"
)]
pub(super) fn vss_created(c: &Created) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "created     {}", c.label())?;
    for (root, volume, device) in c.map.mappings() {
        writeln!(out, "shadow map  {root} -> {volume} -> {device}")?;
    }
    for w in &c.writers {
        writeln!(
            out,
            "writer      {:<40} {:<28} {}{}",
            w.identity.name,
            // Padding applies to text, not to these Display impls.
            w.state.to_string(),
            w.phase,
            if w.failure.is_ok() {
                String::new()
            } else {
                format!(" failure {}", w.failure)
            }
        )?;
    }
    for f in &c.findings {
        writeln!(out, "finding     {f}")?;
    }
    for w in c.details() {
        writeln!(out, "warning     {w}")?;
    }
    Ok(())
}

pub(super) fn vss_failure(failure: &Failure) {
    // Keep the findings and the failure together on stderr when stdout is redirected.
    for finding in failure.findings() {
        log::error!("finding: {finding}");
    }
    log::error!("VSS snapshot set failed: {failure}");
    for detail in failure.details() {
        log::error!("{detail}");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "VSS cleanup details are operator output from the standalone hodd command"
)]
pub(super) fn vss_release(release: Release, label: &str, timeout: Duration) -> Result<Exit> {
    let mut out = io::stdout().lock();
    match release {
        Release::Finished(f) => {
            for message in f.messages() {
                writeln!(out, "cleanup     {label}: {message}")?;
            }
            if !f.ok() {
                return Ok(Exit::Fatal);
            }
            writeln!(out, "aborted     ok ({label})")?;
            Ok(Exit::Ok)
        }
        Release::Unfinished { cutoff, .. } => {
            writeln!(
                out,
                "cleanup     {label}: abort did not return within {}",
                crate::vss::release_bound(cutoff, timeout)
            )?;
            Ok(Exit::Fatal)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{Cleanup, Commit, HookStatus, LastSuccess};

    #[test]
    fn status_json_output_parses_as_the_status() -> Result<()> {
        let mut status = Status::new(
            Some("db".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            3,
            Commit::Committed,
        );
        status.cleanup = Cleanup::Warnings;
        status.last_success = Some(LastSuccess {
            time: "2026-01-01T00:00:00Z".parse()?,
            snapshot_id: Some("snapshot".into()),
        });
        let mut output = Vec::new();
        write_status(&mut output, &status, true)?;
        assert_eq!(serde_json::from_slice::<Status>(&output)?, status);
        Ok(())
    }

    #[test]
    fn status_text_reports_missing_values_and_failure_details() -> Result<()> {
        let mut status = Status::new(
            None,
            "run-1".into(),
            "started".into(),
            "finished".into(),
            1,
            Commit::Not,
        );
        status.errors.push("scan failed".into());
        status.warnings.push("delayed".into());
        status.writer_findings.push("writer failed".into());
        status.hooks = vec![
            HookStatus {
                name: "before".into(),
                ok: true,
                secs: 1,
                error: None,
                log: Some("runs/run-1/before.log".into()),
            },
            HookStatus {
                name: "post".into(),
                ok: false,
                secs: 2,
                error: Some("exited with 1".into()),
                log: None,
            },
        ];
        status.unresolved_runs.push("previous-run".into());
        status.omitted_unresolved_runs = 2;

        let mut output = Vec::new();
        write_status(&mut output, &status, false)?;
        assert_eq!(
            String::from_utf8(output)?,
            concat!(
                "host       (unknown: host name lookup failed)\n",
                "run        run-1 (started .. finished)\n",
                "result     exit 1 commit not quality - cleanup ok\n",
                "snapshot   -\n",
                "last ok    never\n",
                "error      scan failed\n",
                "warning    delayed\n",
                "finding    writer failed\n",
                "hook log   post (none: no output file was created)\n",
                "unresolved previous-run\n",
                "unresolved 2 more run(s)\n",
            )
        );
        Ok(())
    }

    #[test]
    fn snapshots_json_gives_every_snapshot_an_original() -> Result<()> {
        let [own, earlier] = ["a", "b"].map(|digit| digit.repeat(64));
        let mut untouched = SnapshotFile::from_options(&hodd_repo::SnapshotOptions::default())?;
        untouched.id = own.parse()?;
        let mut rewritten = untouched.clone();
        rewritten.original = Some(earlier.parse()?);

        let mut output = Vec::new();
        write_snapshots(&mut output, &[untouched, rewritten], true)?;
        let shown: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(shown[0]["original"], own.as_str());
        assert_eq!(shown[1]["original"], earlier.as_str());
        assert_eq!(shown[1]["id"], own.as_str());
        Ok(())
    }

    #[test]
    fn snapshots_text_reports_ids_time_paths_tags_and_errors() -> Result<()> {
        let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut snapshot = SnapshotFile::from_options(&hodd_repo::SnapshotOptions::default())?;
        snapshot.id = id.parse()?;
        // A zoned time needs its bracketed zone annotation.
        snapshot.time = "2026-12-13T11:00:00+00:00[UTC]".parse()?;
        snapshot.hostname = "host".into();
        snapshot.paths = r"C:\Data,D:\Logs".parse()?;
        snapshot.tags = "daily,weekly".parse()?;
        snapshot
            .summary
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("snapshot options omitted the summary"))?
            .error_count = 2;

        let mut rewritten = snapshot.clone();
        rewritten.original = Some(snapshot.id);

        let mut output = Vec::new();
        write_snapshots(&mut output, &[snapshot, rewritten], false)?;
        assert_eq!(
            String::from_utf8(output)?,
            format!(
                "{id}  2026-12-13T11:00:00Z  host         errors=2   C:\\Data D:\\Logs  [daily,weekly]\n\
                 {id}  2026-12-13T11:00:00Z  host         errors=?   C:\\Data D:\\Logs  [daily,weekly]\n"
            )
        );
        Ok(())
    }
}
