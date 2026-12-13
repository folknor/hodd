//! ShadowSource on Linux with a test resolver mapping `/orig/...` to a fixture directory.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hodd_repo::backends::LocalBackend;
use hodd_repo::repofile::NodeType;
use hodd_repo::{
    BackupDiagnostics, BackupOptions, ConfigOptions, Credentials, KeyOptions, ReadSource,
    Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions, SourceStage,
};
use hodd_source::{
    ExcludeRules, ExcludeSet, NoteSink, Resolved, Resolver, ShadowSource, WalkNoteKind, parse_roots,
};

/// Reads every original path under `from` from the same relative path under `to`, and
/// blocks the listed originals and everything below them. Test-only: it maps Linux
/// fixture paths, which a real `ShadowMap` (drive-letter roots) cannot express, so these
/// tests cover the walk, not `ShadowMap`'s resolution.
#[derive(Debug, Clone)]
struct PrefixResolver {
    from: PathBuf,
    to: PathBuf,
    blocked: Vec<PathBuf>,
}

impl PrefixResolver {
    fn new(from: impl Into<PathBuf>, to: impl Into<PathBuf>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            blocked: Vec::new(),
        }
    }

    /// The walker consults the resolver only for roots and mount points, so a block on an
    /// ordinary directory has no effect there.
    fn block(mut self, original: impl Into<PathBuf>) -> Self {
        self.blocked.push(original.into());
        self
    }
}

impl Resolver for PrefixResolver {
    fn resolve(&self, original: &Path) -> Resolved {
        if self.blocked.iter().any(|b| original.starts_with(b)) {
            return Resolved::Blocked {
                reason: "blocked by the test resolver".into(),
                at_entry: self.blocked.iter().any(|b| original == b),
            };
        }
        match original.strip_prefix(&self.from) {
            Ok(rel) if rel.as_os_str().is_empty() => Resolved::Read(self.to.clone()),
            Ok(rel) => Resolved::Read(self.to.join(rel)),
            Err(_) => Resolved::Outside,
        }
    }
}

/// Every per-entry diagnostic of the backups, rendered; the fixture backs up cleanly.
#[derive(Default)]
struct Diagnostics(std::sync::Mutex<Vec<String>>);

impl Diagnostics {
    fn push(&self, line: String) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line);
    }

    fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl BackupDiagnostics for Diagnostics {
    fn source_error(&self, path: &Path, stage: SourceStage, message: &str) {
        self.push(format!("{stage} {}: {message}", path.display()));
    }

    fn file_size_changed(&self, path: &Path, stat_size: u64, read_size: u64) {
        self.push(format!(
            "{}: stat size {stat_size}, read {read_size}",
            path.display()
        ));
    }
}

/// Every walk note raised, rendered; the fixture walks without any.
#[derive(Default)]
struct Notes(Diagnostics);

impl NoteSink for Notes {
    fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        self.0.push(format!("{kind:?} {path:?}: {detail}"));
    }
}

fn notes() -> (Arc<Notes>, Arc<dyn NoteSink>) {
    let notes = Arc::new(Notes::default());
    let sink = Arc::clone(&notes) as Arc<dyn NoteSink>;
    (notes, sink)
}

/// Folds an error that is `Debug` but not `std::error::Error` into `anyhow`.
fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> anyhow::Result<T> {
    result.map_err(|e| anyhow::anyhow!("{e:?}"))
}

fn fixture() -> anyhow::Result<hodd_test_fixture::TestDir> {
    let d = hodd_test_fixture::TestDir::new()?;
    let r = d.path();
    fs::create_dir_all(r.join("data/b/empty"))?;
    fs::create_dir_all(r.join("data/a"))?;
    fs::create_dir_all(r.join("data/skipme/deep"))?;
    fs::create_dir_all(r.join("data/marked"))?;
    fs::create_dir_all(r.join("data/blocked/x"))?;
    fs::write(r.join("data/a/1.txt"), b"one")?;
    fs::write(
        r.join("data/a/odd name \u{e6}\u{f8}\u{e5} \"q\".txt"),
        b"odd",
    )?;
    fs::write(r.join("data/A.txt"), b"upper")?;
    fs::write(r.join("data/b/pagefile.sys"), b"swap")?;
    fs::write(r.join("data/b/big.bin"), vec![0u8; 2048])?;
    fs::write(r.join("data/marked/.nobackup"), b"")?;
    fs::write(r.join("data/marked/f"), b"f")?;
    fs::write(r.join("data/skipme/deep/f"), b"f")?;
    fs::write(r.join("data/blocked/x/f"), b"f")?;
    std::os::unix::fs::symlink("a/1.txt", r.join("data/link"))?;
    fs::write(r.join("other.txt"), b"other")?;
    Ok(d)
}

