//! Exercise the offline maintenance command against the pinned stock restic release.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use hodd_repo::FileType;
use hodd_test_fixture::{
    TestDir,
    interop::{self, Restic},
};
use serde_json::Value;

const MAINTENANCE_TAG: &str = "hodd";

fn maintain(repo: &Path, password: &Path, options: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_hodd"))
        .args(["maintenance", "--restic"])
        .arg(interop::restic()?)
        .arg("--repository")
        .arg(repo)
        .arg("--password-file")
        .arg(password)
        .args([
            "--keep-last",
            "1",
            "--keep-daily",
            "0",
            "--keep-weekly",
            "0",
            "--keep-monthly",
            "0",
        ])
        .args(options)
        .output()?)
}

fn require_success(output: Output) -> Result<String> {
    let stdout = String::from_utf8(output.stdout)?;
    ensure!(
        output.status.success(),
        "maintenance exited with {}\nstdout: {stdout}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(stdout)
}

fn snapshot_ids(restic: &Restic) -> Result<Vec<String>> {
    let snapshots: Vec<Value> =
        serde_json::from_slice(&restic.run(&["snapshots", "--json"])?.stdout)?;
    let mut ids = snapshots
        .iter()
        .map(|snapshot| {
            snapshot["id"]
                .as_str()
                .map(str::to_owned)
                .context("snapshot ID")
        })
        .collect::<Result<Vec<_>>>()?;
    ids.sort_unstable();
    Ok(ids)
}

/// A stock restic repository with five snapshots of `file`. The tests that use it are apart
/// so they run side by side: together they come close to the limit for one test.
struct Fixture {
    dir: TestDir,
    repo: PathBuf,
    password: PathBuf,
    file: PathBuf,
    restic: Restic,
    /// Every snapshot ID, sorted.
    all: Vec<String>,
}

fn five_snapshots() -> Result<Fixture> {
    let dir = TestDir::new()?;
    let repo = dir.path().join("repo");
    let password = dir.path().join("password");
    let source = dir.path().join("source");
    fs::write(&password, "maintenance-test-password\n")?;
    fs::create_dir(&source)?;
    let file = source.join("file.txt");
    let restic = Restic::new(&repo, &password)?;
    restic.run(&["init"])?;

    for (time, tag, host, contents) in [
        (
            "2025-11-01 00:00:00",
            MAINTENANCE_TAG,
            "primary",
            Some("old backup"),
        ),
        (
            "2026-01-02 00:00:00",
            MAINTENANCE_TAG,
            "primary",
            Some("new backup"),
        ),
        ("2026-01-03 00:00:00", MAINTENANCE_TAG, "primary", None),
        (
            "2026-01-03 00:00:00",
            "manual",
            "primary",
            Some("manual backup"),
        ),
        (
            "2026-01-01 00:00:00",
            MAINTENANCE_TAG,
            "secondary",
            Some("secondary backup"),
        ),
    ] {
        if let Some(contents) = contents {
            fs::write(&file, contents)?;
        } else {
            fs::remove_file(&file)?;
        }
        restic.run(&[
            "backup",
            "--host",
            host,
            "--time",
            time,
            "--tag",
            tag,
            source.to_str().context("UTF-8 source path")?,
        ])?;
    }
    let all = snapshot_ids(&restic)?;
    assert_eq!(all.len(), 5);
    Ok(Fixture {
        dir,
        repo,
        password,
        file,
        restic,
        all,
    })
}

#[test]
fn maintenance_reports_retention_without_applying_it() -> Result<()> {
    let Fixture {
        dir: _dir,
        repo,
        password,
        restic,
        all,
        ..
    } = five_snapshots()?;
    let count_only = restic.run(&[
        "forget",
        "--dry-run",
        "--tag",
        MAINTENANCE_TAG,
        "--keep-last",
        "1",
    ])?;
    let count_only = String::from_utf8(count_only.stdout)?;
    assert!(count_only.contains("remove 2 snapshots"), "{count_only}");

    let report = require_success(maintain(&repo, &password, &[])?)?;
    assert!(report.contains("all snapshots within 30d"), "{report}");
    assert!(report.contains("remove 1 snapshots"), "{report}");
    let report = require_success(maintain(&repo, &password, &["--keep-within", "3m7d"])?)?;
    assert!(report.contains("all snapshots within 3m7d"), "{report}");
    assert!(!report.contains("remove "), "{report}");
    assert_eq!(snapshot_ids(&restic)?, all);
    Ok(())
}

#[test]
fn maintenance_stops_at_a_missing_pack() -> Result<()> {
    let Fixture {
        dir,
        repo,
        password,
        restic,
        all,
        ..
    } = five_snapshots()?;
    let mut pack = None;
    for shard in fs::read_dir(repo.join(FileType::Pack.dirname()))? {
        if let Some(entry) = fs::read_dir(shard?.path())?.next() {
            pack = Some(entry?.path());
            break;
        }
    }
    let pack = pack.context("pack")?;
    let parked = dir.path().join("parked-pack");
    fs::rename(&pack, &parked)?;
    let failure = maintain(&repo, &password, &["--apply"])?;
    assert!(!failure.status.success());
    let stderr = String::from_utf8(failure.stderr)?;
    assert!(
        stderr.contains("pre-maintenance integrity check"),
        "{stderr}"
    );
    assert_eq!(snapshot_ids(&restic)?, all);
    // With the pack back, the same repository passes.
    fs::rename(&parked, &pack)?;
    let _ = require_success(maintain(&repo, &password, &["--apply"])?)?;
    Ok(())
}

#[test]
fn maintenance_applies_retention_and_stock_restic_restores() -> Result<()> {
    let Fixture {
        dir,
        repo,
        password,
        file,
        restic,
        ..
    } = five_snapshots()?;
    require_success(maintain(&repo, &password, &["--apply", "--read-data"])?)?;
    let snapshots: Vec<Value> =
        serde_json::from_slice(&restic.run(&["snapshots", "--json"])?.stdout)?;
    assert_eq!(snapshots.len(), 4);
    assert!(
        snapshots
            .iter()
            .any(|snapshot| snapshot["tags"][0] == "manual")
    );
    assert!(
        snapshots
            .iter()
            .any(|snapshot| snapshot["hostname"] == "secondary")
    );
    let recent = snapshots
        .iter()
        .find(|snapshot| {
            snapshot["hostname"] == "primary"
                && snapshot["tags"][0] == MAINTENANCE_TAG
                && snapshot["time"]
                    .as_str()
                    .is_some_and(|time| time.starts_with("2026-01-02"))
        })
        .context("genuine recent snapshot retained alongside the newer empty snapshot")?;
    let target = dir.path().join("restore");
    restic.run(&[
        "restore",
        recent["id"].as_str().context("snapshot ID")?,
        "--target",
        target.to_str().context("UTF-8 restore target")?,
    ])?;
    let absolute_file = file.canonicalize()?;
    let restored = target.join(absolute_file.strip_prefix("/")?);
    assert_eq!(fs::read_to_string(restored)?, "new backup");
    Ok(())
}

#[test]
fn maintenance_rejects_invalid_keep_within() -> Result<()> {
    let dir = TestDir::new()?;
    let password = dir.path().join("password");
    for invalid in [
        "",
        "0d",
        "-1d",
        "1d-1h",
        "30",
        "1w",
        "1d2d",
        "1d0h",
        "65536h",
        "2147483647d",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .args(["maintenance", "--repository"])
            .arg(dir.path())
            .arg("--password-file")
            .arg(&password)
            .arg(format!("--keep-within={invalid}"))
            .arg("--apply")
            .output()?;
        assert_eq!(output.status.code(), Some(2), "accepted {invalid:?}");
        assert!(String::from_utf8(output.stderr)?.contains("--keep-within"));
    }
    Ok(())
}

#[test]
fn maintenance_rejects_a_concurrent_run_and_zero_keep_last() -> Result<()> {
    let dir = TestDir::new()?;
    let password = dir.path().join("password");
    fs::write(&password, "unused")?;
    let repo = fs::File::open(dir.path())?;
    repo.try_lock()?;
    let busy = maintain(dir.path(), &password, &["--apply"])?;
    assert!(!busy.status.success());
    assert!(String::from_utf8(busy.stderr)?.contains("lock repository directory"));
    let invalid = Command::new(env!("CARGO_BIN_EXE_hodd"))
        .args(["maintenance", "--repository"])
        .arg(dir.path())
        .arg("--password-file")
        .arg(password)
        .args(["--keep-last", "0", "--apply"])
        .output()?;
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8(invalid.stderr)?.contains("--keep-last"));
    Ok(())
}
