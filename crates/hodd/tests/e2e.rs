//! End-to-end on Linux: the real `hodd` binary (supervisor + worker child) against a local
//! repository. Covers exit codes, status, journal reconciliation, parent selection and the
//! hook manifest check. The rest-server/restic interop test is in
//! `rest_server.rs`. Cases that need a test seam (fake VSS, a hanging worker) run the
//! `hodd-test` driver, built with the `test-seams` feature; the seam variable names are
//! spelled here independently of the binary, as wire assertions.
#![cfg(unix)]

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
        self.dir.path().join(p)
    }

    fn config(&self) -> PathBuf {
        self.path("state/hodd.toml")
    }

    fn write_config(&self, vss: &str, extra: &str) -> Result<()> {
        self.write_config_backup(vss, "", extra)
    }

    /// `backup_extra` goes into `[backup]`, `extra` after `[exclude]`.
    fn write_config_backup(&self, vss: &str, backup_extra: &str, extra: &str) -> Result<()> {
        let d = self.dir.path().display();
        let text = format!(
            r#"
version = 1

[repository]
url = "{d}/repo"
password-file = "{d}/pw"
password-format = "plain"
host = "testhost"

[backup]
paths = ["{d}/data"]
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

fn manifest_hook(bak: &Path) -> String {
    format!(
        r#"
[[hook]]
name = "sql"
when = "before-snapshot"
command = ["/bin/sh", "-c", 'printf data > {bak}; printf "{{\"run_id\":\"%s\",\"files\":[{{\"path\":\"{bak}\",\"size\":4}}]}}" "$HODD_RUN_ID" > "$HODD_MANIFEST"']
manifest = true
timeout = "30s"
"#,
        bak = bak.display()
    )
}

fn record_result_hook(result: &Path) -> String {
    format!(
        r#"
[[hook]]
name = "cleanup"
when = "always-after"
command = ["/bin/sh", "-c", 'printf %s "$HODD_RESULT" > "{result}"']
"#,
        result = result.display(),
    )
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
        r#"
[[hook]]
name = "stop"
when = "before-snapshot"
command = ["/bin/false"]
on-failure = "abort"
"#,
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
    e.write_config("off", &manifest_hook(&artifact))?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 0, "{err}");
    let s1 = e.status()?;
    assert_eq!(s1["commit"], "committed");
    assert_eq!(s1["quality"], "complete");
    assert_eq!(s1["exit_code"], 0);
    assert!(s1["parent_id"].is_null());
    assert_eq!(
        s1["artifacts"][0]["path"],
        artifact.to_str().context("artifact path")?
    );
    assert_eq!(s1["artifacts"][0]["in_snapshot"], true, "{s1}");
    assert_eq!(s1["hooks"][0]["ok"], true);
    let snap1 = s1["snapshot_id"].as_str().context("expected a string")?;
    assert_eq!(s1["last_success"]["snapshot_id"], snap1);
    assert_eq!(s1["summary"]["error_count"], 0);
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

#[test]
fn status_reports_a_fresh_complete_backup() -> Result<()> {
    let e = Env::with_complete_backup()?;
    assert_eq!(e.hodd(&["status", "--max-age", "1h"])?.0, 0);
    assert_eq!(e.hodd(&["status", "--json"])?.0, 0);
    Ok(())
}

#[test]
fn held_run_lock_preserves_status() -> Result<()> {
    let e = Env::with_complete_backup()?;
    let started = e.path("lock-holder-started");
    let release = e.path("lock-holder-release");
    e.write_config(
        "off",
        &format!(
            r#"
[[hook]]
name = "hold"
when = "before-snapshot"
timeout = "60s"
command = ["/bin/sh", "-c", 'touch "{started}"; while [ ! -e "{release}" ]; do sleep 0.05; done']
"#,
            started = started.display(),
            release = release.display(),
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
    // A full day's allowance reaches the daily window at any UTC start time.
    let config = fs::read_to_string(e.config())?.replace(
        r#"max-runtime = "10m""#,
        "max-runtime = \"24h\"\nno-start-after = \"04:00-07:00\"",
    );
    fs::write(e.config(), config)?;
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
    Ok(())
}

#[test]
fn wrong_repository_password_is_refused() -> Result<()> {
    let e = Env::initialized()?;
    fs::write(e.path("pw"), b"wrong\n")?;
    assert_eq!(e.hodd(&["backup"])?.0, 12);
    Ok(())
}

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
    let extra = r#"
[[hook]]
name = "fails"
when = "before-snapshot"
command = ["/bin/sh", "-c", "exit 3"]
"#;
    let cleanup = e.path("cleanup-result");
    e.write_config("off", &(extra.to_owned() + &record_result_hook(&cleanup)))?;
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
command = ["/bin/sh", "-c", 'touch "{success}"']
"#,
        success = success.display(),
    );
    e.write_config(
        "off",
        &(manifest_hook(&bak) + &hook + &record_result_hook(&cleanup)),
    )?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["quality"], "partial");
    assert_eq!(
        s["artifacts"][0]["path"],
        bak.to_str().context("artifact path")?
    );
    assert_eq!(s["artifacts"][0]["in_snapshot"], false);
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

fn require_unreadable(path: &Path) -> Result<()> {
    match fs::File::open(path) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(err) => Err(err).with_context(|| format!("opening {}", path.display())),
        Ok(_) => anyhow::bail!(
            "mode-000 file {} is readable; this test requires an unprivileged user",
            path.display()
        ),
    }
}

#[test]
fn unreadable_file_is_partial() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::initialized()?;
    let f = e.path("data/secret.txt");
    fs::write(&f, b"x")?;
    fs::set_permissions(&f, fs::Permissions::from_mode(0o000))?;
    require_unreadable(&f)?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let s = e.status()?;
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
    use std::os::unix::fs::PermissionsExt;

    let e = Env::initialized()?;
    for i in 0..22 {
        let file = e.path(&format!("data/unreadable-{i}.txt"));
        fs::write(&file, b"x")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000))?;
        require_unreadable(&file)?;
    }

    let hook = manifest_hook(&e.path("data/stage/db.pst"));
    fs::write(e.config(), fs::read_to_string(e.config())? + &hook)?;
    let (code, err) = e.hodd(&["backup"])?;
    assert_eq!(code, 3, "{err}");
    let s = e.status()?;
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["quality"], "partial");
    assert_eq!(s["summary"]["error_count"], 22);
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
    let repo = e.path("repo").display().to_string();
    fs::write(e.config(), config.replace(&repo, &format!("{repo}2")))?;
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
            .any(|error| error.contains("cannot write the run journal")),
        "{status}"
    );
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
    let hook = r#"
