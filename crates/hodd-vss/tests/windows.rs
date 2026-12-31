//! Windows integration tests. Every test is `#[ignore]`: run explicitly with
//! `scripts/windows-vss.ps1` on a disposable, elevated Windows VM. For the
//! two-hop case, set `HODD_VSS_MOUNT_FIXTURE` to a directory containing a volume
//! mounted at `v1`, a second volume mounted at `v1\v2`, and a readable
//! `v1\v2\probe.txt`. The test fails without a fixture, and the script leaves it
//! out where none is set. The host must support all three volumes in one set.
//! The script enables `fault-injection` for the abort case. Injection is scoped
//! to that request. Tests that need the requester's internals, such as the one for
//! dropping a set, are library tests the script runs as well. SQL coverage lives in `scripts/windows-sql.ps1`.
#![cfg(windows)]

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use hodd_vss::path::ShadowMap;
use hodd_vss::{OtherWriters, SnapshotOptions, SnapshotSet, WriterPolicy};

fn opts() -> SnapshotOptions {
    SnapshotOptions::new(WriterPolicy {
        required: Vec::new(),
        others: OtherWriters::Warn,
    })
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().collect()
}

fn root_shadow(map: &ShadowMap, root: &Path) -> anyhow::Result<PathBuf> {
    let shadow = map
        .root(&wide(root))
        .with_context(|| format!("{} is not a root of the map", root.display()))?;
    Ok(PathBuf::from(OsString::from_wide(&shadow)))
}

/// The shadow device of the volume mounted at `folder`, a path in the shadow.
fn mounted_device(map: &ShadowMap, folder: &Path) -> anyhow::Result<PathBuf> {
    let target = std::fs::read_link(folder)?;
    let device = map
        .mounted_volume(&wide(&target))
        .with_context(|| format!("{} is not captured", target.display()))?;
    Ok(PathBuf::from(OsString::from_wide(device)))
}

/// Waits for a `complete` or `abort` to finish.
fn finish<T: hodd_vss::LogUnread>(
    mut pending: hodd_vss::Finishing<T>,
) -> Result<T, hodd_vss::Error> {
    loop {
        match pending.wait(std::time::Duration::from_secs(600)) {
            Ok(result) => return result,
            Err(still) => pending = still,
        }
    }
}

/// Aborts `set` and requires a clean teardown.
fn abort(set: SnapshotSet) -> anyhow::Result<()> {
    let issues = finish(set.abort())?;
    anyhow::ensure!(issues.is_empty(), "{issues:?}");
    Ok(())
}

// Serialize VSS requests even when this binary is run with parallel test threads.
static VSS: Mutex<()> = Mutex::new(());

/// A directory in Cargo's target directory, deliberately not under `HODD_TEST_SCRATCH`. The
/// workflow points that at the system drive, whose snapshots the end-to-end checks already
/// cover. Where the checkout is on another volume, as on the hosted runner, these tests are
/// the ones that snapshot it. They assert nothing specific to NTFS.
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&parent)?;
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("vss-fixture-{}-{id}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("could not remove VSS fixture {}: {e}", self.0.display());
        }
    }
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn exclusive_file_reads_frozen_content() {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    let _vss = VSS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = Fixture::new().expect("create an isolated VSS fixture");
    let root = &fixture.0;
    let file = root.join("locked.txt");
    std::fs::write(&file, b"frozen").expect("write the fixture file");
    let mut held = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&file)
        .expect("hold the file open exclusively");
    let set = SnapshotSet::for_paths(&[root], &opts(), None).expect("create");
    held.write_all(b"-changed-after")
        .expect("write through the held handle");
    let shadow = root_shadow(&set.created().map, root)
        .expect("the root resolves")
        .join("locked.txt");
    assert_eq!(
        std::fs::read(&shadow).expect("read the shadow copy"),
        b"frozen"
    );
    let n = i32::try_from(set.created().snapshots.len()).expect("snapshot count fits i32");
    let done =
        finish(set.complete(std::time::Instant::now() + std::time::Duration::from_secs(300)))
            .expect("the worker replies");
    assert!(done.ok(), "{:?}", done.problems());
    assert_eq!(done.deleted, n);
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn inventory_has_valid_writer_identities() -> anyhow::Result<()> {
    let _vss = VSS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = Fixture::new()?;
    let set = SnapshotSet::for_paths(&[&fixture.0], &opts(), None)?;
    let inventory = &set.created().inventory;
    assert!(!inventory.is_empty(), "no writer identities returned");
    let mut instances = HashSet::new();
    for writer in inventory {
        assert!(
            !writer.name.trim().is_empty(),
            "blank writer name: {writer:?}"
        );
        assert!(!writer.instance_id.is_nil(), "nil instance ID: {writer:?}");
        assert!(!writer.class_id.is_nil(), "nil class ID: {writer:?}");
        assert!(
            instances.insert(writer.instance_id),
            "duplicate writer instance: {writer:?}"
        );
    }
    abort(set)?;
    Ok(())
}

#[test]
#[ignore = "needs an elevated Windows VM and an explicit two-hop volume-mount fixture"]
fn two_hop_mount_resolves_to_child_shadow() -> anyhow::Result<()> {
    // Not a skip: the harness would count it as passed and hide the reason. Whoever runs the
    // ignored tests without a fixture leaves this one out by name.
    let dir = std::env::var_os("HODD_VSS_MOUNT_FIXTURE")
        .filter(|dir| !dir.is_empty())
        .context("set HODD_VSS_MOUNT_FIXTURE to a supported two-hop mount fixture")?;
    let _vss = VSS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = PathBuf::from(dir);
    let expected = std::fs::read(dir.join(r"v1\v2\probe.txt"))?;
    let set = SnapshotSet::for_paths(&[&dir], &opts(), None)?;
    let root_shadow = root_shadow(&set.created().map, &dir)?;
    let first_device = mounted_device(&set.created().map, &root_shadow.join("v1"))?;
    let second_device = mounted_device(&set.created().map, &first_device.join("v2"))?;
    assert_ne!(first_device, second_device);
    for device in [&first_device, &second_device] {
        assert!(set.created().snapshots.iter().any(|s| &s.device == device));
        assert!(!root_shadow.starts_with(device));
    }
    assert!(
        set.created()
            .snapshots
            .iter()
            .any(|s| root_shadow.starts_with(&s.device))
    );
    assert_eq!(std::fs::read(second_device.join("probe.txt"))?, expected);
    abort(set)?;
    Ok(())
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "needs an elevated Windows VM"]
fn failure_after_prepare_aborts() {
    let options = opts().with_fault_injection(hodd_vss::fault::FaultInjection {
        fail_after_prepare: true,
    });
    let _vss = VSS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = Fixture::new().expect("create an isolated VSS fixture");
    let err = SnapshotSet::for_paths(&[&fixture.0], &options, None).expect_err("injected");
    assert!(
        matches!(err.kind(), hodd_vss::ErrorKind::Injected),
        "expected injected failure, got {err:?}"
    );
    let hodd_vss::CreateCause::Attempt { failure, .. } = &err.cause else {
        panic!("not a failed attempt: {err:?}");
    };
    assert!(failure.cleanup.is_empty(), "{:?}", failure.cleanup);
}
