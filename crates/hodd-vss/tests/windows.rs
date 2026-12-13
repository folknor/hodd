//! Windows integration tests. Every test is `#[ignore]`: run explicitly with
//! `scripts/windows-vss.ps1` on a disposable, elevated Windows VM. For the
//! two-hop case, set `HODD_VSS_MOUNT_FIXTURE` to a directory containing a volume
//! mounted at `v1`, a second volume mounted at `v1\v2`, and a readable
//! `v1\v2\probe.txt`. The provider must support all three volumes in one set.
//! The script enables `fault-injection` for the abort case. Injection is scoped
//! to that request. SQL coverage lives in `scripts/windows-sql.ps1`.
#![cfg(windows)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hodd_vss::path::ResolvedPath;
use hodd_vss::{
    ComSecurity, DeletionOutcome, OtherWriters, SnapshotOptions, SnapshotSet, WriterPolicy,
};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};

fn opts() -> SnapshotOptions {
    SnapshotOptions::new(
        ComSecurity::LocalRequester,
        WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Warn,
        },
    )
}

/// Waits for a `complete` or `abort` to finish.
fn finish<T>(mut pending: hodd_vss::Finishing<T>) -> Result<T, hodd_vss::Error> {
    loop {
        match pending.wait(std::time::Duration::from_secs(600)) {
            Ok(result) => return result,
            Err(still) => pending = still,
        }
    }
}

fn temp_root() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vss-fixture");
    std::fs::create_dir_all(&dir).expect("create the fixture directory");
    dir
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn exclusive_file_reads_frozen_content() {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    let root = temp_root();
    let file = root.join("locked.txt");
    std::fs::write(&file, b"frozen").expect("write the fixture file");
    let mut held = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&file)
        .expect("hold the file open exclusively");
    let set = SnapshotSet::for_paths(&[&root], &opts(), None).expect("create");
    held.write_all(b"-changed-after")
        .expect("write through the held handle");
    let ResolvedPath::Shadow(shadow) = set.map().resolve_path(&file).expect("the file resolves")
    else {
        panic!("not resolved into the shadow");
    };
    assert_eq!(
        std::fs::read(&shadow).expect("read the shadow copy"),
        b"frozen"
    );
    let n = i32::try_from(set.snapshots().len()).expect("snapshot count fits i32");
    let done =
        finish(set.complete(std::time::Instant::now() + std::time::Duration::from_secs(300)))
            .expect("the worker replies");
    done.notify.expect("BackupComplete");
    assert_eq!(done.deletion, DeletionOutcome::Deleted { deleted: n });
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn drop_without_finish_cleans_up() {
    let root = temp_root();
    let file = root.join("drop-probe.txt");
    let contents = b"drop cleanup probe";
    std::fs::write(&file, contents).expect("write the cleanup probe");
    let set = SnapshotSet::for_paths(&[&root], &opts(), None).expect("create");
    let ResolvedPath::Shadow(shadow) = set.map().resolve_path(&file).expect("resolve the probe")
    else {
        panic!("probe did not resolve into the shadow");
    };
    assert_eq!(
        std::fs::read(&shadow).expect("read the probe before drop"),
        contents
    );
    drop(set);

    // Bound the test's wait for asynchronous cleanup.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match std::fs::read(&shadow) {
            Err(e) => {
                let code = e.raw_os_error().map(i32::cast_unsigned);
                assert!(
                    matches!(code, Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)),
                    "unexpected error reading {shadow:?} after drop: {e}"
                );
                break;
            }
            Ok(_) => {
                assert!(
                    Instant::now() < deadline,
                    "shadow still readable after drop"
                );
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    assert_eq!(
        std::fs::read(file).expect("live probe still exists"),
        contents
    );
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn inventory_has_valid_writer_identities() -> anyhow::Result<()> {
    let set = SnapshotSet::for_paths(&[temp_root()], &opts(), None)?;
    let inventory = set.inventory();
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
    finish(set.abort())??;
    Ok(())
}

#[test]
#[ignore = "needs an elevated Windows VM and an explicit two-hop volume-mount fixture"]
fn two_hop_mount_resolves_to_child_shadow() -> anyhow::Result<()> {
    let dir = PathBuf::from(std::env::var("HODD_VSS_MOUNT_FIXTURE")?);
    let first = dir.join("v1");
    let second = first.join("v2");
    let probe = second.join("probe.txt");
    let expected = std::fs::read(&probe)?;
    let set = SnapshotSet::for_paths(&[&dir], &opts(), None)?;
    let resolve_shadow = |path: &std::path::Path| {
        let ResolvedPath::Shadow(shadow) = set.map().resolve_path(path)? else {
            panic!("mount fixture path did not resolve into a shadow: {path:?}");
        };
        Ok::<_, hodd_vss::path::PathError>(shadow)
    };
    let root_shadow = resolve_shadow(&dir)?;
    let first_device = resolve_shadow(&first)?;
    let second_device = resolve_shadow(&second)?;
    assert_ne!(first_device, second_device);
    for device in [&first_device, &second_device] {
        assert!(set.snapshots().iter().any(|s| &s.device == device));
        assert!(!root_shadow.starts_with(device));
    }
    assert!(
        set.snapshots()
            .iter()
            .any(|s| root_shadow.starts_with(&s.device))
    );
    let shadow = resolve_shadow(&probe)?;
    assert_eq!(shadow, second_device.join("probe.txt"));
    assert_eq!(std::fs::read(shadow)?, expected);
    finish(set.abort())??;
    Ok(())
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "needs an elevated Windows VM"]
fn failure_after_prepare_aborts() {
    let options = opts().with_fault_injection(hodd_vss::fault::FaultInjection {
        fail_after_prepare: true,
    });
    let err = SnapshotSet::for_paths(&[temp_root()], &options, None).expect_err("injected");
    assert!(
        matches!(
            &err.kind,
            hodd_vss::ErrorKind::Com {
                op: "fault-injection: after PrepareForBackup",
                ..
            }
        ),
        "expected injected failure, got {err:?}"
    );
    assert!(err.cleanup.is_empty(), "{:?}", err.cleanup);
}
