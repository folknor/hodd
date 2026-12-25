//! ShadowSource on Unix with a test resolver mapping `/orig/...` to a fixture directory.
#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hodd_repo::{ReadSource, ReadSourceOpen};
use hodd_source::{
    ExcludeRules, ExcludeSet, NoteSink, Resolver, ShadowSource, WalkNoteKind, parse_roots,
};

/// Reads roots under `from` from the same relative path under `to`. Test-only: it maps Linux
/// fixture paths, which a real `ShadowMap` (drive-letter roots) cannot express, so these
/// tests cover the walk, not `ShadowMap`'s lookups.
#[derive(Debug, Clone)]
struct PrefixResolver {
    from: PathBuf,
    to: PathBuf,
}

impl PrefixResolver {
    fn new(from: impl Into<PathBuf>, to: impl Into<PathBuf>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
        }
    }
}

impl Resolver for PrefixResolver {
    fn root(&self, original: &Path) -> Option<PathBuf> {
        let rel = original.strip_prefix(&self.from).ok()?;
        Some(self.to.join(rel))
    }

    /// Only known if everything is mapped, like a drive whose volume was not captured.
    fn top(&self, original: &Path) -> Option<PathBuf> {
        self.root(original)
    }

    fn mounted_volume(&self, _: &Path) -> Option<PathBuf> {
        None
    }
}

/// The entries at and below `root`, without the directories above it.
fn within<O>(
    entries: Vec<hodd_repo::ReadSourceEntry<O>>,
    root: &Path,
) -> Vec<hodd_repo::ReadSourceEntry<O>> {
    let mut entries = entries;
    entries.retain(|entry| entry.path.starts_with(root));
    entries
}

/// What is recorded of a directory above a root depends on its own path only: not on which
/// root comes first, how that root is reached or whether it can be read.
#[test]
fn directories_above_roots_are_recorded_by_their_own_path() -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fix = hodd_test_fixture::TestDir::new()?;
    let p = fix.path().join("p");
    // Everything below `jump` is really in `other`, and has metadata there.
    fs::create_dir_all(fix.path().join("other/sub"))?;
    for name in ["other/sub/x", "other/sub/y"] {
        fs::write(fix.path().join(name), b"")?;
    }
    fs::create_dir_all(p.join("zone"))?;
    fs::write(p.join("zone/z"), b"")?;
    fs::write(p.join("a"), b"")?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o2751))?;
    std::os::unix::fs::symlink("../other", p.join("jump"))?;

    // (roots, entries, the first directory of each made-up stretch)
    let cases: [(&[&str], &[&str], &[&str]); 7] = [
        (&["/p/zone/z"], &["/p", "/p/zone", "/p/zone/z"], &[]),
        (
            &["/p/jump/sub/x", "/p/jump/sub/y", "/p/zone/z"],
            &[
                "/p",
                "/p/jump",
                "/p/jump/sub",
                "/p/jump/sub/x",
                "/p/jump/sub/y",
                "/p/zone",
                "/p/zone/z",
            ],
            &["/p/jump"],
        ),
        // The linked root fails, first or last, and so does one of two below the link.
        (
            &["/p/jump/sub/gone", "/p/zone/z"],
            &["/p", "/p/zone", "/p/zone/z"],
            &[],
        ),
        (
            &["/p/jump/sub/gone", "/p/jump/sub/y"],
            &["/p", "/p/jump", "/p/jump/sub", "/p/jump/sub/y"],
            &["/p/jump"],
        ),
        (
            &["/p/jump/sub/x", "/p/zone/gone"],
            &["/p", "/p/jump", "/p/jump/sub", "/p/jump/sub/x"],
            &["/p/jump"],
        ),
        (
            &["/p/a", "/other/sub"],
            &[
                "/other",
                "/other/sub",
                "/other/sub/x",
                "/other/sub/y",
                "/p",
                "/p/a",
            ],
            &[],
        ),
        (&["/p/gone", "/p/zone/gone"], &[], &[]),
    ];
    for (roots, expected, made_up) in cases {
        let (notes, sink) = notes();
        let source = ShadowSource::new(
            parse_roots(roots)?,
            PrefixResolver::new("/", fix.path()),
            ExcludeSet::compile(&ExcludeRules::default())?.0,
            sink,
        );
        let entries: Vec<_> = source.entries().filter_map(Result::ok).collect();
        let paths: Vec<_> = entries.iter().filter_map(|e| e.path.to_str()).collect();
        assert_eq!(paths, expected, "{roots:?}");
        for entry in &entries {
            let path = fix.path().join(entry.path.strip_prefix("/")?);
            let meta = &entry.node.meta;
            if entry.node.is_dir() && entry.path.starts_with("/p/jump") {
                // It must not look read, whatever is found there through the link.
                assert_eq!((meta.inode, meta.mtime), (0, None), "{entry:?}");
                assert_eq!(meta.mode, Some(0o755));
            } else {
                let found = path.metadata()?;
                assert_eq!(meta.inode, found.ino(), "{entry:?}");
                assert_eq!((meta.uid, meta.gid), (Some(found.uid()), Some(found.gid())));
                let mtime = meta.mtime.map(hodd_repo::jiff::Timestamp::as_second);
                assert_eq!(mtime, Some(found.mtime()));
            }
            if entry.path == Path::new("/p") {
                // Go's bits for a directory and for setgid above the permissions.
                assert_eq!(meta.mode, Some((1 << 31) | (1 << 22) | 0o751));
            }
        }
        let made_up: Vec<_> = made_up
            .iter()
            .map(|path| (WalkNoteKind::ParentSynthesised, Some(PathBuf::from(path))))
            .collect();
        assert_eq!(notes.kinds_and_paths(), made_up, "{roots:?}");
    }
    Ok(())
}

