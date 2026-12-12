//! Windows integration tests. Every test is `#[ignore]`: run explicitly with
//! `-- --ignored` on a disposable, elevated Windows VM. The two-hop mount case
//! requires `HODD_VSS_MOUNT_FIXTURE` to name the root of the nested VHDX fixture
//! containing `v1\v2\probe.txt`. Enable `fault-injection` for the abort case;
//! the injected failure is scoped to its request. Linux only lint-checks this file.
#![cfg(windows)]

use std::path::PathBuf;

use hodd_vss::path::ResolvedPath;
use hodd_vss::{
    ComSecurity, DeletionOutcome, OtherWriters, SnapshotOptions, SnapshotSet, WriterPolicy,
};

fn opts() -> SnapshotOptions {
    SnapshotOptions::new(
        ComSecurity::LocalRequester,
        WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Warn,
        },
    )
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
    let set = SnapshotSet::for_paths(&[&root], &opts()).expect("create");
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
    let done = set.complete(std::time::Instant::now() + std::time::Duration::from_secs(300));
    done.notify.expect("BackupComplete");
    assert_eq!(done.deletion, DeletionOutcome::Deleted { deleted: n });
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn drop_without_finish_cleans_up() {
    let set = SnapshotSet::for_paths(&[temp_root()], &opts()).expect("create");
    let device = set.snapshots()[0].device.clone();
    drop(set);
    // The worker cleans up on its own; give it time, then the device must be gone.
    for _ in 0..60 {
        if std::fs::metadata(&device).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    panic!("shadow device still present after drop");
}

#[test]
#[ignore = "needs an elevated Windows VM"]
fn inventory_contains_system_writer() {
    // Fixture assertion for the configured VM, not a general truth.
    let set = SnapshotSet::for_paths(&[temp_root()], &opts()).expect("create");
    assert!(set.inventory().iter().any(|w| w.name == "System Writer"));
    set.abort().expect("abort");
}

#[test]
#[ignore = "needs an elevated Windows VM with the C -> V1 -> V2 VHDX fixture"]
fn two_hop_mount_resolves_to_child_shadow() {
    let dir = std::env::var("HODD_VSS_MOUNT_FIXTURE")
        .expect("set HODD_VSS_MOUNT_FIXTURE when running this ignored fixture test");
    let dir = PathBuf::from(dir);
    let set = SnapshotSet::for_paths(&[&dir], &opts()).expect("create");
    assert!(set.snapshots().len() >= 3);
    let inner = dir.join("v1").join("v2").join("probe.txt");
    match set.map().resolve_path(&inner).expect("the probe resolves") {
        ResolvedPath::Shadow(p) => assert!(std::fs::metadata(p).is_ok()),
        other => panic!("{other:?}"),
    }
    set.abort().expect("abort");
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "needs an elevated Windows VM"]
fn failure_after_prepare_aborts() {
    let options = opts().with_fault_injection(hodd_vss::fault::FaultInjection {
        fail_after_prepare: true,
    });
    let err = SnapshotSet::for_paths(&[temp_root()], &options).expect_err("injected");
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
