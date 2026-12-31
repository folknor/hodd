//! End-to-end: the real `hodd` binary (supervisor + worker child) against a local
//! repository. Covers exit codes, status, journal reconciliation, parent selection and the
//! hook manifest check. The rest-server/restic interop test is in
//! `rest_server.rs`. Cases that need a test seam (fake VSS, a hanging worker) run the
//! `hodd-test` driver, built with the `test-seams` feature; the seam variable names are
//! spelled here independently of the binary, as wire assertions.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde_json::Value;

fn hodd_command() -> Command {
    command_for(env!("CARGO_BIN_EXE_hodd"))
}

/// The `hodd-test` driver: `hodd` plus the environment-selected test seams.
#[cfg(feature = "test-seams")]
fn driver_command() -> Command {
    command_for(env!("CARGO_BIN_EXE_hodd-test"))
}

fn command_for(exe: &str) -> Command {
    let mut command = Command::new(exe);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    #[cfg(windows)]
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    command
}

struct Env {
    dir: hodd_test_fixture::TestDir,
}

impl Env {
    fn new() -> Result<Self> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        fs::create_dir_all(d.join("data/sub"))?;
        fs::create_dir_all(d.join("data/stage"))?;
        fs::create_dir_all(d.join("state"))?;
        fs::write(d.join("data/a.txt"), b"alpha")?;
        fs::write(d.join("data/sub/b.txt"), b"beta")?;
        fs::write(d.join("data/sub/c.pst"), b"excluded")?;
        fs::write(d.join("pw"), b"secret\n")?;
        let e = Self { dir };
        e.write_config("off", "")?;
        Ok(e)
    }

    fn initialized() -> Result<Self> {
        static REPO: OnceLock<std::result::Result<FixtureFiles, String>> = OnceLock::new();
        let e = Self::new()?;
        let repo = REPO
            .get_or_init(|| {
                let result = (|| -> Result<_> {
                    let seed = Self::new()?;
                    let (code, err) = seed.hodd(&["init"])?;
                    anyhow::ensure!(code == 0, "hodd init exited {code}: {err}");
                    let mut files = FixtureFiles::default();
                    files.capture(seed.dir.path(), Path::new("repo"))?;
                    Ok(files)
                })();
                result.map_err(|err| format!("{err:#}"))
            })
            .as_ref()
            .map_err(|err| anyhow::anyhow!("initial repository fixture: {err}"))?;
        repo.materialize(e.dir.path())?;
        Ok(e)
    }

    fn with_complete_backup() -> Result<Self> {
        // Historical snapshots keep the seed's source paths. Tests that need
        // parent reuse make both backups in the same Env.
        static BACKUP: OnceLock<std::result::Result<FixtureFiles, String>> = OnceLock::new();
        let e = Self::new()?;
        let backup = BACKUP
            .get_or_init(|| {
                let result = (|| -> Result<_> {
                    let seed = Self::initialized()?;
                    let status = seed.backup()?;
                    anyhow::ensure!(
                        status["quality"] == "complete",
                        "expected a complete backup: {status}"
                    );
                    let mut files = FixtureFiles::default();
                    for path in [
                        "repo",
                        "state/.hodd-run.lock",
                        "state/status.json",
                        "state/runs.jsonl",
                    ] {
                        files.capture(seed.dir.path(), Path::new(path))?;
                    }
                    Ok(files)
                })();
                result.map_err(|err| format!("{err:#}"))
            })
            .as_ref()
            .map_err(|err| anyhow::anyhow!("complete backup fixture: {err}"))?;
        backup.materialize(e.dir.path())?;
        Ok(e)
    }

    fn backup(&self) -> Result<Value> {
        let (code, err) = self.hodd(&["backup"])?;
        anyhow::ensure!(code == 0, "hodd backup exited {code}: {err}");
        self.status()
    }

    fn path(&self, p: &str) -> PathBuf {
        let mut path = self.dir.path().to_path_buf();
        for component in Path::new(p).components() {
            path.push(component.as_os_str());
        }
        path
    }

    fn config(&self) -> PathBuf {
        self.path("state/hodd.toml")
    }

    fn write_config(&self, vss: &str, extra: &str) -> Result<()> {
        self.write_config_backup(vss, "", extra)
    }

    /// `backup_extra` goes into `[backup]`, `extra` after `[exclude]`.
    fn write_config_backup(&self, vss: &str, backup_extra: &str, extra: &str) -> Result<()> {
        let repo = config_path(&self.path("repo"));
        let password = config_path(&self.path("pw"));
        let data = config_path(&self.path("data"));
        let text = format!(
            r#"
version = 1

[repository]
url = {repo}
password-file = {password}
password-format = "plain"
host = "testhost"

[backup]
paths = [{data}]
vss = "{vss}"
max-runtime = "10m"
cleanup-budget = "1m"
{backup_extra}

[exclude]
presets = ["pst"]
{extra}
"#
        );
        fs::write(self.config(), text)?;
        Ok(())
    }

    fn hodd(&self, args: &[&str]) -> Result<(i32, String)> {
        self.run(hodd_command(), args, &[])
    }

    /// The `hodd-test` driver with seam variables (`HODD_FAKE_*`).
    #[cfg(feature = "test-seams")]
    fn hodd_env(&self, args: &[&str], env: &[(&str, &Path)]) -> Result<(i32, String)> {
        self.run(driver_command(), args, env)
    }

    fn run(
        &self,
        mut command: Command,
        args: &[&str],
        env: &[(&str, &Path)],
    ) -> Result<(i32, String)> {
        let out = command
            .args(args)
            .arg("--config")
            .arg(self.config())
            .envs(env.iter().map(|(k, v)| (k, v)))
            .output()?;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).into_owned()
                + &String::from_utf8_lossy(&out.stdout),
        ))
    }

    #[cfg(feature = "test-seams")]
    fn vss_log(&self) -> Vec<String> {
        fs::read_to_string(self.path("vss.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn status(&self) -> Result<Value> {
        Ok(serde_json::from_str(&fs::read_to_string(
            self.path("state/status.json"),
        )?)?)
    }

    /// The summary of the newest snapshot, as anyone who reads the repository sees it.
    fn newest_summary(&self) -> Result<Value> {
        let out = hodd_command()
            .args(["snapshots", "--json", "--config"])
            .arg(self.config())
            .output()?;
        let snapshots: Vec<Value> = serde_json::from_slice(&out.stdout)?;
        let id = &self.status()?["snapshot_id"];
        let snapshot = snapshots.iter().find(|s| s["id"] == *id);
        Ok(snapshot.context("snapshot of the last run")?["summary"].clone())
    }

    fn append_started(&self, run_id: &str) -> Result<()> {
        let entry = serde_json::json!({
            "run_id": run_id,
            "state": "started",
            "time": "2026-01-01T00:00:00Z",
        });
        let mut journal = fs::OpenOptions::new()
            .append(true)
            .open(self.path("state/runs.jsonl"))?;
        writeln!(journal, "{entry}")?;
        Ok(())
    }

    fn journal(&self) -> Result<Vec<Value>> {
        Ok(fs::read_to_string(self.path("state/runs.jsonl"))?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?)
    }
}

// Keep the shared seeds in memory so the directories that built them are removed
// by TestDir. Each test writes its own copy, including empty repository directories.
#[derive(Default)]
struct FixtureFiles {
    directories: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl FixtureFiles {
    fn capture(&mut self, root: &Path, path: &Path) -> Result<()> {
        let source = root.join(path);
        if source.is_dir() {
            self.directories.push(path.to_owned());
            for entry in fs::read_dir(source)? {
                self.capture(root, &path.join(entry?.file_name()))?;
            }
        } else {
            self.files.push((path.to_owned(), fs::read(source)?));
        }
        Ok(())
    }

    fn materialize(&self, root: &Path) -> Result<()> {
        for path in &self.directories {
            fs::create_dir_all(root.join(path))?;
        }
        for (path, bytes) in &self.files {
            fs::write(root.join(path), bytes)?;
        }
        Ok(())
    }
}

fn config_path(path: &Path) -> toml::Value {
    toml::Value::String(path.display().to_string())
}

// The Windows runner supplies pwsh. Use .NET file writes in its hooks so the result
// and manifest are UTF-8 without a BOM or a trailing newline.
fn hook_command(unix: &str, windows: &str) -> String {
    let args: &[&str] = if cfg!(windows) {
        &[
            "pwsh.exe",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            windows,
        ]
    } else {
        &["/bin/sh", "-c", unix]
    };
    toml::Value::Array(
        args.iter()
            .map(|arg| toml::Value::String((*arg).into()))
            .collect(),
    )
    .to_string()
}

fn shell_path(path: &Path) -> String {
    shell_word(&path.display().to_string())
}

fn shell_word(word: &str) -> String {
    if cfg!(windows) {
        format!("'{}'", word.replace('\'', "''"))
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

fn manifest_hook(bak: &Path) -> Result<String> {
    let file = shell_path(bak);
    let json_file = shell_word(&serde_json::to_string(bak)?);
    let command = hook_command(
        &format!(
            r#"printf data > {file}; printf '{{"run_id":"%s","files":[{{"path":%s,"size":4}}]}}' "$HODD_RUN_ID" {json_file} > "$HODD_MANIFEST""#
        ),
        &format!(
            r#"$ErrorActionPreference = 'Stop'; [IO.File]::WriteAllText({file}, 'data'); $manifest = @{{run_id=$env:HODD_RUN_ID; files=@(@{{path={file}; size=4}})}} | ConvertTo-Json -Compress; [IO.File]::WriteAllText($env:HODD_MANIFEST, $manifest)"#
        ),
    );
    Ok(format!(
        r#"
[[hook]]
name = "sql"
when = "before-snapshot"
command = {command}
manifest = true
timeout = "30s"
"#
    ))
}

fn record_result_hook(result: &Path) -> String {
    let result = shell_path(result);
    let command = hook_command(
        &format!(r#"printf %s "$HODD_RESULT" > {result}"#),
        &format!("[IO.File]::WriteAllText({result}, $env:HODD_RESULT)"),
    );
    format!(
        r#"
[[hook]]
name = "cleanup"
when = "always-after"
command = {command}
"#
    )
}

fn marker_command(path: &Path) -> String {
    let path = shell_path(path);
    hook_command(
        &format!("touch {path}"),
        &format!("[IO.File]::WriteAllText({path}, '')"),
    )
}

fn assert_artifact_path(e: &Env, reported: &Value, artifact: &Path) -> Result<()> {
    let data = e.path("data");
    let roots = hodd_source::parse_roots(&[data.to_str().context("data root path")?])?;
    let roots = hodd_source::canonical_roots(&roots)?;
    let expected = roots.as_paths()[0].join(artifact.strip_prefix(data)?);
    assert_eq!(reported, expected.to_str().context("artifact path")?);
    Ok(())
}

#[test]
fn reconciled_success_uses_snapshot_time() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let committed = e.status()?;
    let run_id = committed["run_id"].as_str().context("missing run id")?;

    let output = hodd_command()
        .args(["snapshots", "--json", "--config"])
        .arg(e.config())
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshots: Value = serde_json::from_slice(&output.stdout)?;
    let snapshot_time = snapshots[0]["time"]
        .as_str()
        .context("unexpected json shape")?
        .parse::<hodd_repo::jiff::Timestamp>()?
        .to_string();

    // Simulate a crash after publication by removing the terminal entry for
    // this run while retaining the binding and all other records.
    let journal = e.path("state/runs.jsonl");
    let text = fs::read_to_string(&journal)?;
    let mut retained = String::new();
    let mut removed = 0;
    for line in text.lines() {
        let entry: Value = serde_json::from_str(line)?;
        if entry["run_id"] == run_id && entry["state"] == "committed" {
            removed += 1;
        } else {
            writeln!(retained, "{line}")?;
        }
    }
    assert_eq!(removed, 1);
    fs::write(&journal, retained)?;
    e.append_started(run_id)?;
    let binding = serde_json::json!({ "repository": committed["repository_id"] });
    assert_eq!(e.journal()?.first(), Some(&binding));

    // Stop the next backup after reconciliation so it cannot supersede the recovered run.
    e.write_config(
        "off",
        &format!(
            r#"
[[hook]]
name = "stop"
when = "before-snapshot"
command = {}
on-failure = "abort"
"#,
            hook_command("exit 1", "exit 1"),
        ),
    )?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 21, "{err}");
    let reconciled = e
        .journal()?
        .into_iter()
        .find(|entry| entry["run_id"] == run_id && entry["reconciled"] == true)
        .context("no reconciled entry")?;
    assert_eq!(reconciled["state"], "committed");
    assert_eq!(reconciled["snapshot_id"], committed["snapshot_id"]);
    assert_eq!(reconciled["time"], snapshot_time.as_str());
    assert_eq!(e.journal()?.first(), Some(&binding));
    let status = e.status()?;
    assert_eq!(status["last_success"]["time"], snapshot_time.as_str());
    assert_eq!(
        status["last_success"]["snapshot_id"],
        committed["snapshot_id"]
    );
    Ok(())
}

#[test]
fn missing_repository_and_status() -> Result<()> {
    let e = Env::new()?;

    // No status file yet: freshness cannot be judged -> 1, not stale.
    assert_eq!(e.hodd(&["status", "--max-age", "1h"])?.0, 1);

    // Repository missing -> 10, for snapshots as for backup.
    let (code, err) = e.hodd(&["snapshots"])?;
    assert_eq!(code, 10, "{err}");
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 10, "{err}");
    assert_eq!(e.status()?["commit"], "not");
    // A readable status with no complete backup is stale (30); plain status still reports.
    let (code, err) = e.hodd(&["status", "--max-age", "1h"])?;
    assert_eq!(code, 30, "{err}");
    assert!(err.contains("no complete backup recorded"), "{err}");
    assert_eq!(e.hodd(&["status"])?.0, 0);
    Ok(())
}

#[test]
fn manifest_artifact_is_committed() -> Result<()> {
    let e = Env::initialized()?;
    // First run with a manifest hook: complete, artifact found in the committed tree.
    let artifact = e.path("data/stage/db.bak");
    e.write_config("off", &manifest_hook(&artifact)?)?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 0, "{err}");
    let s1 = e.status()?;
    assert_eq!(s1["commit"], "committed");
    assert_eq!(s1["quality"], "complete");
    assert_eq!(s1["exit_code"], 0);
    assert!(s1["parent_id"].is_null());
    assert_artifact_path(&e, &s1["artifacts"][0]["path"], &artifact)?;
    assert_eq!(s1["artifacts"][0]["in_snapshot"], true, "{s1}");
    assert_eq!(s1["hooks"][0]["ok"], true);
    let snap1 = s1["snapshot_id"].as_str().context("expected a string")?;
    assert_eq!(s1["last_success"]["snapshot_id"], snap1);
    assert_eq!(s1["summary"]["error_count"], 0);
    let summary = e.newest_summary()?;
    assert_eq!(summary["expected_files"], 1, "{summary}");
    assert!(summary.get("expected_files_missing").is_none(), "{summary}");
    Ok(())
}

#[test]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    ignore = "stock restic interop assets are pinned for Linux x86_64 only"
)]
fn stock_restic_checks_cli_local_repository() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let restic = hodd_test_fixture::interop::Restic::new(e.path("repo"), e.path("pw"))?;
    restic.run(&["check", "--read-data"])?;
    Ok(())
}