[[hook]]
name = "slow"
when = "before-snapshot"
command = ["/bin/sleep", "30"]
timeout = "30s"
on-failure = "warn"
"#;
    e.write_config(
        "required",
        &(hook.to_owned() + &record_result_hook(&result)),
    )?;
    // Leave startup time for repository open and a full second for reporting and cleanup.
    let cfg = fs::read_to_string(e.config())?
        .replace("max-runtime = \"10m\"", "max-runtime = \"5s\"")
        .replace("cleanup-budget = \"1m\"", "cleanup-budget = \"1s\"");
    fs::write(e.config(), cfg)?;

    let (code, log) = e.hodd_env(
        &["backup"],
        &[
            ("HODD_FAKE_VSS", Path::new("ok")),
            ("HODD_FAKE_VSS_LOG", &e.path("vss.log")),
        ],
    )?;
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

/// With the Linux fake VSS provider: `complete` only after commit, `abort` otherwise,
/// required/preferred. The fake's worker reads live files.
#[cfg(feature = "test-seams")]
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
        "[[hook]]\nname = \"f\"\nwhen = \"before-snapshot\"\ncommand = [\"/bin/sh\", \"-c\", \"exit 1\"]\n",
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

#[cfg(feature = "test-seams")]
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
    assert_eq!(e.vss_log(), vec!["create", "abort"]);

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
    assert_eq!(e.vss_log(), vec!["create", "abort"]);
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
    let (code, out) = e.run(hodd_command(), &["vss-test"], &seams)?;
    assert_eq!(code, 22, "{out}");
    assert!(out.contains("VSS is only available on Windows"), "{out}");
    assert_eq!(e.hodd(&["init"])?.0, 0);
    e.write_config("required", "")?;
    let (code, out) = e.run(hodd_command(), &["backup"], &seams)?;
    assert_eq!(code, 22, "{out}");
    assert_eq!(e.status()?["commit"], "not");
    e.write_config("off", "")?;
    let (code, out) = e.run(hodd_command(), &["backup"], &seams)?;
    assert_eq!(code, 0, "{out}");
    assert_eq!(e.status()?["commit"], "committed");
    Ok(())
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

/// SIGINT while an always-after hook runs: the hook is not stopped, and the settled
/// exit and `HODD_RESULT` are kept.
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
    let child = hodd_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    wait_for_file(&started, "the cleanup hook's start marker");
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    assert!(k.success());
    // Give the supervisor time to observe the signal before the hook may finish.
    std::thread::sleep(std::time::Duration::from_millis(300));
    fs::write(&release, b"")?;
    let out = child.wait_with_output()?;
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&done)?, "ok");
    let s = e.status()?;
    assert_eq!(s["hooks"][0]["ok"], true);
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

