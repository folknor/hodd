//! The state an older hodd left on a server must keep working after its executable is
//! replaced: the config, `status.json`, the journal, the repository and the snapshot lineage.
//!
//! Each directory under `fixtures/` named after a commit was written by a hodd built from it.
//! Its README says how. Never regenerate one with a newer build: that would test nothing.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use hodd_test_fixture::{TestDir, interop::Restic};
use serde_json::Value;

/// Where the state lay on the server that wrote it.
const HOME: &str = "/srv/hodd";
/// The last backup of the config that is still in use, and of its predecessor.
const ETC: &str = "3c0a113719291a1d8cef769a9d7d0bad412f17c3882d767658aa059ee238d6b1";
const DATA: &str = "927db3e599f17309162ac5ab61f79ce4cb7e18b8bca5e8d08dc82dd140cde6c6";
/// Killed after its snapshot was saved and before the journal said so.
const KILLED: &str = "f3f5881a-3df2-4204-b104-d7b158453bf4";
const KILLED_SNAPSHOT: &str = "91a20db5d2f84b69040e1d5b6ef902931c3ca3ae1bf84428fb5179a93dde80b2";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/b47c179")
        .join(name)
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        fs::write(to, fs::read(from)?)?;
    }
    Ok(())
}

struct Server(TestDir);