/// A directory above a root that cannot be looked up costs a warning, not the root.
#[test]
fn an_unreadable_directory_above_a_root_is_a_warning() -> anyhow::Result<()> {
    /// Reads the roots from one place and what is above them from another.
    #[derive(Debug)]
    struct Split(PathBuf, PathBuf);

    impl Resolver for Split {
        fn root(&self, original: &Path) -> Option<PathBuf> {
            Some(self.0.join(original.strip_prefix("/").ok()?))
        }
        fn top(&self, _: &Path) -> Option<PathBuf> {
            Some(self.1.clone())
        }
        fn mounted_volume(&self, _: &Path) -> Option<PathBuf> {
            None
        }
    }

    let fix = hodd_test_fixture::TestDir::new()?;
    let (data, above) = (fix.path().join("data"), fix.path().join("above"));
    fs::create_dir_all(data.join("a/b/c"))?;
    fs::create_dir_all(above.join("a"))?;
    let (notes, sink) = notes();
    let source = ShadowSource::new(
        parse_roots(&["/a/b/c"])?,
        Split(data, above),
        ExcludeSet::compile(&ExcludeRules::default())?.0,
        sink,
    );
    let entries = ok(source.entries().collect::<Result<Vec<_>, _>>())?;
    let read: Vec<_> = entries.iter().map(|e| e.node.meta.inode != 0).collect();
    assert_eq!(read, [true, false, true]);
    assert_eq!(
        notes.kinds_and_paths(),
        [(WalkNoteKind::ParentNotRead, Some("/a/b".into()))]
    );
    assert!(!WalkNoteKind::ParentNotRead.log_only());
    assert!(WalkNoteKind::ParentSynthesised.log_only());
    Ok(())
}

#[derive(Default)]
struct Notes(std::sync::Mutex<Vec<(WalkNoteKind, Option<PathBuf>, String)>>);

impl Notes {
    fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Every recorded note as `(kind, path)`, sorted.
    fn kinds_and_paths(&self) -> Vec<(WalkNoteKind, Option<PathBuf>)> {
        let mut all: Vec<_> = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(kind, path, _)| (*kind, path.clone()))
            .collect();
        all.sort();
        all
    }
}

impl NoteSink for Notes {
    fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((kind, path.map(Path::to_path_buf), detail.to_owned()));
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
    fs::write(r.join("data/a/1.txt"), b"one")?;
    fs::write(
        r.join("data/a/odd name \u{e6}\u{f8}\u{e5} \"q\".txt"),
        b"odd",
    )?;
    fs::write(r.join("data/A.txt"), b"upper")?;
    fs::write(r.join("data/b/big.bin"), vec![0u8; 2048])?;
    fs::write(r.join("data/marked/.nobackup"), b"")?;
    fs::write(r.join("data/marked/f"), b"f")?;
    fs::write(r.join("data/skipme/deep/f"), b"f")?;
    std::os::unix::fs::symlink("a/1.txt", r.join("data/link"))?;
    fs::write(r.join("other.txt"), b"other")?;
    Ok(d)
}

fn rules() -> ExcludeRules {
    ExcludeRules {
        presets: vec![],
        globs: vec![r"DATA\{SKIPME,discard}".into()],
        if_present: vec![".nobackup".into()],
        larger_than: Some(1024),
        system_globs: vec![],
        host_paths: Default::default(),
    }
}

fn source(fix: &Path) -> anyhow::Result<(ShadowSource<PrefixResolver>, Arc<Notes>)> {
    let roots = parse_roots(&["/orig/other.txt", "/orig/data"])?;
    let resolver = PrefixResolver::new("/orig", fix);
    let (notes, sink) = notes();
    let src = ShadowSource::new(roots, resolver, ExcludeSet::compile(&rules())?.0, sink);
    Ok((src, notes))
}

