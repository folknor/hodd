//! Exercise the offline maintenance command against the pinned stock restic release.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use hodd_repo::backends::LocalBackend;
use hodd_repo::repofile::{Metadata, Node, NodeType};
use hodd_repo::{
    BackupDiagnostics, BackupOptions, Credentials, ErrorKind, FileType, IndexLengthMismatch,
    ReadSource, ReadSourceEntry, ReadSourceError, Repository, RepositoryOptions, RusticError,
    SnapshotOptions, SourceStage, TreeId,
};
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
        ])
        .args(
            (!options.contains(&"--keep-monthly"))
                .then_some(["--keep-monthly", "0"])
                .into_iter()
                .flatten(),
        )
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
    source: PathBuf,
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
        source,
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

    for (options, reason, count) in [
        (&[][..], ": within 30d", "would remove 1 snapshots"),
        (
            &["--keep-within", "3m7d"][..],
            ": within 3m7d",
            "would remove 0 snapshots",
        ),
    ] {
        let output = maintain(&repo, &password, options)?;
        let report = String::from_utf8(output.stderr.clone())?;
        let _ = require_success(output)?;
        assert!(report.contains(reason), "{report}");
        assert!(report.contains(count), "{report}");
    }
    assert_eq!(snapshot_ids(&restic)?, all);
    Ok(())
}

/// One directory, and an entry that cannot be read if the backup is to be partial.
struct Source {
    root: [PathBuf; 1],
    partial: bool,
}

impl ReadSource for Source {
    type Open = std::io::Empty;
    type Iter = std::vec::IntoIter<Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

    fn roots(&self) -> &[PathBuf] {
        &self.root
    }

    fn entries(&self) -> Self::Iter {
        let [root] = &self.root;
        let name = root.file_name().unwrap_or_default();
        let mut entries = vec![Ok(ReadSourceEntry {
            path: root.clone(),
            node: Node::new_node(name, NodeType::Dir, Metadata::default()),
            open: None,
        })];
        if self.partial {
            entries.push(Err(ReadSourceError {
                path: root.join("locked"),
                error: RusticError::new(ErrorKind::InputOutput, "locked"),
            }));
        }
        entries.into_iter()
    }
}

struct IgnoreDiagnostics;

impl BackupDiagnostics for IgnoreDiagnostics {
    fn source_error(&self, _: &Path, _: SourceStage, _: &str) {}
    fn file_size_changed(&self, _: &Path, _: u64, _: u64) {}
    fn index_length_mismatch(&self, _: &Path, _: &IndexLengthMismatch) {}
    fn parent_tree_undecodable(&self, _: &Path, _: TreeId, _: &str) {}
}

/// The rules themselves have unit tests. This proves them on the plan that restic gives.
#[test]
fn maintenance_never_lets_partial_snapshots_displace_complete_ones() -> Result<()> {
    let dir = TestDir::new()?;
    let repo = dir.path().join("repo");
    let password = dir.path().join("password");
    fs::write(&password, "maintenance-test-password\n")?;
    let restic = Restic::new(&repo, &password)?;
    restic.run(&["init"])?;

    let mut ids = Vec::new();
    // The master key opens the repository without the slow password derivation.
    let mut credentials = Credentials::password("maintenance-test-password");
    for (time, partial) in [
        ("2025-01-10T00:00:00+00:00[UTC]", false),
        ("2025-01-20T00:00:00+00:00[UTC]", false),
        ("2025-01-30T00:00:00+00:00[UTC]", true),
        ("2025-03-05T00:00:00+00:00[UTC]", false),
        ("2025-03-10T00:00:00+00:00[UTC]", true),
        ("2025-03-20T00:00:00+00:00[UTC]", true),
        ("2026-01-10T00:00:00+00:00[UTC]", true),
    ] {
        let mut snapshot = SnapshotOptions::default()
            .host("primary".to_owned())
            .add_tags(MAINTENANCE_TAG)?
            .add_tags(&format!("{MAINTENANCE_TAG}-run=test"))?
            .to_snapshot()?;
        snapshot.time = time.parse()?;
        let backend = std::sync::Arc::new(LocalBackend::new(&repo));
        let opened = Repository::new(&RepositoryOptions::default(), backend).open(&credentials)?;
        credentials = Credentials::Masterkey(opened.master_key());
        let saved = opened.to_indexed_ids()?.archive(
            &BackupOptions::default(),
            None,
            &Source {
                root: [PathBuf::from("/data")],
                partial,
            },
            snapshot,
            &IgnoreDiagnostics,
        )?;
        ids.push(saved.id.to_hex().as_str().to_owned());
    }
    let expect = |kept: &[usize]| -> Result<()> {
        let mut kept: Vec<String> = kept.iter().map(|&i| ids[i].clone()).collect();
        kept.sort_unstable();
        assert_eq!(snapshot_ids(&restic)?, kept);
        Ok(())
    };

    // January and March 2025 ended partial and keep their last complete backup as well.
    let months = &["--keep-monthly", "3", "--apply"];
    let _ = require_success(maintain(&repo, &password, months)?)?;
    expect(&[1, 2, 3, 5, 6])?;
    // Without the months, only the last complete backup of all stays beside the newest.
    let _ = require_success(maintain(&repo, &password, &["--apply"])?)?;
    expect(&[3, 6])?;
    Ok(())
}