impl Server {
    /// A server with the old state, whose config differs from the old one in the paths alone.
    fn upgraded() -> Result<Self> {
        let server = Self(TestDir::new()?);
        copy(&fixture("repo"), &server.path("repo"))?;
        // Git keeps no empty directory.
        fs::create_dir_all(server.path("repo/locks"))?;
        fs::create_dir(server.path("state"))?;
        for name in ["runs.jsonl", "status.json"] {
            copy(&fixture(name), &server.path("state").join(name))?;
        }
        fs::write(server.path("password"), "secret\n")?;
        fs::write(server.config(), server.old_config()?)?;
        Ok(server)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn config(&self) -> PathBuf {
        self.path("hodd.toml")
    }

    fn old_config(&self) -> Result<String> {
        let home = self.0.path().to_str().context("fixture path")?;
        Ok(fs::read_to_string(fixture("hodd.toml"))?.replace(HOME, home))
    }

    /// Runs hodd, which must succeed, and returns its standard output.
    fn hodd(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .env_clear()
            .args(args)
            .arg("--config")
            .arg(self.config())
            .output()?;
        ensure!(
            output.status.success(),
            "hodd {args:?}: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn backup(&self) -> Result<Value> {
        _ = self.hodd(&["backup"])?;
        Ok(serde_json::from_slice(&fs::read(
            self.path("state/status.json"),
        )?)?)
    }

    fn snapshot(&self, id: &Value) -> Result<Value> {
        let snapshots: Vec<Value> = serde_json::from_str(&self.hodd(&["snapshots", "--json"])?)?;
        snapshots
            .into_iter()
            .find(|s| s["id"] == *id)
            .with_context(|| format!("no snapshot {id}"))
    }

    fn restic(&self) -> Result<Restic> {
        Ok(Restic::new(self.path("repo"), self.path("password"))?)
    }
}

/// Scripts read this output, so a field may be added but none may change or go.
#[test]
fn snapshots_json_still_says_what_the_old_build_said() -> Result<()> {
    let server = Server::upgraded()?;
    let old: Vec<Value> = serde_json::from_slice(&fs::read(fixture("snapshots.json"))?)?;
    let new: Vec<Value> = serde_json::from_str(&server.hodd(&["snapshots", "--json"])?)?;
    assert_eq!(new.len(), old.len());
    for (new, old) in new.iter().zip(&old) {
        let fields = old.as_object().context("snapshot object")?;
        assert!(fields.contains_key("original"));
        for (key, value) in fields.iter().filter(|(key, _)| *key != "summary") {
            assert_eq!(new.get(key), Some(value), "{key}");
        }
        for (key, value) in old["summary"].as_object().context("summary object")? {
            assert_eq!(new["summary"].get(key), Some(value), "summary {key}");
        }
    }
    Ok(())
}

#[test]
fn history_and_lineage_continue() -> Result<()> {
    let server = Server::upgraded()?;
    // Before any new backup.
    let shown: Value =
        serde_json::from_str(&server.hodd(&["status", "--json", "--max-age", "876000h"])?)?;
    assert_eq!(shown["last_success"]["snapshot_id"], ETC);
    // A report is printed in the current shape, whichever version it was read from.
    let current: Value = serde_json::from_str(include_str!("../src/status.golden.json"))?;
    assert_eq!(shown["version"], current["version"]);
    _ = server.hodd(&["check-config"])?;

    let first = server.backup()?;
    assert_eq!(first["parent_id"], ETC, "{first}");
    assert_eq!(first["quality"], "complete", "{first}");
    assert_eq!(first["repository_id"], shown["repository_id"], "{first}");
    assert_eq!(
        first["last_success"]["snapshot_id"], first["snapshot_id"],
        "{first}"
    );
    assert_eq!(first["unresolved_runs"], serde_json::json!([]), "{first}");

    let journal = fs::read_to_string(server.path("state/runs.jsonl"))?;
    let old = fs::read_to_string(fixture("runs.jsonl"))?;
    assert!(journal.starts_with(&old), "{journal}");
    let killed = journal[old.len()..]
        .lines()
        .map(serde_json::from_str::<Value>)
        .find(|e| e.as_ref().is_ok_and(|e| e["run_id"] == KILLED))
        .context("the killed run was not looked up")??;
    assert_eq!(killed["state"], "committed", "{killed}");
    assert_eq!(killed["quality"], "complete", "{killed}");
    assert_eq!(killed["snapshot_id"], KILLED_SNAPSHOT, "{killed}");

    let second = server.backup()?;
    assert_eq!(second["parent_id"], first["snapshot_id"], "{second}");
    Ok(())
}

/// The new build finds the content the old one stored, and stock restic and maintenance
/// accept a repository that both wrote.
#[test]
fn stored_data_is_reused_and_stays_restorable() -> Result<()> {
    let server = Server::upgraded()?;
    let restic = server.restic()?;
    let restore = |id: &str, name: &str| -> Result<PathBuf> {
        let target = server.path(name);
        let args = ["restore", id, "--target"].map(PathBuf::from);
        restic.run(&[&args[..], std::slice::from_ref(&target)].concat())?;
        Ok(target)
    };
    let data = restore(DATA, "old")?.join("srv/hodd/data");
    assert_eq!(fs::read(data.join("sub/c.txt"))?, b"gamma\n");
    assert!(fs::metadata(data.join("chunks"))?.len() > 2_000_000);

    let config = server.old_config()?.replace(
        r#"["/etc"]"#,
        &format!("[{:?}]", data.display().to_string()),
    );
    fs::write(server.config(), config)?;
    let status = server.backup()?;
    let id = status["snapshot_id"].as_str().context("snapshot id")?;
    let summary = &server.snapshot(&status["snapshot_id"])?["summary"];
    assert_eq!(summary["files_new"], 7, "{summary}");
    assert_eq!(summary["data_blobs"], 0, "{summary}");

    restic.run(&["check", "--read-data"])?;
    // Only the fixture's directory: the owners of those above can be unmapped in a user
    // namespace, and restic then fails to reproduce them.
    let again = restore(&format!("{id}:{}", data.display()), "new")?;
    for name in [
        "a.txt",
        "hard",
        "chunks",
        "link",
        "sub/nothing",
        "sub/c.txt",
    ] {
        assert_eq!(
            fs::read(data.join(name))?,
            fs::read(again.join(name))?,
            "{name}"
        );
    }
    for restored in [&data, &again] {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::read_link(restored.join("link"))?,
            Path::new("sub/b.txt")
        );
        let inode = |name: &str| fs::metadata(restored.join(name)).map(|m| m.ino());
        assert_eq!(inode("hard")?, inode("a.txt")?);
    }
    let maintenance = Command::new(env!("CARGO_BIN_EXE_hodd"))
        .env_clear()
        .arg("maintenance")
        .arg("--repository")
        .arg(server.path("repo"))
        .arg("--password-file")
        .arg(server.path("password"))
        .arg("--restic")
        .arg(hodd_test_fixture::interop::restic()?)
        .output()?;
    assert!(
        maintenance.status.success(),
        "{}",
        String::from_utf8_lossy(&maintenance.stderr)
    );
    Ok(())
}
