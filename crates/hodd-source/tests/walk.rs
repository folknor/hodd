//! ShadowSource on Linux with a test resolver mapping `/orig/...` to a fixture directory
//! (docs/design.md §12).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hodd_repo::backends::LocalBackend;
use hodd_repo::repofile::NodeType;
use hodd_repo::{
    BackupOptions, ConfigOptions, Credentials, KeyOptions, ReadSource, Repository,
    RepositoryBackends, RepositoryOptions, SnapshotOptions,
};
use hodd_source::{ExcludeRules, ExcludeSet, PrefixResolver, ShadowSource, parse_roots};

fn fixture() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    fs::create_dir_all(r.join("data/b/empty")).unwrap();
    fs::create_dir_all(r.join("data/a")).unwrap();
    fs::create_dir_all(r.join("data/skipme/deep")).unwrap();
    fs::create_dir_all(r.join("data/marked")).unwrap();
    fs::create_dir_all(r.join("data/blocked/x")).unwrap();
    fs::write(r.join("data/a/1.txt"), b"one").unwrap();
    fs::write(
        r.join("data/a/odd name \u{e6}\u{f8}\u{e5} \"q\".txt"),
        b"odd",
    )
    .unwrap();
    fs::write(r.join("data/A.txt"), b"upper").unwrap();
    fs::write(r.join("data/b/pagefile.sys"), b"swap").unwrap();
    fs::write(r.join("data/b/big.bin"), vec![0u8; 2048]).unwrap();
    fs::write(r.join("data/marked/.nobackup"), b"").unwrap();
    fs::write(r.join("data/marked/f"), b"f").unwrap();
    fs::write(r.join("data/skipme/deep/f"), b"f").unwrap();
    fs::write(r.join("data/blocked/x/f"), b"f").unwrap();
    std::os::unix::fs::symlink("a/1.txt", r.join("data/link")).unwrap();
    fs::write(r.join("other.txt"), b"other").unwrap();
    d
}

fn rules() -> ExcludeRules {
    ExcludeRules {
        presets: vec!["windows-system".into()],
        globs: vec!["/orig/data/skipme".into()],
        if_present: vec![".nobackup".into()],
        larger_than: Some(1024),
        system_globs: vec![],
        host_paths: Default::default(),
    }
}

fn source(fix: &Path) -> ShadowSource<PrefixResolver> {
    let roots = parse_roots(&["/orig/data", "/orig/other.txt"]).unwrap();
    let resolver = PrefixResolver::new("/orig", fix).block("/orig/data/blocked");
    ShadowSource::new(roots, resolver, ExcludeSet::compile(&rules()).unwrap())
}

#[test]
fn walk_order_excludes_and_replaced_mount() {
    let fix = fixture();
    let src = source(fix.path());
    let paths: Vec<(String, String)> = src
        .entries()
        .map(|e| {
            let e = e.unwrap();
            (e.path.display().to_string(), e.node.node_type.to_string())
        })
        .collect();
    let expect: Vec<(String, String)> = [
        ("/orig/data", "dir"),
        ("/orig/data/A.txt", "file"),
        ("/orig/data/a", "dir"),
        ("/orig/data/a/1.txt", "file"),
        ("/orig/data/a/odd name \u{e6}\u{f8}\u{e5} \"q\".txt", "file"),
        ("/orig/data/b", "dir"),
        ("/orig/data/b/empty", "dir"),
        ("/orig/data/b/pagefile.sys", "file"),
        ("/orig/data/blocked", "dir"),
        ("/orig/data/blocked/x", "dir"),
        ("/orig/data/blocked/x/f", "file"),
        ("/orig/data/link", "symlink:a/1.txt"),
        ("/orig/other.txt", "file"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    // `blocked` is mapped as blocked but is an ordinary directory in the snapshot (a mount
    // folder replaced by a directory): it is read in full, from where its parent led.
    assert_eq!(paths, expect);
    assert!(src.notes().groups().is_empty());
}

#[test]
fn missing_root_is_an_error_entry() {
    let fix = fixture();
    let roots = parse_roots(&["/orig/nope"]).unwrap();
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()),
        ExcludeSet::compile(&ExcludeRules::default()).unwrap(),
    );
    let items: Vec<_> = src.entries().collect();
    assert_eq!(items.len(), 1);
    assert!(items[0].is_err());
}

#[test]
fn blocked_root_is_an_error() {
    let fix = fixture();
    let roots = parse_roots(&["/orig/data"]).unwrap();
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()).block("/orig/data"),
        ExcludeSet::compile(&ExcludeRules::default()).unwrap(),
    );
    let items: Vec<_> = src.entries().collect();
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().unwrap_err();
    assert_eq!(error.path, std::path::Path::new("/orig/data"));
    assert!(error.error.display_log().contains("is blocked"));
    assert!(src.notes().groups().is_empty());
}