#[test]
fn maintenance_removes_leftover_uploads_only_when_applied() -> Result<()> {
    use std::time::{Duration, SystemTime};

    let Fixture {
        dir: _dir,
        repo,
        password,
        restic,
        ..
    } = five_snapshots()?;
    let shard = fs::read_dir(repo.join(FileType::Pack.dirname()))?
        .next()
        .context("shard")??;
    let prefix = shard.file_name().to_string_lossy().repeat(32);
    let index = repo.join(FileType::Index.dirname());
    let write = |path: &Path, age: Duration| -> Result<()> {
        let file = fs::File::create_new(path)?;
        file.set_len(5)?;
        #[expect(clippy::disallowed_methods, reason = "file times are wall clock times")]
        file.set_modified(SystemTime::now() - age)?;
        Ok(())
    };
    let old = [
        shard
            .path()
            .join(format!("{prefix}-tmp-{}", "0a".repeat(16))),
        shard.path().join(format!("{prefix}.rest-server-temp123")),
        index.join(format!("{prefix}-tmp-123")),
    ];
    for path in &old {
        write(path, Duration::from_hours(25))?;
    }
    let young = index.join(format!("{prefix}-tmp-124"));
    write(&young, Duration::from_hours(1))?;

    let preview = maintain(&repo, &password, &[])?;
    let stderr = String::from_utf8(preview.stderr.clone())?;
    let _ = require_success(preview)?;
    assert!(stderr.contains("3 files, 15 bytes"), "{stderr}");
    assert!(old.iter().all(|path| path.exists()));

    let _ = require_success(maintain(&repo, &password, &["--apply"])?)?;
    assert!(!old.iter().any(|path| path.exists()));
    assert!(young.exists());
    let _ = restic.run(&["check", "--read-data"])?;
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

/// Every file of the repository with its content, without restic's locks.
fn contents(repo: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![repo.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                files.insert(entry.path(), fs::read(entry.path())?);
            } else if entry.file_name() != "locks" {
                dirs.push(entry.path());
            }
        }
    }
    Ok(files)
}

/// Runs maintenance, expects it to fail, and returns its log.
fn refused(repo: &Path, password: &Path, options: &[&str]) -> Result<String> {
    let output = maintain(repo, password, options)?;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(!output.status.success(), "maintenance succeeded\n{stderr}");
    Ok(stderr)
}

/// Stock restic would prune all data in the first two cases: to it, a repository without
/// snapshots passes a check.
#[test]
fn maintenance_refuses_data_without_snapshots_and_missing_directories() -> Result<()> {
    let Fixture {
        dir,
        repo,
        password,
        ..
    } = five_snapshots()?;
    let before = contents(&repo)?;
    let parked = dir.path().join("parked");
    let snapshots = repo.join(FileType::Snapshot.dirname());

    fs::rename(&snapshots, &parked)?;
    let held = contents(&repo)?;
    let err = refused(&repo, &password, &["--apply"])?;
    assert!(err.contains("no usable directory"), "{err}");
    fs::create_dir(&snapshots)?;
    for options in [&["--apply"][..], &[]] {
        let err = refused(&repo, &password, options)?;
        assert!(err.contains("no snapshots"), "{err}");
    }
    assert!(contents(&repo)? == held);
    fs::remove_dir(&snapshots)?;
    fs::rename(&parked, &snapshots)?;

    for tpe in [FileType::Key, FileType::Index, FileType::Pack] {
        let path = repo.join(tpe.dirname());
        fs::rename(&path, &parked)?;
        let err = refused(&repo, &password, &["--apply"])?;
        assert!(err.contains("no usable directory"), "{tpe:?}: {err}");
        fs::rename(&parked, &path)?;
    }
    assert!(contents(&repo)? == before);
    let _ = require_success(maintain(&repo, &password, &[])?)?;
    Ok(())
}