/// Stock restic rewrites keep the run tag but drop hodd's error count. A partial run whose
/// result was never recorded must not come back as complete through such a copy, and is
/// resolved from its own snapshot while that exists.
#[test]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    ignore = "stock restic interop assets are pinned for Linux x86_64 only"
)]
fn rewritten_partial_snapshot_never_reconciles_as_complete() -> Result<()> {
    let e = Env::initialized()?;
    let _unreadable = unreadable_file(&e.path("data/secret.txt"))?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let partial = e.status()?;
    let run_id = partial["run_id"].as_str().context("run_id")?;
    let snapshot_id = partial["snapshot_id"].as_str().context("snapshot_id")?;

    // Beside its own snapshot the rewritten copy is recognised as one.
    let restic = hodd_test_fixture::interop::Restic::new(e.path("repo"), e.path("pw"))?;
    restic.run(&["rewrite", "--new-host", "testhost", snapshot_id])?;
    e.append_started(run_id)?;
    let last = |e: &Env| -> Result<Value> {
        e.journal()?
            .into_iter()
            .rfind(|entry| entry["run_id"] == run_id)
            .context("no entry of the run")
    };
    let (code, err) = e.hodd(&["backup", "--dry-run"])?;
    assert_eq!(code, 3, "{err}");
    let entry = last(&e)?;
    assert_eq!(entry["state"], "committed", "{entry}");
    assert_eq!(entry["quality"], "partial", "{entry}");
    assert_eq!(entry["snapshot_id"], snapshot_id, "{entry}");

    // With only the copy left the quality stays unknown. The run is open as long as nothing
    // newer is committed, and then closed as it is, with one warning.
    restic.run(&["forget", snapshot_id])?;
    e.append_started(run_id)?;
    let closing = format!("run {run_id} ended without a recorded result");
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 3);
    let status = e.status()?;
    assert_eq!(status["unresolved_runs"][0], run_id, "{status}");
    assert!(!status["warnings"].to_string().contains(&closing));
    for warned in [true, false] {
        let (code, err) = e.hodd(&["backup"])?;
        assert_eq!(code, 3, "{err}");
        let entry = last(&e)?;
        assert_eq!(entry["state"], "started", "{entry}");
        assert_eq!(entry["reconciled"], true, "{entry}");
        let status = e.status()?;
        assert_eq!(status["unresolved_runs"], serde_json::json!([]), "{status}");
        assert_eq!(
            status["warnings"].to_string().contains(&closing),
            warned,
            "{status}"
        );
        assert!(status["last_success"].is_null(), "{status}");
    }

    // Simulate a close after the later commit but before closing the old run.
    // Even a dry run can now finish that work without making a fresh commit.
    e.append_started(run_id)?;
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 3);
    assert_eq!(last(&e)?["reconciled"], true);
    assert!(e.status()?["warnings"].to_string().contains(&closing));

    // Looked up again: without the copy nothing in the repository carries the run's tag.
    let run_tag = format!("hodd-run={run_id}");
    let copies = restic.run(&["snapshots", "--json", "--tag", &run_tag])?;
    let copies: Value = serde_json::from_slice(&copies.stdout)?;
    for copy in copies.as_array().context("snapshot list")? {
        restic.run(&["forget", copy["id"].as_str().context("id")?])?;
    }
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 3);
    assert_eq!(last(&e)?["state"], "not");
    Ok(())
}

#[test]
fn unchanged_backup_reuses_parent_files() -> Result<()> {
    let e = Env::initialized()?;
    let first = e.backup()?;
    let snap1 = first["snapshot_id"].as_str().context("snapshot_id")?;
    let s2 = e.backup()?;
    assert_eq!(s2["parent_id"], snap1);
    assert_eq!(s2["summary"]["files_new"], 0, "{s2}");
    assert_eq!(s2["summary"]["files_changed"], 0, "{s2}");
    // Only a.txt and sub/b.txt should be reused. sub/c.pst is excluded.
    assert_eq!(s2["summary"]["files_unmodified"], 2, "{s2}");
    Ok(())
}

#[test]
fn snapshots_list_run_tags_and_host() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let s1 = e.status()?;
    let s2 = e.backup()?;

    let out = hodd_command()
        .args(["snapshots", "--json", "--config"])
        .arg(e.config())
        .output()?;
    let snaps: Value = serde_json::from_slice(&out.stdout)?;
    let snaps = snaps.as_array().context("expected an array")?;
    assert_eq!(snaps.len(), 2);
    for status in [&s1, &s2] {
        let s = snaps
            .iter()
            .find(|s| s["id"] == status["snapshot_id"])
            .context("snapshot of the run")?;
        let tags: Vec<&str> = s["tags"]
            .as_array()
            .context("unexpected json shape")?
            .iter()
            .map(|t| t.as_str().context("tag is a string"))
            .collect::<Result<_>>()?;
        assert!(tags.contains(&"hodd"));
        let run_id = status["run_id"].as_str().context("expected a string")?;
        let expected_run_tag = format!("hodd-run={run_id}");
        assert!(tags.contains(&expected_run_tag.as_str()));
        assert_eq!(s["hostname"], "testhost");
    }
    Ok(())
}

#[test]
fn reconciles_ghost_run_as_not_committed() -> Result<()> {
    let e = Env::with_complete_backup()?;
    // A run killed hard leaves `started`; the next run reconciles it as `not`.
    e.append_started("ghost")?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 0, "{err}");
    let ghost: Vec<Value> = e
        .journal()?
        .into_iter()
        .filter(|j| j["run_id"] == "ghost")
        .collect();
    assert_eq!(ghost.last().context("empty list")?["state"], "not");
    assert_eq!(ghost.last().context("empty list")?["reconciled"], true);
    assert_eq!(
        e.status()?["unresolved_runs"]
            .as_array()
            .context("expected an array")?
            .len(),
        0
    );
    Ok(())
}

/// A snapshot that appears after a listing recorded its run as not committed is found by
/// the next one, and a run whose snapshot stays absent gets no further line.
#[test]
fn snapshot_that_appears_late_is_attributed_to_its_run() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let late = e.backup()?;
    let run_id = late["run_id"].as_str().context("run_id")?;
    let id = late["snapshot_id"].as_str().context("snapshot_id")?;
    let file = e.path("repo/snapshots").join(id);
    let kept = fs::read(&file)?;
    fs::remove_file(&file)?;
    e.append_started(run_id)?;
    e.append_started("ghost")?;
    let entries = |run: &str| -> Result<Vec<Value>> {
        let mut entries = e.journal()?;
        entries.retain(|entry| entry["run_id"] == run);
        Ok(entries)
    };

    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 0);
    let absent = entries(run_id)?.pop().context("no entry")?;
    assert_eq!(absent["state"], "not", "{absent}");
    assert_eq!(absent["reconciled"], true, "{absent}");

    fs::write(&file, kept)?;
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 0);
    let found = entries(run_id)?.pop().context("no entry")?;
    assert_eq!(found["state"], "committed", "{found}");
    assert_eq!(found["quality"], "complete", "{found}");
    assert_eq!(found["snapshot_id"], id, "{found}");
    assert_eq!(e.status()?["last_success"]["snapshot_id"], id);
    assert_eq!(entries("ghost")?.len(), 2);
    Ok(())
}

#[test]
fn status_reports_a_fresh_complete_backup() -> Result<()> {
    let e = Env::with_complete_backup()?;
    assert_eq!(e.hodd(&["status", "--max-age", "1h"])?.0, 0);
    assert_eq!(e.hodd(&["status", "--json"])?.0, 0);
    Ok(())
}

/// Reports of every version that live servers may hold, frozen as they were written. An
/// upgrade must not make `status` fail until the next backup, so a version bump adds a file
/// here and never edits one.
#[test]
fn status_reads_reports_from_before_an_upgrade() -> Result<()> {
    // A report is printed in the current shape, whichever version it was read from.
    let current: Value = serde_json::from_str(include_str!("../src/status.golden.json"))?;
    for (version, frozen) in [(5, include_str!("../src/status.v5.json"))] {
        let reports: Vec<Value> = serde_json::from_str(frozen)?;
        for (report, exit) in reports.iter().zip([0, 30]) {
            assert_eq!(report["version"], version);
            let e = Env::new()?;
            fs::write(e.path("state/status.json"), report.to_string())?;
            let out = hodd_command()
                .args(["status", "--json", "--max-age", "876000h", "--config"])
                .arg(e.config())
                .output()?;
            let log = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(exit), "{log}");
            let shown: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(shown["version"], current["version"]);
            for key in ["run_id", "exit_code", "commit", "quality", "last_success"] {
                assert_eq!(shown[key], report[key], "{key}");
            }
        }
        assert_eq!(reports.len(), 2);
    }
    Ok(())
}

#[test]
fn held_run_lock_preserves_status() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let started = e.path("lock-holder-started");
    let release = e.path("lock-holder-release");
    let started_path = shell_path(&started);
    let release_path = shell_path(&release);
    let command = hook_command(
        &format!("touch {started_path}; while [ ! -e {release_path} ]; do sleep 0.05; done"),
        &format!(
            "[IO.File]::WriteAllText({started_path}, ''); while (![IO.File]::Exists({release_path})) {{ Start-Sleep -Milliseconds 50 }}"
        ),
    );
    e.write_config(
        "off",
        &format!(
            r#"
[[hook]]
name = "hold"
when = "before-snapshot"
timeout = "60s"
command = {command}
"#
        ),
    )?;
    let before = e.status()?;
    let holder = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    wait_for_file(&started, "the lock holder's hook marker");
    let contender = e.hodd(&["backup"]);
    let during = e.status();
    let released = fs::write(&release, b"");
    let out = holder.wait_with_output()?;
    released?;

    let (code, log) = contender?;
    assert_eq!(code, 11, "{log}");
    assert_eq!(during?, before);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn maintenance_window_allowance_refusal_preserves_run_state() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let result = e.path("maintenance-result");
    // A full day's allowance reaches the daily window at any UTC start time.
    let config = fs::read_to_string(e.config())?.replace(
        r#"max-runtime = "10m""#,
        "max-runtime = \"24h\"\nno-start-after = \"04:00-07:00\"",
    );
    fs::write(e.config(), config + &record_result_hook(&result))?;
    let status = e.status()?;
    let journal = e.journal()?;
    let mut command = hodd_command();
    command.env("TZ", "UTC");
    let (code, err) = e.run(command, &["backup"], &[])?;
    assert_eq!(code, 23, "{err}");
    assert!(
        err.contains("allowance reaches the maintenance window"),
        "{err}"
    );
    assert_eq!(e.status()?, status);
    assert_eq!(e.journal()?, journal);
    assert!(!result.exists(), "the refused run invoked a cleanup hook");
    Ok(())
}