fn rules() -> ExcludeRules {
    ExcludeRules {
        presets: vec!["windows-system".into()],
        globs: vec![r"DATA\{SKIPME,discard}".into()],
        if_present: vec![".nobackup".into()],
        larger_than: Some(1024),
        system_globs: vec![],
        host_paths: Default::default(),
    }
}

fn source(fix: &Path) -> anyhow::Result<(ShadowSource<PrefixResolver>, Arc<Notes>)> {
    let roots = parse_roots(&["/orig/data", "/orig/other.txt"])?;
    let resolver = PrefixResolver::new("/orig", fix).block("/orig/data/blocked");
    let (notes, sink) = notes();
    let src = ShadowSource::new(roots, resolver, ExcludeSet::compile(&rules())?, sink);
    Ok((src, notes))
}

#[test]
fn walk_order_excludes_and_replaced_mount() -> anyhow::Result<()> {
    let fix = fixture()?;
    let (src, notes) = source(fix.path())?;
    let paths = ok(src
        .entries()
        .map(|e| e.map(|e| (e.path.display().to_string(), e.node.node_type.to_string())))
        .collect::<Result<Vec<(String, String)>, _>>())?;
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
    assert!(notes.0.lines().is_empty());
    Ok(())
}

#[test]
fn missing_root_is_an_error_entry() -> anyhow::Result<()> {
    let fix = fixture()?;
    let roots = parse_roots(&["/orig/nope"])?;
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()),
        ExcludeSet::compile(&ExcludeRules::default())?,
        notes().1,
    );
    let items: Vec<_> = src.entries().collect();
    assert_eq!(items.len(), 1);
    assert!(items[0].is_err());
    Ok(())
}

#[test]
fn live_symlink_root_is_an_error_entry() -> anyhow::Result<()> {
    let fix = fixture()?;
    let link = fix.path().join("link");
    std::os::unix::fs::symlink(fix.path().join("data"), &link)?;
    let label = link
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 link path"))?;
    let roots = parse_roots(&[label])?;
    let src = ShadowSource::new(
        roots,
        hodd_source::LiveResolver,
        ExcludeSet::compile(&ExcludeRules::default())?,
        notes().1,
    );
    let mut entries = src.entries();
    let Some(Err(error)) = entries.next() else {
        anyhow::bail!("the symlink root must be an error entry");
    };
    assert_eq!(error.path, link);
    assert!(
        error
            .error
            .display_log()
            .contains("configured root is a symlink")
    );
    assert!(entries.next().is_none());
    Ok(())
}

#[test]
fn blocked_root_is_an_error() -> anyhow::Result<()> {
    let fix = fixture()?;
    let roots = parse_roots(&["/orig/data"])?;
    let (notes, sink) = notes();
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()).block("/orig/data"),
        ExcludeSet::compile(&ExcludeRules::default())?,
        sink,
    );
    let items: Vec<_> = src.entries().collect();
    assert_eq!(items.len(), 1);
    let Err(error) = &items[0] else {
        anyhow::bail!("the blocked root must be an error entry");
    };
    assert_eq!(error.path, std::path::Path::new("/orig/data"));
    assert!(error.error.display_log().contains("is blocked"));
    assert!(notes.0.lines().is_empty());
    Ok(())
}

#[test]
fn roots_are_exempt_from_excludes_but_children_are_not() -> anyhow::Result<()> {
    let fix = fixture()?;
    fs::write(fix.path().join("data/.nobackup"), b"")?;
    let roots = parse_roots(&["/orig/data", "/orig/other.txt"])?;
    let excludes = ExcludeSet::compile(&ExcludeRules {
        globs: vec!["/orig/data".into()],
        if_present: vec![".nobackup".into()],
        larger_than: Some(0),
        ..ExcludeRules::default()
    })?;
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()),
        excludes,
        notes().1,
    );
    let paths = ok(src
        .entries()
        .map(|item| item.map(|entry| entry.path.display().to_string()))
        .collect::<Result<Vec<_>, _>>())?;

    let has = |wanted: &str| paths.iter().any(|path| path == wanted);
    assert!(has("/orig/data"));
    assert!(has("/orig/data/.nobackup"));
    assert!(has("/orig/other.txt"));
    assert!(!has("/orig/data/A.txt"));
    Ok(())
}