#[cfg(target_os = "linux")]
#[cfg(feature = "test-seams")]
#[test]
fn stalled_worker_stdin_is_supervised() -> Result<()> {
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

    for interrupt in [false, true] {
        let marker = e.path("before-read");
        let log = e.path("vss.log");
        if interrupt {
            fs::remove_file(&marker)?;
            fs::remove_file(&log)?;
        }
        let mut cmd = driver_command();
        cmd.args(["backup", "--config"])
            .arg(e.config())
            .env("HODD_FAKE_VSS", "ok")
            .env("HODD_FAKE_VSS_LOG", &log)
            .env("HODD_FAKE_WORKER_HANG", "before-read")
            .env("HODD_FAKE_WORKER_MARKER", &marker)
            .stderr(Stdio::piped());
        deny_pidfd_open(&mut cmd);
        let mut child = cmd.spawn()?;
        let start = Instant::now();
        let mut signaled = false;
        while child.try_wait()?.is_none() {
            if interrupt && !signaled && marker.exists() {
                // Give the parent time to attempt the oversized write.
                std::thread::sleep(Duration::from_millis(100));
                signaled = Command::new("kill")
                    .args(["-INT", &child.id().to_string()])
                    .status()?
                    .success();
            }
            if start.elapsed() >= Duration::from_secs(15) {
                child.kill()?;
                child.wait()?;
                anyhow::bail!("supervisor stalled handing off the worker job");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            marker.exists(),
            "worker never reached stdin handoff: {stderr}"
        );
        assert_eq!(signaled, interrupt);
        assert_eq!(
            out.status.code(),
            Some(if interrupt { 130 } else { 20 }),
            "{stderr}"
        );
        let status = e.status()?;
        assert_eq!(status["commit"], "not", "{status}");
        assert_eq!(status["cleanup"], "ok", "{status}");
        assert_eq!(status["vss_release"], "aborted", "{status}");
        assert_eq!(e.vss_log(), vec!["create", "abort"]);
    }
    Ok(())
}

/// A worker stopped on the soft deadline is reaped, the set released
/// (abort), exit 20; `commit` is `not` only when the whole output shows it never started.
#[cfg(feature = "test-seams")]
#[test]
fn worker_deadline_stop() -> Result<()> {
    let e = Env::initialized()?;
    e.write_config("required", "")?;
    let cfg = fs::read_to_string(e.config())?
        .replace("max-runtime = \"10m\"", "max-runtime = \"6s\"")
        .replace("cleanup-budget = \"1m\"", "cleanup-budget = \"1s\"");
    fs::write(e.config(), cfg)?;
    let log = e.path("vss.log");
    for (point, commit) in [("before-started", "not"), ("after-started", "unknown")] {
        _ = fs::remove_file(&log);
        let marker = e.path(point);
        let (code, err) = e.hodd_env(
            &["backup"],
            &[
                ("HODD_FAKE_VSS", Path::new("ok")),
                ("HODD_FAKE_VSS_LOG", &log),
                ("HODD_FAKE_WORKER_HANG", Path::new(point)),
                ("HODD_FAKE_WORKER_MARKER", &marker),
            ],
        )?;
        assert_eq!(code, 20, "{point}: {err}");
        assert!(
            marker.exists(),
            "{point}: the worker never reached it: {err}"
        );
        let s = e.status()?;
        assert_eq!(s["commit"], commit, "{point}: {s}");
        assert_eq!(s["vss_release"], "aborted", "{point}: {s}");
        assert_eq!(s["cleanup"], "ok", "{point}: {s}");
        assert_eq!(e.vss_log(), vec!["create", "abort"], "{point}");
        assert_eq!(
            e.journal()?.last().context("empty list")?["state"],
            commit,
            "{point}"
        );
    }
    Ok(())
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
command = ["/bin/sh", "-c", 'touch {}']
timeout = "30s"
"#,
            marker.display()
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

/// SIGINT to the supervisor while the worker walks: killed, reaped, exit 130, `unknown`.
#[cfg(feature = "test-seams")]
#[test]
fn interrupt_during_worker() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    e.write_config("off", "")?;
    let marker = e.path("worker-hang");
    let child = driver_command()
        .args(["backup", "--config"])
        .arg(e.config())
        .env("HODD_FAKE_WORKER_HANG", "after-started")
        .env("HODD_FAKE_WORKER_MARKER", &marker)
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let t = std::time::Instant::now();
    while !marker.exists() {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(30),
            "worker never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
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
    let s = e.status()?;
    assert_eq!(s["commit"], "unknown", "{s}");
    assert_eq!(s["cleanup"], "ok", "{s}");
    assert_eq!(
        e.journal()?.last().context("empty list")?["state"],
        "unknown"
    );
    Ok(())
}

#[test]
fn root_alias_is_rejected_at_run_time() -> Result<()> {
    let e = Env::new()?;
    assert_eq!(e.hodd(&["init"])?.0, 0);
    std::os::unix::fs::symlink(e.path("data"), e.path("alias"))?;
    let text = fs::read_to_string(e.config())?.replace(
        &format!("paths = [\"{}\"]", e.path("data").display()),
        &format!(
            "paths = [\"{}\", \"{}\"]",
            e.path("data").display(),
            e.path("alias/sub").display()
        ),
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
    let (code, log) = e.hodd(&["-vv", "backup"])?;
    assert_eq!(code, 0, "{log}");
    // The worker gets the level through the job. Assert the source and level
    // of its diagnostic without pinning the message.
    let worker_debug = |log: &str| {
        log.lines().any(|line| {
            line.split_once("] ")
                .is_some_and(|(_, message)| message.starts_with("debug: worker:"))
        })
    };
    assert!(worker_debug(&log), "{log}");
    let (code, log) = e.hodd(&["backup"])?;
    assert_eq!(code, 0, "{log}");
    assert!(!worker_debug(&log), "{log}");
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
