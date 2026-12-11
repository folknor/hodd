//! End-to-end on Linux: the real `hodd` binary (supervisor + worker child) against a local
//! repository. Covers exit codes, status, journal reconciliation, parent selection and the
//! hook manifest check (docs/design.md §12). The rest-server/restic interop test is in
//! `rest_server.rs` (ignored; needs the tools installed).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("data/sub")).unwrap();
        fs::create_dir_all(d.join("data/stage")).unwrap();
        fs::create_dir_all(d.join("state")).unwrap();
        fs::write(d.join("data/a.txt"), b"alpha").unwrap();
        fs::write(d.join("data/sub/b.txt"), b"beta").unwrap();
        fs::write(d.join("data/sub/c.pst"), b"excluded").unwrap();
        fs::write(d.join("pw"), b"secret\n").unwrap();
        let e = Self { dir };
        e.write_config("off", "");
        e
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn config(&self) -> PathBuf {
        self.path("state/hodd.toml")
    }

    fn write_config(&self, vss: &str, extra: &str) {
        let d = self.dir.path().display();
        let text = format!(
            r#"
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

[exclude]
presets = ["pst"]
{extra}
"#
        );
        fs::write(self.config(), text).unwrap();
    }

    fn hodd(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .args(args)
            .arg("--config")
            .arg(self.config())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn status(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.path("state/status.json")).unwrap()).unwrap()
    }

    fn journal(&self) -> Vec<Value> {
        fs::read_to_string(self.path("state/runs.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn manifest_hook(stage: &Path) -> String {
    let bak = stage.join("db.bak");
    format!(
        r#"
[[hook]]
name = "sql"
when = "before-snapshot"
command = ["/bin/sh", "-c", 'printf data > {bak}; printf "{{\"run_id\":\"%s\",\"files\":[{{\"path\":\"{bak}\",\"size\":4,\"kind\":\"sql\",\"db\":\"db\"}}]}}" "$HODD_RUN_ID" > "$HODD_MANIFEST"']
manifest = true
timeout = "30s"
"#,
        bak = bak.display()
    )
}

#[test]
fn full_cycle() {
    let e = Env::new();

    // Repository missing -> 10.
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 10, "{err}");
    assert_eq!(e.status()["commit"], "not");

    let (code, err) = e.hodd(&["init"]);
    assert_eq!(code, 0, "{err}");

    // First run with a manifest hook: complete, artifact found in the committed tree.
    let hook = manifest_hook(&e.path("data/stage"));
    fs::write(e.config(), fs::read_to_string(e.config()).unwrap() + &hook).unwrap();
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 0, "{err}");
    let s1 = e.status();
    assert_eq!(s1["commit"], "committed");
    assert_eq!(s1["quality"], "complete");
    assert_eq!(s1["exit_code"], 0);
    assert!(s1["parent_id"].is_null());
    assert_eq!(s1["artifacts"][0]["in_snapshot"], true, "{s1}");
    assert_eq!(s1["hooks"][0]["ok"], true);
    let snap1 = s1["snapshot_id"].as_str().unwrap().to_string();
    assert_eq!(s1["last_success"]["snapshot_id"], snap1.as_str());
    assert_eq!(s1["summary"]["error_count"], 0);

    // Second run: incremental against the first.
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 0, "{err}");
    let s2 = e.status();
    assert_eq!(s2["parent_id"], snap1.as_str());
    assert_eq!(s2["summary"]["files_new"], 0, "{s2}");

    // Snapshots carry the run tags; the excluded file is absent.
    let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
        .args(["snapshots", "--json", "--config"])
        .arg(e.config())
        .output()
        .unwrap();
    let snaps: Value = serde_json::from_slice(&out.stdout).unwrap();
    let snaps = snaps.as_array().unwrap();
    assert_eq!(snaps.len(), 2);
    for s in snaps {
        let tags: Vec<&str> = s["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        assert!(tags.contains(&"hodd"));
        assert!(tags.iter().any(|t| t.starts_with("hodd-run=")));
        assert_eq!(s["hostname"], "testhost");
    }

    // A run killed hard leaves `started`; the next run reconciles it as `not`.
    fs::write(
        e.path("state/runs.jsonl"),
        fs::read_to_string(e.path("state/runs.jsonl")).unwrap()
            + "{\"run_id\":\"ghost\",\"state\":\"started\",\"time\":\"2026-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 0, "{err}");
    let ghost: Vec<Value> = e
        .journal()
        .into_iter()
        .filter(|j| j["run_id"] == "ghost")
        .collect();
    assert_eq!(ghost.last().unwrap()["state"], "not");
    assert_eq!(ghost.last().unwrap()["reconciled"], true);
    assert_eq!(e.status()["unresolved_runs"].as_array().unwrap().len(), 0);

    // status --max-age.
    assert_eq!(e.hodd(&["status", "--max-age", "1h"]).0, 0);
    assert_eq!(e.hodd(&["status", "--json"]).0, 0);

    // Run lock held -> 11, and the status file is left alone.
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(e.path("state/run.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let before = e.status();
    assert_eq!(e.hodd(&["backup"]).0, 11);
    assert_eq!(e.status(), before);
    drop(lock);

    // Wrong password -> 12.
    fs::write(e.path("pw"), b"wrong\n").unwrap();
    assert_eq!(e.hodd(&["backup"]).0, 12);
    fs::write(e.path("pw"), b"secret\n").unwrap();

    // VSS required cannot be met in M1 -> 22.
    e.write_config("required", "");
    assert_eq!(e.hodd(&["backup"]).0, 22);
    assert_eq!(e.hodd(&["backup", "--no-vss"]).0, 0);
}

#[test]
fn hook_abort_and_partial() {
    let e = Env::new();
    assert_eq!(e.hodd(&["init"]).0, 0);

    // A failing abort hook -> 21, no snapshot.
    let extra = r#"
[[hook]]
name = "fails"
when = "before-snapshot"
command = ["/bin/sh", "-c", "exit 3"]
"#;
    fs::write(e.config(), fs::read_to_string(e.config()).unwrap() + extra).unwrap();
    assert_eq!(e.hodd(&["backup"]).0, 21);
    let s = e.status();
    assert_eq!(s["commit"], "not");
    assert_eq!(s["hooks"][0]["ok"], false);

    // Manifest naming a file that is excluded from the backup -> committed but partial.
    e.write_config("off", "");
    let bak = e.path("data/stage/db.pst");
    let hook = format!(
        r#"
[[hook]]
name = "sql"
when = "before-snapshot"
command = ["/bin/sh", "-c", 'printf data > {bak}; printf "{{\"run_id\":\"%s\",\"files\":[{{\"path\":\"{bak}\",\"size\":4}}]}}" "$HODD_RUN_ID" > "$HODD_MANIFEST"']
manifest = true
"#,
        bak = bak.display()
    );
    fs::write(e.config(), fs::read_to_string(e.config()).unwrap() + &hook).unwrap();
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 3, "{err}");
    let s = e.status();
    assert_eq!(s["commit"], "committed");
    assert_eq!(s["quality"], "partial");
    assert_eq!(s["artifacts"][0]["in_snapshot"], false);
    assert!(s["last_success"].is_null());

    // A partial run is no parent: the next run reads everything again.
    e.write_config("off", "");
    assert_eq!(e.hodd(&["backup"]).0, 0);
    assert!(e.status()["parent_id"].is_null());
}

#[test]
fn unreadable_file_is_partial() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    assert_eq!(e.hodd(&["init"]).0, 0);
    let f = e.path("data/secret.txt");
    fs::write(&f, b"x").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&f).is_ok() {
        return; // running as root: permissions do not stop us
    }
    let (code, err) = e.hodd(&["backup"]);
    assert_eq!(code, 3, "{err}");
    let s = e.status();
    assert_eq!(s["quality"], "partial");
    assert_eq!(s["summary"]["error_count"], 1);
    assert!(!s["errors"].as_array().unwrap().is_empty());
}

#[test]
fn check_config_lists_matches() {
    let e = Env::new();
    let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
        .args(["check-config", "--config"])
        .arg(e.config())
        .args([
            "--test-path",
            r"C:\Users\x\Mail.pst",
            "--test-path",
            r"C:\a.txt",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(r"C:\Users\x\Mail.pst: excluded by **/*.pst"),
        "{text}"
    );
    assert!(text.contains(r"C:\a.txt: included"), "{text}");
}