#[test]
fn wrong_repository_password_is_refused() -> Result<()> {
    let e = Env::initialized()?;
    fs::write(e.path("pw"), b"wrong\n")?;
    assert_eq!(e.hodd(&["backup"])?.0, 12);
    Ok(())
}

#[cfg(unix)]
#[test]
fn required_vss_on_unix_can_be_overridden() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 22, "{err}");
    assert!(err.contains("VSS is only available on Windows"), "{err}");
    assert_eq!(e.hodd(&["backup", "--no-vss"])?.0, 0);
    Ok(())
}

#[test]
fn hook_abort_and_partial() -> Result<()> {
    let e = Env::initialized()?;

    // A failing abort hook -> 21, no snapshot.
    let extra = format!(
        r#"
[[hook]]
name = "fails"
when = "before-snapshot"
command = {}
"#,
        hook_command("exit 3", "exit 3"),
    );
    let cleanup = e.path("cleanup-result");
    e.write_config("off", &(extra + &record_result_hook(&cleanup)))?;
    assert_eq!(e.hodd(&["backup"])?.0, 21);
    assert_eq!(fs::read_to_string(&cleanup)?, "failed");
    fs::remove_file(&cleanup)?;
    let s = e.status()?;
    assert_eq!(s["commit"], "not");
    assert_eq!(s["hooks"][0]["ok"], false);

    // Manifest naming a file that is excluded from the backup -> committed but partial.
    // A partial snapshot may lack exactly what a success hook would delete: after-success
    // does not run, and the cleanup phase is told `partial`.
    let bak = e.path("data/stage/db.pst");
    let success = e.path("success-ran");
    let hook = format!(
        r#"
[[hook]]
name = "success"
when = "after-success"
command = {}
"#,
        marker_command(&success),
    );
    e.write_config(
        "off",
        &(manifest_hook(&bak)? + &hook + &record_result_hook(&cleanup)),
    )?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["quality"], "partial");
    assert_artifact_path(&e, &s["artifacts"][0]["path"], &bak)?;
    assert_eq!(s["artifacts"][0]["in_snapshot"], false);
    assert_eq!(e.newest_summary()?["expected_files_missing"], 1);
    assert!(s["last_success"].is_null());
    assert!(!success.exists(), "after-success ran on a partial backup");
    assert_eq!(fs::read_to_string(&cleanup)?, "partial");

    // A partial run is no parent: the next run reads everything again.
    fs::remove_file(&cleanup)?;
    e.write_config("off", &record_result_hook(&cleanup))?;
    assert_eq!(e.hodd(&["backup"])?.0, 0);
    assert!(e.status()?["parent_id"].is_null());
    assert_eq!(fs::read_to_string(&cleanup)?, "ok");
    Ok(())
}

// Hold the returned handle through the backup to keep the file visible but unreadable.
fn unreadable_file(path: &Path) -> Result<Option<fs::File>> {
    fs::write(path, b"x")?;
    #[cfg(unix)]
    let (guard, denied) = {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
        (None, |err: &std::io::Error| {
            err.kind() == std::io::ErrorKind::PermissionDenied
        })
    };
    // Lock the bytes to test a read failure after a successful open.
    // windows-lifecycle.ps1 tests sharing violations separately.
    #[cfg(windows)]
    let (guard, denied) = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        let mut overlapped = OVERLAPPED::default();
        // SAFETY: file is live and overlapped is writable for the call.
        let locked = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &raw mut overlapped,
            )
        };
        anyhow::ensure!(
            locked != 0,
            "locking {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        (Some(file), |err: &std::io::Error| {
            err.raw_os_error()
                .is_some_and(|code| code.cast_unsigned() == ERROR_LOCK_VIOLATION)
        })
    };
    // Another handle must fail to read it, not merely to open it.
    let probe = fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_to_end(&mut file, &mut Vec::new()));
    match probe {
        Err(err) if denied(&err) => Ok(guard),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
        Ok(_) => anyhow::bail!("fixture {} is still readable", path.display()),
    }
}

#[test]
fn unreadable_file_is_partial() -> Result<()> {
    let e = Env::initialized()?;
    let _unreadable = unreadable_file(&e.path("data/secret.txt"))?;
    let (code, err) = e.hodd(&["backup"])?;
    let s = e.status()?;
    assert_eq!(code, 3, "{err}\n{s}");
    assert_eq!(s["quality"], "partial");
    assert_eq!(s["summary"]["error_count"], 1);
    assert!(
        !s["errors"]
            .as_array()
            .context("expected an array")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn missing_artifact_survives_file_error_cap() -> Result<()> {
    let e = Env::initialized()?;
    let _unreadable = (0..22)
        .map(|i| unreadable_file(&e.path(&format!("data/unreadable-{i}.txt"))))
        .collect::<Result<Vec<_>>>()?;

    let hook = manifest_hook(&e.path("data/stage/db.pst"))?;
    fs::write(e.config(), fs::read_to_string(e.config())? + &hook)?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["quality"], "partial");
    assert_eq!(s["summary"]["error_count"], 22, "{err}\n{s}");
    let errors = s["errors"].as_array().context("expected an array")?;
    assert_eq!(errors.len(), 22, "{s}");
    assert!(
        errors[0]
            .as_str()
            .context("unexpected json shape")?
            .contains("db.pst missing from the snapshot"),
        "{s}"
    );
    assert_eq!(
        errors[21],
        "2 more file errors not shown. See the run log for details."
    );
    Ok(())
}

/// A run that fails before it reaches the repository still reports the history the
/// journal holds: an unreachable repository says nothing about earlier runs.
#[test]
fn repository_failure_keeps_run_history_in_status() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let good = e.status()?["last_success"].clone();
    assert!(good.is_object(), "{good}");

    // An older run left `started` (a hard kill), which only a listing can resolve.
    e.append_started("stale-run")?;

    // Wrong password: opening the repository fails before any listing.
    fs::write(e.path("pw"), b"wrong\n")?;
    assert_eq!(e.hodd(&["backup"])?.0, 12);
    let s = e.status()?;
    assert_eq!(s["last_success"], good, "{s}");
    assert_eq!(
        s["unresolved_runs"],
        serde_json::json!(["stale-run"]),
        "{s}"
    );
    Ok(())
}

/// A state directory serves one repository: a config pointed at another one is refused
/// before it reconciles, so the first repository's open runs are not declared `not`
/// against the second one's listing.
#[test]
fn state_directory_refuses_a_second_repository() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let first = e.status()?;
    let bound = first["repository_id"]
        .as_str()
        .context("expected a string")?
        .to_string();
    assert_eq!(bound.len(), 64, "{first}");

    // A run of the first repository left `started`.
    e.append_started("a-open")?;

    let config = fs::read_to_string(e.config())?;
    let repo = config_path(&e.path("repo"));
    let second = config_path(&e.path("repo2"));
    fs::write(
        e.config(),
        config.replace(&format!("url = {repo}"), &format!("url = {second}")),
    )?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, 1, "{log}");
    let s = e.status()?;
    assert_eq!(s["commit"], "not");
    assert_eq!(s["repository_id"], bound.as_str(), "{s}");
    assert_eq!(s["last_success"], first["last_success"], "{s}");
    assert_eq!(s["unresolved_runs"], serde_json::json!(["a-open"]), "{s}");
    assert!(
        s["errors"]
            .as_array()
            .context("unexpected json shape")?
            .iter()
            .filter_map(Value::as_str)
            .any(|m| m.contains(&format!("belongs to repository {bound}"))),
        "{s}"
    );
    assert!(e.journal()?.iter().all(|j| j["reconciled"] != true));
    Ok(())
}

#[test]
fn initial_journal_append_failure_publishes_status() -> Result<()> {
    let e = Env::new()?;
    fs::create_dir_all(e.path("state/runs.jsonl"))?;

    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, 1, "{log}");
    let status = e.status()?;
    assert_eq!(status["exit_code"], code);
    assert_eq!(status["commit"], "not");
    assert!(status["run_id"].is_string(), "{status}");
    assert!(
        status["errors"]
            .as_array()
            .context("status errors should be an array")?
            .iter()
            .filter_map(Value::as_str)
            .any(|error| error.contains("cannot read the run journal")
                || error.contains("cannot write the run journal")),
        "{status}"
    );
    Ok(())
}

/// A backup whose outcome cannot be journaled is still a good backup: it exits 0, says so
/// in its status, and the next run finds it in the repository.
#[cfg(unix)]
#[test]
fn unrecorded_outcome_keeps_the_exit_and_is_reconciled() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let e = Env::initialized()?;
    let journal = e.path("state/runs.jsonl");
    e.write_config(
        "off",
        &format!(
            "[[hook]]\nname = \"freeze\"\nwhen = \"before-snapshot\"\ncommand = {}\n",
            hook_command(&format!("chmod 0444 {}", shell_path(&journal)), ""),
        ),
    )?;
    let status = e.backup()?;
    anyhow::ensure!(
        fs::OpenOptions::new().append(true).open(&journal).is_err(),
        "a read-only journal can still be opened for appending (running as root?)"
    );
    assert_eq!(status["exit_code"], 0, "{status}");
    assert_eq!(status["quality"], "complete", "{status}");
    assert_eq!(
        status["last_success"]["snapshot_id"], status["snapshot_id"],
        "{status}"
    );
    assert!(
        status["errors"]
            .to_string()
            .contains("cannot confirm this run's outcome in the journal"),
        "{status}"
    );
    let run_id = &status["run_id"];
    let last = |e: &Env| -> Result<Value> {
        e.journal()?
            .into_iter()
            .rfind(|entry| entry["run_id"] == *run_id)
            .context("no entry of the run")
    };
    assert_eq!(last(&e)?["state"], "started");

    fs::set_permissions(&journal, fs::Permissions::from_mode(0o600))?;
    e.write_config("off", "")?;
    e.backup()?;
    let entry = last(&e)?;
    assert_eq!(entry["state"], "committed", "{entry}");
    // Only the run knew that its repository lock had held.
    assert_eq!(entry["quality"], "partial", "{entry}");
    assert_eq!(entry["reconciled"], true, "{entry}");
    assert_eq!(entry["snapshot_id"], status["snapshot_id"], "{entry}");
    Ok(())
}

/// An outcome that is journaled only on the second try costs a warning, not an error.
#[cfg(unix)]
#[test]
fn outcome_journaled_on_the_second_try_is_a_warning() -> Result<()> {
    let e = Env::initialized()?;
    let journal = shell_path(&e.path("state/runs.jsonl"));
    // The first try comes between the two hooks, and must have failed.
    e.write_config(
        "off",
        &format!(
            "[[hook]]\nname = \"freeze\"\nwhen = \"before-snapshot\"\ncommand = {}\n\
             [[hook]]\nname = \"thaw\"\nwhen = \"always-after\"\ncommand = {}\n",
            hook_command(&format!("chmod 0444 {journal}"), ""),
            hook_command(
                &format!("if (echo >> {journal}); then exit 1; fi; chmod 0600 {journal}"),
                ""
            ),
        ),
    )?;
    let status = e.backup()?;
    assert_eq!(status["hooks"][1]["ok"], true, "{status}");
    assert_eq!(status["quality"], "complete", "{status}");
    assert_eq!(status["errors"], serde_json::json!([]), "{status}");
    assert!(
        status["warnings"].to_string().contains("on the second try"),
        "{status}"
    );
    let entry = e.journal()?.pop().context("empty journal")?;
    assert_eq!(entry["run_id"], status["run_id"], "{entry}");
    assert_eq!(entry["state"], "committed", "{entry}");
    assert_eq!(entry["quality"], "complete", "{entry}");
    assert_eq!(entry["snapshot_id"], status["snapshot_id"], "{entry}");
    Ok(())
}