#[test]
fn archive_records_original_paths() -> anyhow::Result<()> {
    let fix = fixture()?;
    // Unix treats the Windows prefix as a filename component.
    #[allow(clippy::join_absolute_paths)]
    let shadow = fix.path().join(r"\\?\GLOBALROOT");
    fs::create_dir(&shadow)?;
    for name in ["data", "other.txt"] {
        fs::rename(fix.path().join(name), shadow.join(name))?;
    }
    let (src, _) = source(&shadow)?;
    for entry in src.entries() {
        let entry = ok(entry)?;
        assert!(entry.path.starts_with("/orig"), "{}", entry.path.display());
    }
    // The first backup can advance these old access times.
    let old_access = fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH);
    for path in ["data", "data/a", "data/a/1.txt"] {
        fs::File::open(shadow.join(path))?.set_times(old_access)?;
    }
    let repo_dir = hodd_test_fixture::TestDir::new()?;
    let repo_path = repo_dir
        .path()
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 temporary directory"))?;
    let backend = LocalBackend::new(repo_path);
    let backends = RepositoryBackends::new(Arc::new(backend));
    let creds = Credentials::password("test");
    let repo = Repository::new(&RepositoryOptions::default(), &backends);
    let repo = ok(repo.init("test", &KeyOptions::default(), &ConfigOptions::default()))?;
    let repo = ok(repo.to_indexed_ids())?;
    // The snapshot's paths are the source's own roots.
    let snap = ok(SnapshotOptions::default().to_snapshot())?;
    let opts = BackupOptions::default();
    let diagnostics = Diagnostics::default();
    let snap = ok(repo.archive(&opts, None, &src, snap, &diagnostics))?;
    assert_eq!(snap.summary.as_ref().map(|s| s.error_count), Some(0));
    let paths: Vec<_> = snap.paths.iter().cloned().collect();
    assert_eq!(
        paths,
        vec!["/orig/data".to_string(), "/orig/other.txt".to_string()]
    );

    // The in-memory index predates the backup: reopen to see the new trees.
    let repo = Repository::new(&RepositoryOptions::default(), &backends);
    let repo = ok(repo.open(&creds))?;
    let repo = ok(repo.to_indexed_ids())?;

    let n = ok(repo.node_from_snapshot_and_path(&snap, "/orig/data/a/1.txt"))?;
    assert_eq!(n.node_type, NodeType::File);
    assert_eq!(n.meta.size, 3);
    assert_eq!(n.meta.atime, n.meta.mtime);
    assert!(n.meta.inode != 0);
    let n = ok(repo.node_from_snapshot_and_path(&snap, "/orig/data"))?;
    assert!(n.is_dir());
    assert_eq!(n.meta.atime, n.meta.mtime);
    assert!(
        n.meta.mtime.is_some(),
        "subdirectory root keeps its metadata"
    );
    let n = ok(repo.node_from_snapshot_and_path(&snap, "/orig/data/b/pagefile.sys"))?;
    assert_eq!(n.node_type, NodeType::File);
    assert_eq!(n.meta.size, 4);
    let n = ok(repo.node_from_snapshot_and_path(&snap, "/orig/data/blocked"))?;
    assert!(n.is_dir());
    // An ordinary directory where a blocked mount was planned is archived with its contents.
    let n = ok(repo.node_from_snapshot_and_path(&snap, "/orig/data/blocked/x/f"))?;
    assert_eq!(n.meta.size, 1);

    // Incremental run with the first snapshot, read back by its exact id as the worker
    // does, as the parent reuses content.
    let parent = ok(repo.get_snapshot(&snap.id))?;
    let snap2 = ok(SnapshotOptions::default().to_snapshot())?;
    let snap2 = ok(repo.archive(&opts, Some(&parent), &src, snap2, &diagnostics))?;
    assert_eq!(diagnostics.lines(), Vec::<String>::new());
    assert_eq!(snap2.parent, Some(snap.id));
    assert_eq!(snap2.tree, snap.tree);
    let s = snap2
        .summary
        .ok_or_else(|| anyhow::anyhow!("the second snapshot has a summary"))?;
    assert_eq!(s.files_new, 0);
    assert_eq!(s.files_changed, 0);
    Ok(())
}