/// The volume goes away during the check, which can take hours.
#[test]
fn maintenance_does_not_prune_once_the_snapshots_are_gone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    for (gone, reason) in [
        (&[FileType::Snapshot][..], "no snapshots"),
        (&[FileType::Snapshot, FileType::Pack][..], "disappeared"),
    ] {
        let dir = TestDir::new()?;
        let repo = dir.path().join("repo");
        let password = dir.path().join("password");
        let source = dir.path().join("source");
        fs::write(&password, "maintenance-test-password\n")?;
        fs::write(&source, "backup")?;
        let restic = Restic::new(&repo, &password)?;
        restic.run(&["init"])?;
        // Without hodd's tag the retention plan is empty before and after.
        restic.run(&["backup", source.to_str().context("UTF-8 source path")?])?;

        let fake = dir.path().join("restic");
        let log = dir.path().join("log");
        let mut script = format!(
            "#!/bin/sh\n[ \"$1\" = version ] && exit 0\necho \"$6\" >> '{}'\n[ \"$6\" = check ] || exit 0\n",
            log.display()
        );
        for tpe in gone {
            let path = repo.join(tpe.dirname());
            script += &format!("mv '{0}' '{0}.gone' && mkdir '{0}'\n", path.display());
        }
        fs::write(&fake, script)?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;

        let output = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .args(["maintenance", "--apply", "--restic"])
            .arg(&fake)
            .arg("--repository")
            .arg(&repo)
            .arg("--password-file")
            .arg(&password)
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        assert_eq!(fs::read_to_string(&log)?, "forget\ncheck\nforget\n");
    }
    Ok(())
}

/// The procedure docs/maintenance.md gives for an index file that cannot be used.
#[test]
fn a_damaged_index_stops_backups_until_restic_repairs_it() -> Result<()> {
    let dir = TestDir::new()?;
    let repo = dir.path().join("repo");
    let password = dir.path().join("password");
    let source = dir.path().join("source");
    fs::write(&password, "maintenance-test-password\n")?;
    fs::create_dir(&source)?;
    let source = source.to_str().context("UTF-8 source path")?;
    let restic = Restic::new(&repo, &password)?;
    restic.run(&["init"])?;
    for text in ["one", "two"] {
        fs::write(Path::new(source).join("file.txt"), text)?;
        restic.run(&["backup", "--tag", text, source])?;
    }
    let load = || {
        Repository::new(
            &RepositoryOptions::default(),
            std::sync::Arc::new(LocalBackend::new(&repo)),
        )
        .open(&Credentials::password("maintenance-test-password"))?
        .to_indexed_ids()
        .map(|_| ())
    };
    load()?;
    // Each backup wrote its own index, so only this one names the packs in it.
    let index = fs::read_dir(repo.join(FileType::Index.dirname()))?
        .next()
        .context("index")??
        .path();
    let id = index
        .file_name()
        .and_then(|name| name.to_str())
        .context("index name")?;
    let mut bytes = fs::read(&index)?;
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::remove_file(&index)?;
    fs::write(&index, bytes)?;

    let err = load().err().context("the damaged index was loaded")?;
    let err = err.display_log();
    assert!(err.contains(id) && err.contains("restic check"), "{err}");
    let before = contents(&repo)?;
    let err = refused(&repo, &password, &["--apply"])?;
    assert!(err.contains("pre-maintenance integrity check"), "{err}");
    assert!(contents(&repo)? == before);

    restic.run(&["repair", "index"])?;
    load()?;
    restic.run(&["check", "--read-data"])?;
    for text in ["one", "two"] {
        let target = dir.path().join(text);
        let latest = format!("latest:{source}");
        let to = target.to_str().context("UTF-8 restore target")?;
        restic.run(&["restore", &latest, "--tag", text, "--target", to])?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, text);
    }
    Ok(())
}