/// In a closing console the second try comes after the whole status write, whether that works
/// or not, and a Ctrl-C does not cut it short.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn closing_console_journals_the_outcome_after_the_status() -> Result<()> {
    for published in [true, false] {
        let e = Env::initialized()?;
        if !published {
            fs::create_dir_all(e.path("state/status.json/entry"))?;
        }
        let journal = shell_path(&e.path("state/runs.jsonl"));
        let thawed = e.path("thawed");
        // The first try comes between the two hooks, and must have failed. The second hook
        // ends only by the close.
        e.write_config(
            "off",
            &format!(
                "[[hook]]\nname = \"freeze\"\nwhen = \"before-snapshot\"\ncommand = {}\n\
                 [[hook]]\nname = \"thaw\"\nwhen = \"always-after\"\ntimeout = \"60s\"\ncommand = {}\n",
                hook_command(&format!("chmod 0444 {journal}"), ""),
                hook_command(
                    &format!(
                        "if (echo >> {journal}); then exit 1; fi; chmod 0600 {journal}; touch {}; exec sleep 60",
                        shell_path(&thawed)
                    ),
                    ""
                ),
            ),
        )?;
        let log = e.path("close.stderr");
        let mut child = driver_command()
            .args(["-v", "backup", "--config"])
            .arg(e.config())
            .env("HODD_FAKE_CONSOLE_CLOSE", "sigterm")
            .stderr(fs::File::create(&log)?)
            .spawn()?;
        let result = (|| -> Result<_> {
            let pid = libc::pid_t::try_from(child.id())?;
            wait_for_interrupt_test("the cleanup hook", || Ok(thawed.exists().then_some(())))?;
            for signal in [libc::SIGTERM, libc::SIGINT] {
                send_signal(pid, signal)?;
                wait_for_interrupt_test("the signal's delivery", || {
                    Ok((!signal_is_pending(pid, signal)?).then_some(()))
                })?;
                if signal == libc::SIGTERM {
                    // A SIGINT before the close is recorded would count as an interrupt.
                    wait_for_interrupt_test("the recorded close", || {
                        let log = fs::read_to_string(&log)?;
                        Ok(log.contains(CLOSE_SEEN).then_some(()))
                    })?;
                }
            }
            wait_for_interrupt_test("supervisor exit", || Ok(child.try_wait()?))
        })();
        if result.is_err() {
            _ = child.kill();
            _ = child.wait();
        }
        let log = fs::read_to_string(&log)?;
        let exit = if published { 0 } else { 1 };
        assert_eq!(result?.code(), Some(exit), "{log}");
        let written = log
            .find(if published {
                "status written"
            } else {
                "writing status: "
            })
            .with_context(|| format!("no status write: {log}"))?;
        let retried = log
            .find("the outcome is in the journal after all")
            .with_context(|| format!("no second try: {log}"))?;
        assert!(written < retried, "{log}");
        let entry = e.journal()?.pop().context("empty journal")?;
        assert_eq!(entry["state"], "committed", "{entry}");
        assert_eq!(entry["quality"], "complete", "{entry}");
        if published {
            let status = e.status()?;
            assert_eq!(entry["run_id"], status["run_id"], "{entry}");
            assert_eq!(entry["snapshot_id"], status["snapshot_id"], "{entry}");
            assert!(
                status["errors"]
                    .to_string()
                    .contains("the second comes after the status"),
                "{status}"
            );
            assert!(
                status["hooks"][1]["error"]
                    .to_string()
                    .contains("console close grace"),
                "{status}"
            );
        }
    }
    Ok(())
}

/// Whether `signal`, sent to the process, still waits for a thread to take it.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
fn signal_is_pending(pid: libc::pid_t, signal: libc::c_int) -> Result<bool> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let pending = status
        .lines()
        .find_map(|line| line.strip_prefix("ShdPnd:"))
        .context("no ShdPnd line")?;
    Ok(u64::from_str_radix(pending.trim(), 16)? >> (signal - 1) & 1 == 1)
}

/// The upkeep of the state directory does not wait for a run that ends in peace.
#[cfg(unix)]
#[test]
fn a_run_that_is_killed_has_done_its_upkeep() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let good = e.status()?["run_id"].clone();
    let mut journal = fs::OpenOptions::new()
        .append(true)
        .open(e.path("state/runs.jsonl"))?;
    for n in 0..70 {
        let line = serde_json::json!({
            "run_id": format!("not-{n}"),
            "state": "not",
            "time": "2026-01-01T00:00:00Z",
        });
        writeln!(journal, "{line}")?;
    }
    for n in 0..35 {
        fs::create_dir_all(e.path(&format!("state/runs/00000000-0000-4000-8000-{n:012}")))?;
    }
    e.write_config(
        "off",
        &format!(
            "[[hook]]\nname = \"kill\"\nwhen = \"before-snapshot\"\ncommand = {}\n",
            hook_command("kill -KILL $PPID", "")
        ),
    )?;
    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, -1, "{log}");
    let entries = e.journal()?;
    // The binding, the good run and this one.
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(entries[1]["run_id"], good);
    assert_eq!(entries[2]["state"], "started");
    assert_eq!(fs::read_dir(e.path("state/runs"))?.count(), 30);
    Ok(())
}

/// A journal that cannot be compacted is a warning in the status of the run that tried.
#[cfg(unix)]
#[test]
fn failed_compaction_is_a_status_warning() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let e = Env::initialized()?;
    // Creates every entry of the state directory that the next run needs.
    e.backup()?;
    let mut journal = fs::OpenOptions::new()
        .append(true)
        .open(e.path("state/runs.jsonl"))?;
    for n in 0..70 {
        let line = serde_json::json!({
            "run_id": format!("not-{n}"),
            "state": "not",
            "time": "2026-01-01T00:00:00Z",
        });
        writeln!(journal, "{line}")?;
    }
    let report = e.path("report/status.json");
    e.write_config(
        "off",
        &format!("[status]\nfile = {}\n", config_path(&report)),
    )?;
    let state = e.path("state");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o500))?;
    let writable = fs::write(state.join("probe"), b"").is_ok();
    let ran = e.hodd(&["backup"]);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    anyhow::ensure!(
        !writable,
        "a read-only directory can still be written (running as root?)"
    );
    let (code, log) = ran?;
    assert_eq!(code, 0, "{log}");
    let status: Value = serde_json::from_str(&fs::read_to_string(&report)?)?;
    assert_eq!(status["quality"], "complete", "{status}");
    assert!(
        status["warnings"]
            .to_string()
            .contains("compacting the journal failed"),
        "{status}"
    );
    assert!(e.journal()?.len() > 70);
    Ok(())
}

/// Without a status file the exit is the only report left, so it is no longer 0. The hooks
/// have been told how the backup went, and the journal keeps that.
#[test]
fn failed_status_write_turns_success_into_exit_1() -> Result<()> {
    let e = Env::initialized()?;
    // No system replaces a directory that holds something by a file.
    fs::create_dir_all(e.path("state/status.json/entry"))?;
    let result = e.path("cleanup-result");
    e.write_config("off", &record_result_hook(&result))?;
    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, 1, "{log}");
    assert!(log.contains("writing status"), "{log}");
    assert_eq!(fs::read_to_string(&result)?, "ok");
    let entry = e.journal()?.pop().context("empty journal")?;
    assert_eq!(entry["state"], "committed", "{entry}");
    assert_eq!(entry["quality"], "complete", "{entry}");
    Ok(())
}

/// A journal of a format this build does not know is refused before anything is written.
#[test]
fn journal_of_another_format_is_left_alone() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let journal = e.path("state/runs.jsonl");
    let text = fs::read_to_string(&journal)?.replacen('{', r#"{"version":2,"#, 1);
    fs::write(&journal, &text)?;
    let status = e.status()?;
    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, 1, "{log}");
    assert!(log.contains("names a format version (line 1)"), "{log}");
    assert_eq!(fs::read_to_string(&journal)?, text);
    assert_eq!(e.status()?, status);
    Ok(())
}

/// A forgotten backup stops being the last success once a run lists the repository without
/// it, even if that run commits nothing, and later runs that list nothing remember.
#[test]
fn forgotten_backup_is_no_longer_the_last_success() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let first = e.status()?["last_success"].clone();
    let second = e.backup()?;
    let id = second["snapshot_id"].as_str().context("snapshot_id")?;
    let file = e.path("repo/snapshots").join(id);
    let kept = fs::read(&file)?;
    fs::remove_file(&file)?;

    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 0);
    let s = e.status()?;
    assert_eq!(s["last_success"], first, "{s}");
    let warned = |s: &Value| {
        s["warnings"]
            .to_string()
            .contains("no longer in the repository")
    };
    assert!(warned(&s), "{s}");

    let password = fs::read(e.path("pw"))?;
    fs::write(e.path("pw"), b"wrong\n")?;
    assert_eq!(e.hodd(&["backup"])?.0, 12);
    assert_eq!(e.status()?["last_success"], first);
    fs::write(e.path("pw"), password)?;

    // The file comes back, for example from a copy of the repository.
    fs::write(&file, kept)?;
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 0);
    let s = e.status()?;
    assert_eq!(s["last_success"], second["last_success"], "{s}");
    assert!(!warned(&s), "{s}");
    Ok(())
}

#[test]
fn journal_read_failure_reaches_log_and_status() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    assert_eq!(e.hodd(&["backup"])?.0, 0);
    assert!(e.status()?["last_success"].is_object());

    // A line that is not UTF-8 is skipped with a line-numbered warning. With no binding
    // left, the skipped line may have been another repository's binding, so the run
    // refuses to bind and the journal is kept for repair.
    fs::write(e.path("state/runs.jsonl"), b"\xff\n")?;
    let (code, log) = e.hodd(&["backup", "--dry-run"])?;
    assert_eq!(code, 1, "{log}");
    let s = e.status()?;
    assert!(s["parent_id"].is_null(), "{s}");
    assert!(s["last_success"].is_null(), "{s}");
    assert!(s["repository_id"].is_null(), "{s}");
    assert!(
        s["errors"]
            .as_array()
            .context("unexpected json shape")?
            .iter()
            .filter_map(Value::as_str)
            .any(|m| m.contains("could not be read in full and names no repository")),
        "{s}"
    );
    assert!(fs::read(e.path("state/runs.jsonl"))?.starts_with(b"\xff\n"));
    let warning = s["warnings"]
        .as_array()
        .context("unexpected json shape")?
        .iter()
        .filter_map(Value::as_str)
        .find(|warning| warning.starts_with("journal line 1 unreadable"))
        .with_context(|| format!("missing journal warning: {s}"))?;
    assert!(log.contains(&format!("warn: {warning}")), "{log}");
    Ok(())
}

#[cfg(feature = "test-seams")]
#[test]
fn expired_hook_budget_skips_vss_and_worker() -> Result<()> {
    let e = Env::initialized()?;
    let result = e.path("cleanup-result");
    let hook = format!(
        r#"
[[hook]]
name = "slow"
when = "before-snapshot"
command = {}
timeout = "30s"
on-failure = "warn"
"#,
        hook_command("exec /bin/sleep 30", "Start-Sleep -Seconds 30"),
    );
    e.write_config("required", &(hook + &record_result_hook(&result)))?;
    // Keep the soft deadline at four seconds. Allow for PowerShell startup in cleanup.
    let (runtime, cleanup) = if cfg!(windows) {
        ("7s", "3s")
    } else {
        ("5s", "1s")
    };
    let cfg = fs::read_to_string(e.config())?
        .replace(
            "max-runtime = \"10m\"",
            &format!("max-runtime = \"{runtime}\""),
        )
        .replace(
            "cleanup-budget = \"1m\"",
            &format!("cleanup-budget = \"{cleanup}\""),
        );
    fs::write(e.config(), cfg)?;

    // Windows has no fake provider; the hook expires the budget before VSS either way.
    let vss_log = e.path("vss.log");
    let fake_vss: &[(&str, &Path)] = if cfg!(windows) {
        &[]
    } else {
        &[
            ("HODD_FAKE_VSS", Path::new("ok")),
            ("HODD_FAKE_VSS_LOG", &vss_log),
        ]
    };
    let (code, log) = e.hodd_env(&["backup"], fake_vss)?;
    assert_eq!(code, 20, "{log}");
    assert_eq!(fs::read_to_string(result)?, "timeout");
    let s = e.status()?;
    assert_eq!(s["commit"], "not");
    assert_eq!(s["hooks"][0]["ok"], false, "{s}");
    let error = s["errors"][0].as_str().context("expected a string")?;
    // Status carries the run in run_id; the text does not repeat it.
    assert!(
        error.starts_with("worker deadline expired before VSS ("),
        "{s}"
    );
    let warning = s["warnings"][0].as_str().context("expected a string")?;
    assert!(warning.starts_with("hook slow: timed out"), "{s}");
    assert!(log.contains(&format!("warn: {warning}")), "{log}");
    assert!(e.vss_log().is_empty());
    assert_eq!(e.journal()?.last().context("empty list")?["state"], "not");
    Ok(())
}