#[test]
fn walk_order_and_excludes() -> anyhow::Result<()> {
    let fix = fixture()?;
    let (src, notes) = source(fix.path())?;
    let paths = ok(src
        .entries()
        .map(|e| e.map(|e| (e.path.display().to_string(), e.node.node_type.to_string())))
        .collect::<Result<Vec<(String, String)>, _>>())?;
    let expect: Vec<(String, String)> = [
        ("/orig", "dir"),
        ("/orig/data", "dir"),
        ("/orig/data/A.txt", "file"),
        ("/orig/data/a", "dir"),
        ("/orig/data/a/1.txt", "file"),
        ("/orig/data/a/odd name \u{e6}\u{f8}\u{e5} \"q\".txt", "file"),
        ("/orig/data/b", "dir"),
        ("/orig/data/b/empty", "dir"),
        ("/orig/data/link", "symlink:a/1.txt"),
        ("/orig/other.txt", "file"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(paths, expect);
    // Each exclusion reports its effect once, at the excluded entry.
    let excluded = |kind, path: &str| (kind, Some(PathBuf::from(path)));
    assert_eq!(
        notes.kinds_and_paths(),
        vec![
            excluded(WalkNoteKind::ExcludedByGlob, "/orig/data/skipme"),
            excluded(WalkNoteKind::ExcludedByMarker, "/orig/data/marked"),
            excluded(WalkNoteKind::ExcludedBySize, "/orig/data/b/big.bin"),
            // The resolver knows nothing above `/orig`.
            excluded(WalkNoteKind::ParentSynthesised, "/"),
        ]
    );
    Ok(())
}

#[test]
fn missing_root_is_an_error_entry() -> anyhow::Result<()> {
    let fix = fixture()?;
    let roots = parse_roots(&["/orig/nope"])?;
    let src = ShadowSource::new(
        roots,
        PrefixResolver::new("/orig", fix.path()),
        ExcludeSet::compile(&ExcludeRules::default())?.0,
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
        ExcludeSet::compile(&ExcludeRules::default())?.0,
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
fn a_root_the_resolver_does_not_know_is_an_error() -> anyhow::Result<()> {
    let fix = fixture()?;
    let (notes, sink) = notes();
    let src = ShadowSource::new(
        parse_roots(&["/orig/data"])?,
        PrefixResolver::new("/elsewhere", fix.path()),
        ExcludeSet::compile(&ExcludeRules::default())?.0,
        sink,
    );
    let items: Vec<_> = src.entries().collect();
    assert_eq!(items.len(), 1);
    let Err(error) = &items[0] else {
        anyhow::bail!("the unknown root must be an error entry");
    };
    assert_eq!(error.path, Path::new("/orig/data"));
    assert!(error.error.display_log().contains("has no read path"));
    assert!(notes.is_empty());
    Ok(())
}

#[test]
fn roots_are_exempt_from_excludes_but_children_are_not() -> anyhow::Result<()> {
    let fix = fixture()?;
    fs::write(fix.path().join("data/.nobackup"), b"")?;
    let roots = parse_roots(&["/orig/data", "/orig/other.txt"])?;
    let (excludes, _) = ExcludeSet::compile(&ExcludeRules {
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
fn source_entries_keep_original_labels_and_open_mapped_files() -> anyhow::Result<()> {
    let fix = fixture()?;
    let (src, _) = source(fix.path())?;
    assert_eq!(
        src.roots(),
        [
            PathBuf::from("/orig/data"),
            PathBuf::from("/orig/other.txt")
        ]
    );

    let entries = ok(src.entries().collect::<Result<Vec<_>, _>>())?;
    let mut entries = within(entries, Path::new("/orig/data")).into_iter();
    let root = entries
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing directory root"))?;
    assert_eq!(root.path, Path::new("/orig/data"));
    assert!(root.node.is_dir());
    assert!(root.node.meta.mtime.is_some());
    assert_eq!(root.node.meta.atime, root.node.meta.mtime);

    let file = entries
        .find(|entry| entry.path == Path::new("/orig/data/a/1.txt"))
        .ok_or_else(|| anyhow::anyhow!("missing file entry"))?;
    assert_eq!(file.node.meta.size, 3);
    assert_ne!(file.node.meta.inode, 0);
    assert!(file.node.meta.mtime.is_some());
    assert_eq!(file.node.meta.atime, file.node.meta.mtime);
    let open = file
        .open
        .ok_or_else(|| anyhow::anyhow!("missing file opener"))?;
    let mut bytes = Vec::new();
    ok(open.open())?.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"one");
    Ok(())
}

/// ACLs are extended attributes on Linux, so both are recorded alike. Links are read
/// themselves, not through to their target.
#[cfg(target_os = "linux")]
#[test]
fn extended_attributes_are_recorded() -> anyhow::Result<()> {
    use hodd_test_fixture::xattr;
    use std::os::unix::fs::MetadataExt as _;

    let fix = hodd_test_fixture::TestDir::new()?;
    let root = fix.path().join("root");
    let file = root.join("file");
    fs::create_dir(&root)?;
    fs::write(&file, b"content")?;
    std::os::unix::fs::symlink("file", root.join("link"))?;
    // The kernel refuses an ACL for an id the user namespace of the test does not map.
    let acl = xattr::acl_for_user(root.metadata()?.uid());
    xattr::set(&root, b"system.posix_acl_default", &acl)?;
    xattr::set(&file, b"system.posix_acl_access", &acl)?;
    xattr::set(&file, b"user.empty", b"")?;
    xattr::set(&file, b"user.raw-\xff", b"raw value")?;

    let label = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 fixture path"))?;
    let (notes, sink) = notes();
    let src = ShadowSource::new(
        parse_roots(&[label])?,
        hodd_source::LiveResolver,
        ExcludeSet::compile(&ExcludeRules::default())?.0,
        sink,
    );
    let entries = within(ok(src.entries().collect::<Result<Vec<_>, _>>())?, &root);
    let [root_entry, file_entry, link_entry] = entries.as_slice() else {
        anyhow::bail!("expected the root, the file and the link");
    };
    let value = |entry: &hodd_repo::ReadSourceEntry<_>, name: &str| {
        entry
            .node
            .meta
            .extended_attributes
            .iter()
            .find(|ea| ea.name == name)
            .and_then(|ea| ea.value.clone())
    };
    assert_eq!(
        value(root_entry, "system.posix_acl_default"),
        Some(acl.clone())
    );
    assert_eq!(value(file_entry, "system.posix_acl_access"), Some(acl));
    assert_eq!(value(file_entry, "user.empty"), Some(Vec::new()));
    assert!(value(link_entry, "user.empty").is_none());
    let names: Vec<_> = file_entry
        .node
        .meta
        .extended_attributes
        .iter()
        .map(|ea| ea.name.as_str())
        // The host labels files by itself where SELinux is on.
        .filter(|name| *name != "security.selinux")
        .collect();
    assert_eq!(names, ["user.empty", "system.posix_acl_access"]);
    assert_eq!(
        file_entry.node.generic_attributes[hodd_source::EXTENDED_ATTRIBUTES].get(),
        r#"{"attributes":[{"name":"dXNlci5yYXct/w==","value":"cmF3IHZhbHVl"}]}"#
    );
    assert!(root_entry.node.generic_attributes.is_empty());
    assert_eq!(
        notes.kinds_and_paths(),
        [(WalkNoteKind::ExtendedAttributesNotRestorable, Some(file))]
    );
    Ok(())
}

/// A file capability is an extended attribute too. An ordinary user's restore stops at the
/// first attribute it may not set, so the capability comes after the others.
#[cfg(target_os = "linux")]
#[test]
fn a_file_capability_is_recorded_last() -> anyhow::Result<()> {
    use hodd_test_fixture::xattr;
    use std::os::unix::fs::MetadataExt as _;

    let fix = hodd_test_fixture::TestDir::new()?;
    let file = fix.path().join("file");
    fs::write(&file, b"content")?;
    let acl = xattr::acl_for_user(file.metadata()?.uid());
    xattr::set(&file, b"system.posix_acl_access", &acl)?;
    xattr::set(&file, b"user.note", b"kept")?;
    if !xattr::file_capability(&file)? {
        return Ok(());
    }
    let label = file
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 fixture path"))?;
    let src = ShadowSource::new(
        parse_roots(&[label])?,
        hodd_source::LiveResolver,
        ExcludeSet::compile(&ExcludeRules::default())?.0,
        notes().1,
    );
    let entries = within(ok(src.entries().collect::<Result<Vec<_>, _>>())?, &file);
    let [entry] = entries.as_slice() else {
        anyhow::bail!("expected one file");
    };
    let names: Vec<_> = entry
        .node
        .meta
        .extended_attributes
        .iter()
        .map(|ea| ea.name.as_str())
        // The host labels files by itself where SELinux is on.
        .filter(|name| *name != "security.selinux")
        .collect();
    assert_eq!(
        names,
        [
            "user.note",
            "system.posix_acl_access",
            "security.capability"
        ]
    );
    Ok(())
}