/// Flips one byte inside a data blob, leaving the pack's length and header alone.
fn corrupt_a_data_blob(repo: &Path, restic: &Restic) -> Result<()> {
    let indexes = String::from_utf8(restic.run(&["list", "index"])?.stdout)?;
    for index in indexes.lines() {
        let index: Value = serde_json::from_slice(&restic.run(&["cat", "index", index])?.stdout)?;
        for pack in index["packs"].as_array().context("index packs")? {
            let blob = &pack["blobs"][0];
            if blob["type"] != "data" {
                continue;
            }
            let id = pack["id"].as_str().context("pack ID")?;
            let path = repo.join(FileType::Pack.dirname()).join(&id[..2]).join(id);
            let mut bytes = fs::read(&path)?;
            let middle = blob["offset"].as_u64().context("blob offset")?
                + blob["length"].as_u64().context("blob length")? / 2;
            bytes[usize::try_from(middle)?] ^= 1;
            // Restic writes packs read-only.
            fs::remove_file(&path)?;
            fs::write(&path, bytes)?;
            return Ok(());
        }
    }
    anyhow::bail!("no data pack in the index")
}

#[test]
fn maintenance_applies_nothing_when_pack_data_is_damaged() -> Result<()> {
    let Fixture {
        dir: _dir,
        repo,
        password,
        restic,
        all,
        ..
    } = five_snapshots()?;
    corrupt_a_data_blob(&repo, &restic)?;
    // A structural check does not notice.
    let _ = require_success(maintain(&repo, &password, &[])?)?;
    let failure = maintain(&repo, &password, &["--apply"])?;
    assert!(!failure.status.success());
    let stderr = String::from_utf8(failure.stderr)?;
    assert!(
        stderr.contains("pre-maintenance integrity check"),
        "{stderr}"
    );
    assert_eq!(snapshot_ids(&restic)?, all);
    Ok(())
}

#[test]
fn maintenance_reads_data_before_every_apply() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TestDir::new()?;
    let repo = dir.path().join("repo");
    let password = dir.path().join("password");
    let fake = dir.path().join("restic");
    let log = dir.path().join("log");
    fs::write(&password, "maintenance-test-password\n")?;
    Restic::new(&repo, &password)?.run(&["init"])?;
    // $6 is the action, after --no-cache, --repo and --password-file with their values.
    // The empty output of forget is what restic gives for a repository without snapshots.
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then echo \"${{FAKE_VERSION-restic 0.0.1}}\"; exit 0; fi\ncase \"$*\" in\n*--read-data*) echo \"$6 read\" ;;\n*--dry-run*) echo \"$6 preview\" ;;\n*) echo \"$6\" ;;\nesac >> '{}'\n",
            log.display()
        ),
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;

    for (options, expected) in [
        (&[][..], "check\nforget preview\nprune preview\n"),
        (
            &["--read-data"][..],
            "forget preview\ncheck read\nforget preview\nprune preview\n",
        ),
        (
            &["--apply"][..],
            "forget preview\ncheck read\nforget preview\nprune\ncheck\n",
        ),
        (
            &["--apply", "--read-data"][..],
            "forget preview\ncheck read\nforget preview\nprune\ncheck read\n",
        ),
    ] {
        fs::write(&log, "")?;
        let output = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .env("FAKE_VERSION", "must stay private")
            .args(["maintenance", "--restic"])
            .arg(&fake)
            .arg("--repository")
            .arg(&repo)
            .arg("--password-file")
            .arg(&password)
            .args(options)
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Unexpected restic version"), "{stderr}");
        assert!(stderr.contains("restic 0.0.1"), "{stderr}");
        assert!(
            stderr.contains(interop::release_version("RESTIC_VERSION")?),
            "{stderr}"
        );
        assert_eq!(
            stderr.contains("every indexed pack"),
            options.contains(&"--apply")
        );
        let _ = require_success(output)?;
        assert_eq!(fs::read_to_string(&log)?, expected, "{options:?}");
    }
    Ok(())
}

#[test]
fn maintenance_applies_retention_and_stock_restic_restores() -> Result<()> {
    let Fixture {
        dir,
        repo,
        password,
        source,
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
    // Restore the fixture subtree so restic never has to reproduce ownership of
    // host ancestors such as /home, whose IDs can be unmapped in a user namespace.
    let id = recent["id"].as_str().context("snapshot ID")?;
    let subtree = format!("{id}:{}", source.to_str().context("UTF-8 source path")?);
    let target = dir.path().join("restore");
    restic.run(&[
        "restore",
        &subtree,
        "--target",
        target.to_str().context("UTF-8 restore target")?,
    ])?;
    let restored = target.join("file.txt");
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