/// With the fake VSS provider: `complete` only after commit, `abort` otherwise,
/// required/preferred. The fake's worker reads live files. Windows has no fake provider.
#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn vss_modes_and_release() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    let log = e.path("vss.log");
    let ok: [(&str, &Path); 2] = [
        ("HODD_FAKE_VSS", Path::new("ok")),
        ("HODD_FAKE_VSS_LOG", &log),
    ];

    e.write_config("required", "")?;
    let (code, err) = e.hodd_env(&["backup"], &ok)?;
    assert_eq!(code, 0, "{err}");
    let s = e.status()?;
    assert_eq!(s["vss"], "used", "{s}");
    assert_eq!(s["vss_release"], "completed");
    assert_eq!(s["writers"][0]["name"], "Fake Writer");
    assert_eq!(s["summary"]["total_files_processed"], 2, "{s}");
    assert_eq!(e.vss_log(), vec!["create", "complete"]);

    // Nothing committed (dry run) -> abort, never complete.
    fs::remove_file(&log)?;
    let (code, err) = e.hodd_env(&["backup", "--dry-run"], &ok)?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(e.status()?["vss_release"], "aborted");
    assert_eq!(e.vss_log(), vec!["create", "abort"]);

    // A failed before-snapshot hook: no set is ever created.
    fs::remove_file(&log)?;
    e.write_config(
        "required",
        &format!(
            "[[hook]]\nname = \"f\"\nwhen = \"before-snapshot\"\ncommand = {}\n",
            hook_command("exit 1", "exit 1"),
        ),
    )?;
    assert_eq!(e.hodd_env(&["backup"], &ok)?.0, 21);
    assert!(e.vss_log().is_empty());

    // required + failure -> 22 with the findings; preferred + failure -> live fallback.
    let fail: [(&str, &Path); 2] = [
        ("HODD_FAKE_VSS", Path::new("fail")),
        ("HODD_FAKE_VSS_LOG", &log),
    ];
    e.write_config("required", "")?;
    assert_eq!(e.hodd_env(&["backup"], &fail)?.0, 22);
    let s = e.status()?;
    assert_eq!(s["commit"], "not");
    assert_eq!(s["vss_release"], "failed");
    assert_eq!(
        s["writer_findings"]
            .as_array()
            .context("expected an array")?
            .len(),
        1,
        "{s}"
    );
    let recorded = s["warnings"].to_string();
    assert!(
        recorded.contains("COM security already fixed") && recorded.contains("AbortBackup failed"),
        "what a failed create reports besides its cause: {s}"
    );
    e.write_config("preferred", "")?;
    let (code, err) = e.hodd_env(&["backup"], &fail)?;
    assert_eq!(code, 0, "{err}");
    let s = e.status()?;
    assert_eq!(s["vss"], "fallback");
    assert!(s["vss_release"].is_null());
    // The fallback is the fake's deliberate failure, not a harness mistake.
    assert_eq!(
        e.vss_log().last().map(String::as_str),
        Some("create-failed")
    );
    assert_eq!(s["summary"]["total_files_processed"], 2, "live files: {s}");
    assert!(
        s["warnings"].to_string().contains("reading live files"),
        "{s}"
    );

    // off never touches VSS.
    fs::remove_file(&log)?;
    e.write_config("off", "")?;
    assert_eq!(e.hodd_env(&["backup"], &ok)?.0, 0);
    assert_eq!(e.status()?["vss"], "off");
    assert!(e.vss_log().is_empty());
    Ok(())
}

/// Writers whose status cannot be read after `BackupComplete` cost a warning. The release
/// itself is clean.
#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn a_clean_vss_release_still_reports_an_unavailable_writer_status() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    let mode = [("HODD_FAKE_VSS", Path::new("status-unavailable"))];
    let (code, err) = e.hodd_env(&["backup"], &mode)?;
    assert_eq!(code, 0, "{err}");
    let s = e.status()?;
    assert_eq!(s["vss_release"], "completed", "{s}");
    assert_eq!(s["cleanup"], "ok", "{s}");
    assert!(
        s["warnings"]
            .to_string()
            .contains("VSS attempt 1 failed and was retried: StartSnapshotSet failed"),
        "{s}"
    );
    assert!(
        s["warnings"]
            .to_string()
            .contains("after BackupComplete: writer status unavailable"),
        "{s}"
    );
    Ok(())
}

/// A writer that fails after the commit is a finding, shown by `status`, and changes nothing
/// about the run.
#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn a_writer_that_fails_at_backup_complete_is_a_finding() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    let mode = [("HODD_FAKE_VSS", Path::new("writer-failed"))];
    let (code, err) = e.hodd_env(&["backup"], &mode)?;
    assert_eq!(code, 0, "{err}");
    let finding = "writer `Fake Writer` failed-at-backup-complete in the complete status (failure 0xFFFFFFFF)";
    assert_eq!(err.matches(finding).count(), 1, "{err}");
    let s = e.status()?;
    assert_eq!(s["writer_findings"], serde_json::json!([finding]), "{s}");
    assert_eq!(s["writers"][1]["phase"], "complete", "{s}");
    assert_eq!(s["vss_release"], "completed", "{s}");
    assert_eq!(s["quality"], "complete", "{s}");
    assert_eq!(s["cleanup"], "ok", "{s}");
    assert!(!s["warnings"].to_string().contains("Fake Writer"), "{s}");
    let (code, out) = e.hodd(&["status"])?;
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.matches(finding).count(), 1, "{out}");
    Ok(())
}

/// A release whose outcome is lost claims neither an abort nor a completion.
#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn a_lost_vss_release_is_unfinished() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    let mode = [("HODD_FAKE_VSS", Path::new("lost"))];
    for (args, op) in [
        (&["backup"][..], "complete"),
        (&["backup", "--dry-run"], "abort"),
    ] {
        let (code, err) = e.hodd_env(args, &mode)?;
        assert_eq!(code, 0, "{err}");
        let s = e.status()?;
        assert_eq!(s["vss_release"], "unfinished", "{s}");
        assert_eq!(s["cleanup"], "vss-unfinished", "{s}");
        assert!(
            s["warnings"]
                .to_string()
                .contains(&format!("{op}: the VSS worker thread exited")),
            "{s}"
        );
    }
    Ok(())
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn vss_release_is_bounded() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config_backup("required", r#"vss-cleanup-timeout = "1s""#, "")?;
    let log = e.path("vss.log");
    let t = std::time::Instant::now();
    let (code, err) = e.hodd_env(
        &["backup"],
        &[
            ("HODD_FAKE_VSS", Path::new("hang")),
            ("HODD_FAKE_VSS_LOG", &log),
        ],
    )?;
    assert!(t.elapsed() < std::time::Duration::from_secs(60));
    assert_eq!(
        code, 0,
        "committed; the hung release only costs cleanup: {err}"
    );
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["cleanup"], "vss-unfinished");
    assert_eq!(s["vss_release"], "unfinished");
    assert_eq!(e.vss_log(), vec!["create", "complete"]);
    Ok(())
}

#[cfg(feature = "test-seams")]
#[test]
fn vss_test_command() -> Result<()> {
    let e = Env::new()?;
    // Windows has no fake provider; the bad-seam refusals below still hold there.
    let expected_log: &[&str] = if cfg!(windows) {
        &[]
    } else {
        &["create", "abort"]
    };
    if !cfg!(windows) {
        let log = e.path("vss.log");
        let (code, out) = e.hodd_env(
            &["vss-test"],
            &[
                ("HODD_FAKE_VSS", Path::new("ok")),
                ("HODD_FAKE_VSS_LOG", &log),
            ],
        )?;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Fake Writer"), "{out}");
        assert!(out.contains("aborted     ok"), "{out}");
        assert_eq!(e.vss_log(), expected_log);
    }

    // A bad seam refuses the invocation before any work, whatever the command and VSS
    // mode: no create, and a backup under `vss = "off"` takes no lock and writes no status.
    e.write_config("off", "")?;
    for mode in ["", "typo"] {
        for args in [&["vss-test"][..], &["backup"], &["backup", "--no-vss"]] {
            let (code, out) = e.hodd_env(args, &[("HODD_FAKE_VSS", Path::new(mode))])?;
            assert_eq!(code, 1, "{args:?}: {out}");
            assert!(out.contains("invalid HODD_FAKE_VSS"), "{args:?}: {out}");
        }
    }
    assert_eq!(e.vss_log(), expected_log);
    assert!(e.status().is_err(), "a refused invocation wrote status");
    Ok(())
}

/// The shipped binary takes nothing from the test seams, whatever features the build
/// enabled: fake VSS and a worker hang point are ignored, so `required` VSS on Linux is
/// unavailable (exit 22) and `off` backs up normally.
#[test]
fn shipped_binary_ignores_test_seams() -> Result<()> {
    let e = Env::new()?;
    let seams: [(&str, &Path); 3] = [
        ("HODD_FAKE_VSS", Path::new("ok")),
        ("HODD_FAKE_WORKER_HANG", Path::new("after-started")),
        ("HODD_BENCH_WORKER_REPORT", Path::new("")),
    ];
    assert_eq!(e.hodd(&["init"])?.0, 0);
    #[cfg(unix)]
    {
        let (code, out) = e.run(hodd_command(), &["vss-test"], &seams)?;
        assert_eq!(code, 22, "{out}");
        assert!(out.contains("VSS is only available on Windows"), "{out}");
        e.write_config("required", "")?;
        let (code, out) = e.run(hodd_command(), &["backup"], &seams)?;
        assert_eq!(code, 22, "{out}");
        assert_eq!(e.status()?["commit"], "not");
        e.write_config("off", "")?;
    }
    #[cfg(windows)]
    let seams = [("HODD_FAKE_VSS", Path::new("invalid")), seams[1], seams[2]];
    let (code, out) = e.run(hodd_command(), &["backup"], &seams)?;
    assert_eq!(code, 0, "{out}");
    assert_eq!(e.status()?["commit"], "committed");
    Ok(())
}

/// What the supervisor logs once it has seen an interrupt during an always-after hook and has
/// not stopped the hook for it.
#[cfg(unix)]
const INTERRUPT_SEEN: &str = "interrupted: the cleanup hook runs on";
/// The same for a console close.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
const CLOSE_SEEN: &str = "the console is closing: the cleanup hook is stopped when";