#[test]
fn roots_are_exempt_from_excludes_but_children_are_not() {
    let fix = fixture();
    fs::write(fix.path().join("data/.nobackup"), b"").unwrap();
    let roots = parse_roots(&["/orig/data", "/orig/other.txt"]).unwrap();
    let excludes = ExcludeSet::compile(&ExcludeRules {
        globs: vec!["/orig/data".into()],
        if_present: vec![".nobackup".into()],
        larger_than: Some(0),
        ..ExcludeRules::default()
    })
    .unwrap();
    let src = ShadowSource::new(roots, PrefixResolver::new("/orig", fix.path()), excludes);
    let paths: Vec<_> = src
        .entries()
        .map(|item| item.unwrap().path.display().to_string())
        .collect();

    let has = |wanted: &str| paths.iter().any(|path| path == wanted);
    assert!(has("/orig/data"));
    assert!(has("/orig/data/.nobackup"));
    assert!(has("/orig/other.txt"));
    assert!(!has("/orig/data/A.txt"));
}

#[test]
fn archive_records_original_paths() {
    let fix = fixture();
    // Unix treats the Windows prefix as a filename component.
    #[allow(clippy::join_absolute_paths)]
    let shadow = fix.path().join(r"\\?\GLOBALROOT");
    fs::create_dir(&shadow).unwrap();
    for name in ["data", "other.txt"] {
        fs::rename(fix.path().join(name), shadow.join(name)).unwrap();
    }
    let src = source(&shadow);
    for entry in src.entries() {
        let entry = entry.unwrap();
        assert!(entry.path.starts_with("/orig"), "{}", entry.path.display());
    }
    let repo_dir = tempfile::tempdir().unwrap();
    let backend = LocalBackend::new(
        repo_dir.path().to_str().unwrap(),
        hodd_repo::backends::LocalHooks::default(),
    )
    .unwrap();
    let backends = RepositoryBackends::new(Arc::new(backend));
    let creds = Credentials::password("test");
    let repo = Repository::new(&RepositoryOptions::default(), &backends)
        .unwrap()
        .init("test", &KeyOptions::default(), &ConfigOptions::default())
        .unwrap()
        .to_indexed_ids()
        .unwrap();
    let roots: Vec<PathBuf> = parse_roots(&["/orig/data", "/orig/other.txt"]).unwrap();
    let snap = SnapshotOptions::default().to_snapshot().unwrap();
    let opts = BackupOptions::default();
    let snap = repo.archive(&opts, None, &src, snap, &roots).unwrap();
    assert_eq!(snap.summary.as_ref().unwrap().error_count, 0);
    let paths: Vec<_> = snap.paths.iter().cloned().collect();
    assert_eq!(
        paths,
        vec!["/orig/data".to_string(), "/orig/other.txt".to_string()]
    );

    // The in-memory index predates the backup: reopen to see the new trees.
    let repo = Repository::new(&RepositoryOptions::default(), &backends)
        .unwrap()
        .open(&creds)
        .unwrap()
        .to_indexed_ids()
        .unwrap();

    let n = repo
        .node_from_snapshot_and_path(&snap, "/orig/data/a/1.txt")
        .unwrap();
    assert_eq!(n.node_type, NodeType::File);
    assert_eq!(n.meta.size, 3);
    assert!(n.meta.inode != 0);
    let n = repo
        .node_from_snapshot_and_path(&snap, "/orig/data")
        .unwrap();
    assert!(n.is_dir());
    assert!(
        n.meta.mtime.is_some(),
        "subdirectory root keeps its metadata"
    );
    let n = repo
        .node_from_snapshot_and_path(&snap, "/orig/data/b/pagefile.sys")
        .unwrap();
    assert_eq!(n.node_type, NodeType::File);
    assert_eq!(n.meta.size, 4);
    let n = repo
        .node_from_snapshot_and_path(&snap, "/orig/data/blocked")
        .unwrap();
    assert!(n.is_dir());
    // An ordinary directory where a blocked mount was planned is archived with its contents.
    let n = repo
        .node_from_snapshot_and_path(&snap, "/orig/data/blocked/x/f")
        .unwrap();
    assert_eq!(n.meta.size, 1);

    // Incremental run with the first snapshot, read back by its exact id as the worker
    // does, as the parent reuses content.
    let parent = repo.get_snapshot(&snap.id, 1 << 20).unwrap();
    let snap2 = SnapshotOptions::default().to_snapshot().unwrap();
    let snap2 = repo
        .archive(&opts, Some(&parent), &src, snap2, &roots)
        .unwrap();
    assert_eq!(snap2.parent, Some(snap.id));
    let s = snap2.summary.unwrap();
    assert_eq!(s.files_new, 0);
    assert_eq!(s.files_changed, 0);
}