/// Interrupts the run whose stderr goes to `log`, and waits until it has seen that during an
/// always-after hook. The hook must be held until this returns, and released on an error too.
#[cfg(unix)]
fn interrupt_cleanup_hook(child: &std::process::Child, log: &Path) -> Result<()> {
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    anyhow::ensure!(k.success(), "kill: {k}");
    let started = std::time::Instant::now();
    loop {
        let text = fs::read_to_string(log)?;
        if text.contains(INTERRUPT_SEEN) {
            return Ok(());
        }
        anyhow::ensure!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the supervisor did not see the interrupt, or stopped the hook: {text}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Waits until `path` exists.
fn wait_for_file(path: &std::path::Path, what: &str) {
    let t = std::time::Instant::now();
    while !path.exists() {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(30),
            "{what} never appeared"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn process_is_live(pid: libc::pid_t) -> Result<bool> {
    // SAFETY: callers pass a positive PID, and signal zero only probes it.
    if unsafe { libc::kill(pid, 0) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(err).context("probing a hook process");
    }
    // An orphan killed with the hook may remain a zombie if the container's
    // init is slow to reap it. Linux exposes its state even in that case.
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let (_, fields) = stat.rsplit_once(") ").context("malformed proc stat")?;
                Ok(!fields.starts_with("Z "))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).context("reading hook process state"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    Ok(true)
}

/// SIGINT while a hook runs: the hook is killed, status is written, exit 130. The
/// cleanup phase still runs and is told the run was interrupted; after-success is not.
#[cfg(unix)]
#[test]
fn interrupt_exits_130_with_status() -> Result<()> {
    let e = Env::initialized()?;
    let started = e.path("slow-pids");
    let cleanup = e.path("cleanup-result");
    let success = e.path("success-ran");
    let hooks = format!(
        r#"
[[hook]]
name = "slow"
when = "before-snapshot"
command = ["/bin/sh", "-c", 'sleep 120 </dev/null >/dev/null 2>&1 & printf "%s %s" "$$" "$!" > "{started}.tmp"; mv "{started}.tmp" "{started}"; wait']
timeout = "90s"

[[hook]]
name = "success"
when = "after-success"
command = ["/bin/sh", "-c", 'touch "{success}"']
"#,
        started = started.display(),
        success = success.display(),
    );
    e.write_config("off", &(hooks + &record_result_hook(&cleanup)))?;
    let child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    // Wait until the hook's own process runs, then interrupt the supervisor only.
    wait_for_file(&started, "the slow hook's PID record");
    let pids = fs::read_to_string(started)?
        .split_whitespace()
        .map(str::parse::<libc::pid_t>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(pids.len(), 2);
    for &pid in &pids {
        assert!(
            pid > 0 && process_is_live(pid)?,
            "hook process {pid} never ran"
        );
    }
    let interrupted_at = std::time::Instant::now();
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    assert!(k.success());
    let out = child.wait_with_output()?;
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        interrupted_at.elapsed() < std::time::Duration::from_secs(25),
        "supervisor did not exit promptly after SIGINT"
    );
    let reaping = std::time::Instant::now();
    for pid in pids {
        while process_is_live(pid)? {
            assert!(
                reaping.elapsed() < std::time::Duration::from_secs(5),
                "hook process {pid} survived the supervisor's interrupt"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let s = e.status()?;
    assert_eq!(s["exit_code"], 130);
    assert_eq!(s["commit"], "not");
    let hooks = s["hooks"].as_array().context("hooks is an array")?;
    let hook = |name: &str| hooks.iter().find(|h| h["name"] == name);
    assert_eq!(hook("slow").context("slow hook recorded")?["ok"], false);
    assert!(hook("success").is_none());
    assert_eq!(
        hook("cleanup").context("cleanup hook recorded")?["ok"],
        true
    );
    assert_eq!(fs::read_to_string(&cleanup)?, "interrupted");
    assert!(!success.exists(), "after-success ran on an interrupted run");
    let j = e.journal()?;
    assert_eq!(j.last().context("empty list")?["state"], "not");
    Ok(())
}

/// SIGINT while the repository server holds a request: the run does not wait for the reply.
/// The configured request timeout and the deadline are minutes away.
#[cfg(unix)]
#[test]
fn interrupt_does_not_wait_for_a_repository_request() -> Result<()> {
    let e = Env::new()?;
    let server = std::net::TcpListener::bind("127.0.0.1:0")?;
    server.set_nonblocking(true)?;
    let local = config_path(&e.path("repo")).to_string();
    let config = fs::read_to_string(e.config())?.replace(
        &format!("url = {local}"),
        &format!("url = \"rest:http://{}/repo/\"", server.local_addr()?),
    );
    fs::write(e.config(), config)?;
    let mut child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    // The request is in flight once its first bytes are here. It is never answered.
    let timeout = std::time::Duration::from_secs(30);
    let started = std::time::Instant::now();
    let request = loop {
        match server.accept() {
            Ok((mut request, _)) => {
                request.set_nonblocking(false)?;
                request.set_read_timeout(Some(timeout))?;
                break std::io::Read::read_exact(&mut request, &mut [0; 4]).map(|()| request);
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock && started.elapsed() < timeout =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => break Err(err),
        }
    };
    if request.is_err() {
        child.kill()?;
        _ = child.wait()?;
    }
    let _request = request.context("the run sent no request")?;
    assert_interrupt_leaves_the_step(&e, child, "the repository probe")
}

/// SIGINT while a password file gives no data, as on a share that does not answer. The FIFO
/// can only be opened for writing without blocking once the run has it open for reading.
#[cfg(unix)]
#[test]
fn interrupt_does_not_wait_for_a_password_file() -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let e = Env::new()?;
    let password = e.path("pw");
    fs::remove_file(&password)?;
    make_fifo(&password)?;
    let mut child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let started = std::time::Instant::now();
    let writer = loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&password)
        {
            Err(err)
                if err.raw_os_error() == Some(libc::ENXIO)
                    && started.elapsed() < std::time::Duration::from_secs(30) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => break other,
        }
    };
    if writer.is_err() {
        child.kill()?;
        _ = child.wait()?;
    }
    let _writer = writer.context("the run did not open the password file")?;
    assert_interrupt_leaves_the_step(&e, child, "the read of the password files")
}

#[cfg(unix)]
fn make_fifo(path: &Path) -> Result<()> {
    let made = Command::new("mkfifo").arg(path).status()?;
    anyhow::ensure!(made.success(), "mkfifo {}: {made}", path.display());
    Ok(())
}

/// The exit code and stderr of a run that must end although `step` never does. One that waits
/// for the step is killed, since nothing else would end the test.
#[cfg(unix)]
fn finish_without_waiting_for(
    mut child: std::process::Child,
    step: &str,
) -> Result<(Option<i32>, String)> {
    let started = std::time::Instant::now();
    let mut waited = false;
    while child.try_wait()?.is_none() {
        if started.elapsed() > std::time::Duration::from_secs(25) {
            waited = true;
            child.kill()?;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output()?;
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    anyhow::ensure!(!waited, "the run waited for {step}: {log}");
    Ok((out.status.code(), log))
}

/// Interrupts a run whose `step` is blocked. It ends without it, with everything written.
#[cfg(unix)]
fn assert_interrupt_leaves_the_step(e: &Env, child: std::process::Child, step: &str) -> Result<()> {
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    assert!(k.success());
    let (code, log) = finish_without_waiting_for(child, step)?;
    assert_eq!(code, Some(130), "{log}");
    let s = e.status()?;
    assert_eq!(s["exit_code"], 130);
    assert_eq!(s["commit"], "not");
    assert!(
        s["warnings"]
            .to_string()
            .contains(&format!("{step}: still running")),
        "{s}"
    );
    // The process ends without the thread only once everything is written, the logs included.
    let run_log = fs::read_to_string(s["log"].as_str().context("no run log")?)?;
    for log in [&*log, &*run_log] {
        let finished = log.find("finished: exit 130").context("no last line")?;
        assert!(
            log[finished..].contains("ending the process without its thread"),
            "{log}"
        );
    }
    assert_eq!(
        e.journal()?.last().context("empty journal")?["state"],
        "not"
    );
    Ok(())
}

/// A hook leaves a manifest that cannot be read to its end: the soft deadline ends the check,
/// with exit 20 whatever the hook's policy, and the after hooks still run.
#[cfg(unix)]
fn manifest_check_ends_at_the_soft_deadline(on_failure: &str, error: &str) -> Result<()> {
    let e = Env::initialized()?;
    let result = e.path("cleanup-result");
    let hook = format!(
        r#"
[[hook]]
name = "stuck"
when = "before-snapshot"
command = {}
manifest = true
on-failure = "{on_failure}"
"#,
        hook_command(r#"exec mkfifo "$HODD_MANIFEST""#, ""),
    );
    e.write_config("off", &(hook + &record_result_hook(&result)))?;
    let config = fs::read_to_string(e.config())?
        .replace("max-runtime = \"10m\"", "max-runtime = \"5s\"")
        .replace("cleanup-budget = \"1m\"", "cleanup-budget = \"1s\"");
    fs::write(e.config(), config)?;
    let child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let (code, log) = finish_without_waiting_for(child, "the check of the manifest")?;
    assert_eq!(code, Some(20), "{log}");
    assert_eq!(fs::read_to_string(result)?, "timeout");
    let s = e.status()?;
    assert_eq!(s["commit"], "not");
    let hook_error = s["hooks"][0]["error"].as_str().context("no hook error")?;
    assert!(hook_error.starts_with("checking manifest "), "{s}");
    assert!(
        hook_error.ends_with("not finished by the run's soft deadline"),
        "{s}"
    );
    assert!(s["errors"].to_string().contains(error), "{s}");
    assert!(
        log.contains("ending the process without its thread"),
        "{log}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn manifest_check_of_an_abort_hook_ends_at_the_soft_deadline() -> Result<()> {
    manifest_check_ends_at_the_soft_deadline("abort", "during before-snapshot hook stuck")
}

#[cfg(unix)]
#[test]
fn manifest_check_of_a_warn_hook_ends_at_the_soft_deadline() -> Result<()> {
    manifest_check_ends_at_the_soft_deadline("warn", "worker deadline expired before VSS")
}

/// The outcome is journaled before the after hooks, so a run killed during them keeps it.
#[test]
fn kill_during_an_after_hook_keeps_the_outcome() -> Result<()> {
    let e = Env::initialized()?;
    let started = e.path("cleanup-started");
    let marker = shell_path(&started);
    let command = hook_command(
        &format!("touch {marker}; sleep 60"),
        &format!("[IO.File]::WriteAllText({marker}, ''); Start-Sleep 60"),
    );
    e.write_config(
        "off",
        &format!("[[hook]]\nname = \"cleanup\"\nwhen = \"always-after\"\ntimeout = \"90s\"\ncommand = {command}\n"),
    )?;
    let mut child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    wait_for_file(&started, "the cleanup hook's start marker");
    child.kill()?;
    _ = child.wait()?;
    assert!(!e.path("state/status.json").exists());
    // Read before another run could reconcile it.
    let recorded = e.journal()?.pop().context("empty journal")?;
    assert_eq!(recorded["state"], "committed", "{recorded}");
    assert_eq!(recorded["quality"], "complete", "{recorded}");
    assert!(recorded["snapshot_id"].is_string(), "{recorded}");

    // A run that never lists the repository still knows of it.
    e.write_config("off", "")?;
    fs::write(e.path("pw"), b"wrong\n")?;
    assert_eq!(e.hodd(&["backup", "--dry-run"])?.0, 12);
    let s = e.status()?;
    assert_eq!(
        s["last_success"]["snapshot_id"], recorded["snapshot_id"],
        "{s}"
    );
    assert_eq!(s["last_success"]["time"], recorded["time"], "{s}");
    Ok(())
}

/// SIGINT while an always-after hook runs: the hook is not stopped, and the settled
/// exit and `HODD_RESULT` are kept.
#[cfg(unix)]
#[test]
fn interrupt_does_not_stop_a_running_cleanup_hook() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    let started = e.path("cleanup-started");
    let release = e.path("cleanup-release");
    let done = e.path("cleanup-done");
    // The hook holds until the test releases it after the signal, so the interrupt
    // provably lands while it runs. Its own timeout bounds the hold.
    e.write_config(
        "off",
        &format!(
            "[[hook]]\nname = \"cleanup\"\nwhen = \"always-after\"\ntimeout = \"60s\"\ncommand = [\"/bin/sh\", \"-c\", \"touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf %s \\\"$HODD_RESULT\\\" > '{}'\"]\n",
            started.display(),
            release.display(),
            done.display(),
        ),
    )?;
    let log = e.path("run.stderr");
    let mut child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(fs::File::create(&log)?)
        .spawn()?;
    wait_for_file(&started, "the cleanup hook's start marker");
    let recorded = e.journal()?.pop().context("empty journal")?;
    let seen = interrupt_cleanup_hook(&child, &log);
    fs::write(&release, b"")?;
    let status = child.wait()?;
    seen?;
    assert_eq!(status.code(), Some(0), "{}", fs::read_to_string(&log)?);
    assert_eq!(fs::read_to_string(&done)?, "ok");
    let s = e.status()?;
    assert_eq!(s["hooks"][0]["ok"], true);
    // Freshness dates from the commit, not from the end of the hooks.
    assert_eq!(s["last_success"]["time"], recorded["time"]);
    Ok(())
}

/// A hook program that cannot be opened, as on a share that does not answer: the start of the
/// hook waits in `execve` until the lease is given back, or the system breaks it (after 45
/// seconds by default).
#[cfg(target_os = "linux")]
struct HeldProgram(fs::File);

#[cfg(target_os = "linux")]
impl HeldProgram {
    fn new(path: &Path, script: &str) -> Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        fs::write(path, format!("#!/bin/sh\n{script}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        let file = fs::File::open(path)?;
        // The notice of the waiting open, a SIGIO, would end this process by default. The
        // runner gives each test a process of its own.
        // SAFETY: plain syscalls on a live descriptor.
        let ok = unsafe {
            libc::signal(libc::SIGIO, libc::SIG_IGN) != libc::SIG_ERR
                && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) == 0
        };
        anyhow::ensure!(ok, "taking a lease: {}", std::io::Error::last_os_error());
        Ok(Self(file))
    }

    /// Waits until something is held.
    fn wait_for_a_start(&self) {
        use std::os::fd::AsRawFd;

        let started = std::time::Instant::now();
        loop {
            // SAFETY: plain syscall on a live descriptor.
            let lease = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_GETLEASE) };
            assert!(lease >= 0, "{}", std::io::Error::last_os_error());
            if lease != libc::F_WRLCK {
                break;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "nothing opened the hook program"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// SIGINT while a before-snapshot hook is being started: the hook never runs, the cleanup hook
/// does, and status is written.
#[cfg(target_os = "linux")]
#[test]
fn interrupt_does_not_wait_for_the_start_of_a_hook() -> Result<()> {
    let e = Env::initialized()?;
    let program = e.path("held");
    let ran = e.path("ran");
    let cleanup = e.path("cleanup-result");
    let held = HeldProgram::new(&program, &format!("touch {}", shell_path(&ran)))?;
    let hook = format!(
        "[[hook]]\nname = \"held\"\nwhen = \"before-snapshot\"\ntimeout = \"9m\"\ncommand = [{}]\n",
        config_path(&program)
    );
    e.write_config("off", &(hook + &record_result_hook(&cleanup)))?;
    let child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    held.wait_for_a_start();
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    assert!(k.success());
    let (code, log) = finish_without_waiting_for(child, "the start of a hook")?;
    drop(held);
    assert_eq!(code, Some(130), "{log}");
    let s = e.status()?;
    assert_eq!(s["exit_code"], 130);
    assert_eq!(s["commit"], "not");
    let error = s["hooks"][0]["error"].as_str().context("no hook error")?;
    assert!(error.starts_with("interrupted while starting"), "{s}");
    assert_eq!(fs::read_to_string(cleanup)?, "interrupted");
    assert!(!ran.exists(), "a hook that was given up ran");
    Ok(())
}

/// An always-after hook that cannot be started takes its own timeout, not the run's status.
/// An interrupt does not give its start up: the next one, let go after it, still runs.
#[cfg(target_os = "linux")]
#[test]
fn a_cleanup_hook_that_cannot_start_ends_at_its_timeout() -> Result<()> {
    let e = Env::initialized()?;
    let [stuck, late] = ["stuck", "late"].map(|name| e.path(name));
    let [stuck_ran, late_ran] = ["stuck-ran", "late-ran"].map(|name| e.path(name));
    let held_stuck = HeldProgram::new(&stuck, &format!("touch {}", shell_path(&stuck_ran)))?;
    let held_late = HeldProgram::new(&late, &format!("touch {}", shell_path(&late_ran)))?;
    let hook = |name: &str, timeout: &str, program: &Path| {
        format!(
            "[[hook]]\nname = \"{name}\"\nwhen = \"always-after\"\ntimeout = \"{timeout}\"\ncommand = [{}]\n",
            config_path(program)
        )
    };
    e.write_config(
        "off",
        &(hook("stuck", "1s", &stuck) + &hook("late", "9m", &late)),
    )?;
    let log = e.path("run.stderr");
    let child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(fs::File::create(&log)?)
        .spawn()?;
    held_late.wait_for_a_start();
    let seen = interrupt_cleanup_hook(&child, &log);
    drop(held_late);
    let ended = finish_without_waiting_for(child, "the start of a cleanup hook");
    drop(held_stuck);
    let log = fs::read_to_string(&log)?;
    seen?;
    let (code, _) = ended.with_context(|| log.clone())?;
    assert_eq!(code, Some(0), "{log}");
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["hooks"][0]["ok"], false);
    let error = s["hooks"][0]["error"].as_str().context("no hook error")?;
    assert!(
        error.starts_with("timed out at its own limit") && error.contains("while starting"),
        "{s}"
    );
    assert_eq!(s["hooks"][1]["ok"], true, "{s}");
    assert!(late_ran.exists());
    assert!(!stuck_ran.exists(), "a hook that was given up ran");
    Ok(())
}

/// A parent root that cannot be read makes the backup read every file, so status names it
/// even if the run is then stopped before the worker's result.
#[cfg(feature = "test-seams")]
#[test]
fn stopped_run_still_reports_an_unreadable_parent_root() -> Result<()> {
    let e = Env::initialized()?;
    e.backup()?;
    for entry in fs::read_dir(e.path("repo/data"))? {
        let path = entry?.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        }
    }
    fs::remove_dir_all(e.path("state/cache"))?;
    let cfg = fs::read_to_string(e.config())?
        .replace(r#"max-runtime = "10m""#, r#"max-runtime = "12s""#)
        .replace(r#"cleanup-budget = "1m""#, r#"cleanup-budget = "2s""#);
    fs::write(e.config(), cfg)?;
    let (code, log) = e.hodd_env(
        &["backup"],
        &[("HODD_FAKE_WORKER_HANG", Path::new("after-started"))],
    )?;
    assert_eq!(code, 20, "{log}");
    let s = e.status()?;
    let warnings = s["warnings"].to_string();
    assert!(
        warnings.contains("the tree of parent") && warnings.contains("backing up without a parent"),
        "{s}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn deny_pidfd_open(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the pre-exec callback uses only stack data and syscalls. The filter
    // is copied by the kernel and changes only this subprocess and its children.
    unsafe {
        command.pre_exec(|| {
            let pidfd_open = u32::try_from(libc::SYS_pidfd_open)
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
            let mut filter = [
                instruction(0x20, 0, 0, 0), // BPF_LD | BPF_W | BPF_ABS: seccomp_data.nr
                instruction(0x15, 0, 1, pidfd_open), // BPF_JMP | BPF_JEQ | BPF_K
                instruction(0x06, 0, 0, libc::SECCOMP_RET_ERRNO | 1), // BPF_RET | BPF_K: EPERM
                instruction(0x06, 0, 0, libc::SECCOMP_RET_ALLOW),
            ];
            let mut program = libc::sock_fprog {
                len: 4,
                filter: filter.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &raw mut program,
                ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn worker_can_finish_without_pidfd() -> Result<()> {
    let e = Env::initialized()?;
    let mut cmd = hodd_command();
    cmd.args(["backup", "--config"]).arg(e.config());
    deny_pidfd_open(&mut cmd);
    let out = cmd.output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(e.status()?["commit"], "committed");
    Ok(())
}

// The deadline tests below wait out real deadlines, on purpose. That wait is what they test:
// the bound handed from the run to the poll and what ends it. A clock that a test can move would
// be a second source of time in production code, and would skip part of that path. The arithmetic
// of a deadline has unit tests with given instants (`deadline.rs`). Each stop is a test of its
// own, so the waits run side by side and do not add up to the runner's limit for one test.

/// The soft deadline of a run with [`set_short_deadline`].
#[cfg(all(not(windows), feature = "test-seams"))]
const SHORT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(all(not(windows), feature = "test-seams"))]
fn set_short_deadline(e: &Env) -> Result<()> {
    let config = fs::read_to_string(e.config())?
        .replace("max-runtime = \"10m\"", "max-runtime = \"6s\"")
        .replace("cleanup-budget = \"1m\"", "cleanup-budget = \"1s\"");
    Ok(fs::write(e.config(), config)?)
}

#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn deadline_ends_a_stalled_worker_stdin() -> Result<()> {
    stalled_worker_stdin_is_supervised(false)
}

#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn interrupt_ends_a_stalled_worker_stdin() -> Result<()> {
    stalled_worker_stdin_is_supervised(true)
}

/// Whether the pipe that is the stdin of process `pid` takes no more, so that whoever writes to
/// it is blocked.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
fn stdin_pipe_is_full(pid: libc::pid_t) -> Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let pipe = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/{pid}/fd/0"))?;
    let mut fd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one live descriptor and writable storage for its result.
    let ready = unsafe { libc::poll(&raw mut fd, 1, 0) };
    anyhow::ensure!(ready >= 0, "poll: {}", std::io::Error::last_os_error());
    Ok(ready == 0)
}

/// The worker never reads its job, which is larger than the pipe: the blocked write holds back
/// neither the deadline nor an interrupt.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
fn stalled_worker_stdin_is_supervised(interrupt: bool) -> Result<()> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let e = Env::initialized()?;
    // A serialized job larger than a Linux pipe, with valid distinct globs.
    let globs: Vec<_> = (0..2048)
        .map(|n| format!("**/{}-{n}.skip", "x".repeat(500)))
        .collect();
    e.write_config(
        "required",
        &format!("globs = {}", serde_json::to_string(&globs)?),
    )?;
    let cfg = fs::read_to_string(e.config())?
        .replace(r#"max-runtime = "10m""#, r#"max-runtime = "8s""#)
        .replace(r#"cleanup-budget = "1m""#, r#"cleanup-budget = "1s""#);
    fs::write(e.config(), cfg)?;

    let marker = e.path("before-read");
    let mut cmd = driver_command();
    cmd.args(["backup", "--config"])
        .arg(e.config())
        .env("HODD_FAKE_VSS", "ok")
        .env("HODD_FAKE_VSS_LOG", e.path("vss.log"))
        .env("HODD_FAKE_WORKER_HANG", "before-read")
        .env("HODD_FAKE_WORKER_MARKER", &marker)
        .stderr(Stdio::piped());
    deny_pidfd_open(&mut cmd);
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let mut blocked = false;
    while child.try_wait()?.is_none() {
        // The marker can be there before the PID is in it, and the worker can go at any time.
        if !blocked
            && let Ok(pid) = fs::read_to_string(&marker)
            && let Ok(worker) = pid.parse()
        {
            blocked = stdin_pipe_is_full(worker).unwrap_or(false);
            if blocked && interrupt {
                send_signal(libc::pid_t::try_from(child.id())?, libc::SIGINT)?;
            }
        }
        if start.elapsed() >= Duration::from_secs(15) {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("supervisor stalled handing off the worker job (blocked: {blocked})");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = start.elapsed();
    let out = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(blocked, "the job never filled the worker's stdin: {stderr}");
    assert_eq!(
        out.status.code(),
        Some(if interrupt { 130 } else { 20 }),
        "{stderr}"
    );
    assert!(
        interrupt || elapsed >= Duration::from_secs(7),
        "stopped after {elapsed:?}, before the soft deadline: {stderr}"
    );
    let status = e.status()?;
    assert_eq!(status["commit"], "not", "{status}");
    assert_eq!(status["cleanup"], "ok", "{status}");
    assert_eq!(status["vss_release"], "aborted", "{status}");
    assert_eq!(e.vss_log(), vec!["create", "abort"]);
    Ok(())
}

/// Stderr that accepts nothing (a full pipe whose reader never reads) holds back neither a
/// backup nor its deadline, and the run log is still whole.
#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn stalled_stderr_does_not_stall_the_run() -> Result<()> {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let e = Env::initialized()?;
    let cfg = fs::read_to_string(e.config())?
        .replace(r#"max-runtime = "10m""#, r#"max-runtime = "6s""#)
        .replace(r#"cleanup-budget = "1m""#, r#"cleanup-budget = "1s""#);
    fs::write(e.config(), cfg)?;
    for hang in [false, true] {
        let (_reader, mut stderr) = UnixStream::pair()?;
        stderr.set_nonblocking(true)?;
        loop {
            match stderr.write(&[b'x'; 4096]) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err.into()),
            }
        }
        stderr.set_nonblocking(false)?;
        let mut cmd = driver_command();
        cmd.args(["-vv", "backup", "--config"])
            .arg(e.config())
            .stderr(Stdio::from(OwnedFd::from(stderr)));
        if hang {
            cmd.env("HODD_FAKE_WORKER_HANG", "after-started")
                .env("HODD_FAKE_WORKER_MARKER", e.path("hung"));
        }
        let mut child = cmd.spawn()?;
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if start.elapsed() >= Duration::from_secs(40) {
                child.kill()?;
                child.wait()?;
                anyhow::bail!("a stalled stderr stopped the run (hang: {hang})");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(if hang { 20 } else { 0 }));
        let report = e.status()?;
        assert_eq!(
            report["commit"],
            if hang { "unknown" } else { "committed" },
            "{report}"
        );
        assert!(!report.to_string().contains("incomplete"), "{report}");
        let log = fs::read_to_string(report["log"].as_str().context("no run log")?)?;
        assert!(log.contains("debug: worker: running job"), "{log}");
        assert!(
            log.lines()
                .last()
                .is_some_and(|line| line.contains("finished: exit ")),
            "{log}"
        );
    }
    Ok(())
}

/// A worker stopped on the soft deadline is reaped, the set released
/// (abort), exit 20; `commit` is `not` only when the whole output shows it never started.
#[cfg(all(not(windows), feature = "test-seams"))]
fn worker_deadline_stop(point: &str, commit: &str) -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    set_short_deadline(&e)?;
    let log = e.path("vss.log");
    let vss = [
        ("HODD_FAKE_VSS", Path::new("ok")),
        ("HODD_FAKE_VSS_LOG", &log),
    ];
    let err = stop_at_the_deadline(&e, point, &vss)?;
    let s = e.status()?;
    assert_eq!(s["commit"], commit, "{s}: {err}");
    assert_eq!(s["vss_release"], "aborted", "{s}");
    assert_eq!(s["cleanup"], "ok", "{s}");
    assert_eq!(
        s["warnings"].to_string().contains("last warning counts"),
        point == "after-started",
        "{s}"
    );
    assert_eq!(e.vss_log(), vec!["create", "abort"]);
    assert_eq!(e.journal()?.last().context("empty list")?["state"], commit);
    Ok(())
}

/// Runs a backup whose worker hangs at `point` until the soft deadline of
/// [`set_short_deadline`] stops it, not before, and returns its output.
#[cfg(all(not(windows), feature = "test-seams"))]
fn stop_at_the_deadline(e: &Env, point: &str, env: &[(&str, &Path)]) -> Result<String> {
    let marker = e.path(point);
    let hang = [
        ("HODD_FAKE_WORKER_HANG", Path::new(point)),
        ("HODD_FAKE_WORKER_MARKER", &marker),
    ];
    let started = std::time::Instant::now();
    let (code, err) = e.hodd_env(&["backup"], &[env, &hang].concat())?;
    let elapsed = started.elapsed();
    assert_eq!(code, 20, "{err}");
    assert!(marker.exists(), "the worker never reached {point}: {err}");
    assert!(
        elapsed >= SHORT_DEADLINE,
        "stopped after {elapsed:?}: {err}"
    );
    Ok(err)
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn deadline_stops_a_worker_that_has_not_started() -> Result<()> {
    worker_deadline_stop("before-started", "not")
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn deadline_stops_a_worker_that_has_started() -> Result<()> {
    worker_deadline_stop("after-started", "unknown")
}

/// A stop after the commit still ends the run with exit 20. A result that arrived counts at
/// once; without one the next run judges the snapshot, which can then be its parent. The
/// snapshot says itself that it holds the manifest's file.
#[cfg(all(not(windows), feature = "test-seams"))]
fn deadline_after_commit_does_not_lose_the_backup(
    point: &str,
    files: u64,
    quality: Option<&str>,
) -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("off", &manifest_hook(&e.path("data/stage/db.bak"))?)?;
    let cfg = fs::read_to_string(e.config())?;
    set_short_deadline(&e)?;
    let err = stop_at_the_deadline(&e, point, &[])?;
    let stopped = e.status()?;
    assert_eq!(stopped["commit"], "committed", "{stopped}: {err}");
    assert_eq!(stopped["quality"].as_str(), quality, "{stopped}");
    // Nothing in the status says that the zeros before the counts are no counts.
    assert_eq!(
        stopped["summary"]["total_files_processed"], files,
        "{stopped}"
    );
    assert_eq!(
        stopped["artifacts"].as_array().map(Vec::len),
        Some(usize::from(quality.is_some())),
        "{stopped}"
    );
    // The final warning counts are there without the worker's result.
    let warnings = stopped["warnings"].to_string();
    assert!(warnings.contains("excluded by glob: 1"), "{stopped}");
    assert!(!warnings.contains("last warning counts"), "{stopped}");
    assert_eq!(
        stopped["last_success"].is_null(),
        quality.is_none(),
        "{stopped}"
    );

    fs::write(e.config(), cfg)?;
    let next = e.backup()?;
    assert_eq!(next["parent_id"], stopped["snapshot_id"], "{next}");
    let judged = e
        .journal()?
        .into_iter()
        .rfind(|entry| entry["run_id"] == stopped["run_id"])
        .context("no entry of the stopped run")?;
    assert_eq!(judged["quality"], "complete", "{judged}");
    assert_eq!(judged["snapshot_id"], stopped["snapshot_id"]);
    Ok(())
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn deadline_right_after_the_commit_does_not_lose_the_backup() -> Result<()> {
    deadline_after_commit_does_not_lose_the_backup("after-committed", 0, None)
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn deadline_after_the_counts_does_not_lose_the_backup() -> Result<()> {
    deadline_after_commit_does_not_lose_the_backup("after-counts", 3, None)
}

#[cfg(all(not(windows), feature = "test-seams"))]
#[test]
fn deadline_after_the_result_does_not_lose_the_backup() -> Result<()> {
    deadline_after_commit_does_not_lose_the_backup("after-result", 3, Some("complete"))
}

/// A registered task limit below what `max-runtime` needs refuses the run at admission:
/// exit 1, a status saying why with the earlier success kept, no hooks; a limit that
/// covers it runs normally.
#[test]
fn task_time_limit_refuses_an_outgrown_registration() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    let marker = e.path("after-ran");
    e.write_config(
        "off",
        &format!(
            r#"
[[hook]]
name = "after"
when = "always-after"
command = {}
timeout = "30s"
"#,
            marker_command(&marker)
        ),
    )?;
    // max-runtime 10m needs 10 + 30 minutes; a covering limit runs normally.
    let (code, err) = e.hodd(&["backup", "--task-time-limit-minutes", "40"])?;
    assert_eq!(code, 0, "{err}");
    assert!(marker.exists(), "always-after did not run");
    let good = e.status()?["snapshot_id"].clone();
    assert!(good.is_string(), "{good}");
    fs::remove_file(&marker)?;

    let (code, err) = e.hodd(&["backup", "--task-time-limit-minutes", "39"])?;
    assert_eq!(code, 1, "{err}");
    let s = e.status()?;
    assert_eq!(s["commit"], "not", "{s}");
    assert_eq!(s["last_success"]["snapshot_id"], good, "{s}");
    assert!(s["host"].is_null(), "{s}");
    assert!(s["hooks"].as_array().is_none_or(Vec::is_empty), "{s}");
    let text = s.to_string();
    assert!(
        text.contains("at least 40 min") && text.contains("39 min"),
        "{s}"
    );
    assert!(!marker.exists(), "always-after ran on a refusal");
    assert_eq!(e.journal()?.last().context("empty list")?["state"], "not");
    Ok(())
}

#[cfg(all(unix, feature = "test-seams"))]
#[test]
fn interrupt_during_worker() -> Result<()> {
    interrupt_hanging_worker(WorkerInterrupt::Supervisor(libc::SIGINT))
}

#[cfg(all(unix, feature = "test-seams"))]
#[test]
fn sigterm_during_worker() -> Result<()> {
    interrupt_hanging_worker(WorkerInterrupt::Supervisor(libc::SIGTERM))
}

#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn process_group_sigint_stops_supervised_worker() -> Result<()> {
    interrupt_hanging_worker(WorkerInterrupt::Group)
}

#[cfg(all(target_os = "linux", feature = "test-seams"))]
#[test]
fn second_signal_hard_stop_takes_worker_with_it() -> Result<()> {
    interrupt_hanging_worker(WorkerInterrupt::HardStop)
}

#[cfg(all(unix, feature = "test-seams"))]
#[derive(Clone, Copy)]
enum WorkerInterrupt {
    Supervisor(libc::c_int),
    #[cfg(target_os = "linux")]
    Group,
    #[cfg(target_os = "linux")]
    HardStop,
}

#[cfg(all(unix, feature = "test-seams"))]
fn interrupt_hanging_worker(mode: WorkerInterrupt) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let e = Env::initialized()?;
    let marker = e.path("worker-hang");
    let log = e.path("interrupt.stderr");
    let mut child = driver_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .env("HODD_FAKE_WORKER_HANG", "after-started")
        .env("HODD_FAKE_WORKER_MARKER", &marker)
        .stderr(fs::File::create(&log)?)
        .process_group(0)
        .spawn()?;

    let mut worker_pid = None;
    let result = (|| -> Result<()> {
        let supervisor = libc::pid_t::try_from(child.id())?;
        let worker =
            wait_for_interrupt_test("worker PID marker", || match fs::read_to_string(&marker) {
                Ok(pid) if pid.is_empty() => Ok(None),
                Ok(pid) => Ok(Some(pid.parse::<libc::pid_t>()?)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err.into()),
            })?;
        anyhow::ensure!(worker > 0 && process_is_live(worker)?, "worker is not live");
        worker_pid = Some(worker);

        let terminal_state = match mode {
            WorkerInterrupt::Supervisor(signal) => {
                send_signal(supervisor, signal)?;
                "unknown"
            }
            #[cfg(target_os = "linux")]
            WorkerInterrupt::Group => {
                // A terminal sends SIGINT to the foreground group. hodd starts the worker
                // in its own group, so the supervisor still has to stop and reap it.
                // SAFETY: getpgid only queries the named process.
                let worker_group = unsafe { libc::getpgid(worker) };
                anyhow::ensure!(worker_group == worker, "worker has no isolated group");
                send_signal(-supervisor, libc::SIGINT)?;
                "unknown"
            }
            #[cfg(target_os = "linux")]
            WorkerInterrupt::HardStop => {
                send_signal(supervisor, libc::SIGSTOP)?;
                wait_for_interrupt_test("supervisor group stop", || {
                    let mut status = 0;
                    // SAFETY: status is writable and the named child belongs to this test.
                    let waited = unsafe {
                        libc::waitpid(supervisor, &mut status, libc::WUNTRACED | libc::WNOHANG)
                    };
                    if waited < 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                    Ok((waited == supervisor && libc::WIFSTOPPED(status)).then_some(()))
                })?;
                // Queue two distinct signals before resuming. Identical standard signals
                // could coalesce, and sending into a running supervisor races its cleanup.
                send_signal(supervisor, libc::SIGINT)?;
                send_signal(supervisor, libc::SIGTERM)?;
                send_signal(supervisor, libc::SIGCONT)?;
                "started"
            }
        };

        let status = wait_for_interrupt_test("supervisor exit", || Ok(child.try_wait()?))?;
        anyhow::ensure!(
            status.code() == Some(130),
            "expected exit 130, got {status}: {}",
            fs::read_to_string(&log)?
        );
        wait_for_interrupt_test("worker exit", || {
            Ok((!process_is_live(worker)?).then_some(()))
        })?;
        worker_pid = None;
        if terminal_state == "unknown" {
            let status = e.status()?;
            assert_eq!(status["exit_code"], 130);
            assert_eq!(status["commit"], "unknown");
            assert_eq!(status["cleanup"], "ok");
        } else {
            assert!(!e.path("state/status.json").exists());
        }
        assert_eq!(
            e.journal()?.last().context("empty journal")?["state"],
            terminal_state
        );
        Ok(())
    })();
    if result.is_err() {
        _ = child.kill();
        _ = child.wait();
        // The test can fail specifically because the hanging worker survived.
        if let Some(worker) = worker_pid
            && process_is_live(worker).unwrap_or(false)
        {
            _ = send_signal(worker, libc::SIGKILL);
        }
    }
    result
}

#[cfg(all(unix, feature = "test-seams"))]
fn send_signal(target: libc::pid_t, signal: libc::c_int) -> Result<()> {
    // SAFETY: target is a child PID or the negative ID of its isolated process group.
    if unsafe { libc::kill(target, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()).with_context(|| format!("signal {signal} to {target}"))
    }
}

#[cfg(all(unix, feature = "test-seams"))]
fn wait_for_interrupt_test<T>(
    what: &str,
    mut poll: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    use std::time::{Duration, Instant};

    let started = Instant::now();
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        anyhow::ensure!(
            started.elapsed() < Duration::from_secs(10),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn root_alias_is_rejected_at_run_time() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    #[cfg(unix)]
    std::os::unix::fs::symlink(e.path("data"), e.path("alias"))?;
    // A junction exercises the same on-disk identity check without requiring the
    // Windows symlink privilege or Developer Mode.
    #[cfg(windows)]
    {
        let out = Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(e.path("alias"))
            .arg(e.path("data"))
            .output()?;
        assert!(
            out.status.success(),
            "mklink failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let data = config_path(&e.path("data"));
    let alias = config_path(&e.path("alias/sub"));
    let text = fs::read_to_string(e.config())?.replace(
        &format!("paths = [{data}]"),
        &format!("paths = [{data}, {alias}]"),
    );
    fs::write(e.config(), text)?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 1, "{err}");
    assert!(
        e.status()?["errors"]
            .to_string()
            .contains("overlap on disk")
    );
    Ok(())
}

#[test]
fn worker_inherits_verbosity() -> Result<()> {
    let e = Env::initialized()?;
    // The worker gets the level through the job. Its lines carry its own PID, so the level of
    // each says what the worker logs, whatever the message.
    for (args, debug, trace) in [
        (&["backup"][..], false, false),
        (&["-v", "backup"], true, false),
        (&["-vv", "backup"], true, true),
    ] {
        let child = hodd_command()
            .args(args)
            .arg("--config")
            .arg(e.config())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let supervisor = child.id().to_string();
        let out = child.wait_with_output()?;
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        let worker_logs = |level: &str| {
            log.lines()
                .filter_map(|line| line.split_once("hodd[")?.1.split_once("] "))
                .any(|(pid, rest)| pid != supervisor && rest.starts_with(level))
        };
        assert_eq!(worker_logs("debug: "), debug, "{args:?}: {log}");
        assert_eq!(worker_logs("trace: "), trace, "{args:?}: {log}");
    }
    Ok(())
}

#[test]
fn check_config_lists_matches() -> Result<()> {
    let e = Env::new()?;
    let out = hodd_command()
        .args(["check-config", "--config"])
        .arg(e.config())
        .args([
            "--test-path",
            r"C:\Users\x\Mail.pst",
            "--test-path",
            r"C:\a.txt",
        ])
        .output()?;
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(r"C:\Users\x\Mail.pst: excluded by **/*.pst"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.split_whitespace().eq(["version", "1"])),
        "{text}"
    );
    assert!(text.contains(r"C:\a.txt: included"), "{text}");
    Ok(())
}
