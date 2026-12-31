//! The walk of a real directory through a repository and back, on Linux and Windows alike: what
//! is stored is what the walk gave, and a later backup opens the files that changed and no other.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use anyhow::Context;
use hodd_repo::{
    BackupDiagnostics, BackupOptions, ConfigOptions, Credentials, KeyOptions, ReadSource,
    ReadSourceEntry, ReadSourceError, ReadSourceOpen, Repository, RepositoryOptions, RusticResult,
    SnapshotOptions, SourceStage,
    backends::LocalBackend,
    repofile::{Node, SnapshotFile},
};
use hodd_source::{
    BackupFile, ExcludeRules, ExcludeSet, LiveResolver, NoteSink, ShadowSource, ShadowWalk,
    WalkNoteKind, parse_roots,
};

type Opened = Arc<Mutex<Vec<PathBuf>>>;

/// The production walk, recording each file whose content is opened.
struct Recording {
    source: ShadowSource<LiveResolver>,
    opened: Opened,
}

struct RecordedFile {
    path: PathBuf,
    file: BackupFile,
    opened: Opened,
}

struct RecordedWalk {
    walk: ShadowWalk<LiveResolver>,
    opened: Opened,
}

impl ReadSourceOpen for RecordedFile {
    type Reader = <BackupFile as ReadSourceOpen>::Reader;

    fn open(self) -> RusticResult<Self::Reader> {
        self.opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.path);
        self.file.open()
    }
}

impl Iterator for RecordedWalk {
    type Item = Result<ReadSourceEntry<RecordedFile>, ReadSourceError>;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.walk.next()?;
        Some(entry.map(|entry| ReadSourceEntry {
            open: entry.open.map(|file| RecordedFile {
                path: entry.path.clone(),
                file,
                opened: Arc::clone(&self.opened),
            }),
            path: entry.path,
            node: entry.node,
        }))
    }
}

impl ReadSource for Recording {
    type Open = RecordedFile;
    type Iter = RecordedWalk;

    fn roots(&self) -> &[PathBuf] {
        self.source.roots()
    }

    fn entries(&self) -> Self::Iter {
        RecordedWalk {
            walk: self.source.entries(),
            opened: Arc::clone(&self.opened),
        }
    }
}

/// No entry of the fixture gives cause for a diagnostic. Notes depend on the host, such as on
/// the rights to read a security descriptor, and are not what is tested here.
struct Silent;

impl NoteSink for Silent {
    fn note(&self, _: WalkNoteKind, _: Option<&Path>, _: &str) {}
}

impl BackupDiagnostics for Silent {
    fn source_error(&self, path: &Path, _: SourceStage, message: &str) {
        panic!("{}: {message}", path.display());
    }

    fn file_size_changed(&self, path: &Path, _: u64, _: u64) {
        panic!("{}: size changed", path.display());
    }

    fn index_length_mismatch(&self, path: &Path, mismatch: &hodd_repo::IndexLengthMismatch) {
        panic!("{}: {mismatch}", path.display());
    }

    fn parent_tree_undecodable(&self, path: &Path, id: hodd_repo::TreeId, message: &str) {
        panic!("{}: parent tree {id}: {message}", path.display());
    }
}

struct Fixture {
    root: PathBuf,
    backend: Arc<LocalBackend>,
    _dir: hodd_test_fixture::TestDir,
}

/// One backup: its snapshot, the walked nodes with the content the archive gave them, and the
/// files it opened.
struct Backup {
    snapshot: SnapshotFile,
    nodes: BTreeMap<PathBuf, Node>,
    opened: Vec<PathBuf>,
}

impl Fixture {
    fn source(&self) -> anyhow::Result<Recording> {
        let label = self.root.to_str().context("non-Unicode fixture path")?;
        Ok(Recording {
            source: ShadowSource::new(
                parse_roots(&[label])?,
                LiveResolver,
                ExcludeSet::compile(&ExcludeRules::default())?.0,
                Arc::new(Silent),
            ),
            opened: Opened::default(),
        })
    }

    /// Backs the root up and reads every walked entry back from the repository.
    fn back_up(&self, parent: Option<&SnapshotFile>) -> anyhow::Result<Backup> {
        let open = || {
            Repository::new(
                &RepositoryOptions::default(),
                Arc::<LocalBackend>::clone(&self.backend),
            )
            .open(&Credentials::password("test"))?
            .to_indexed_ids()
        };
        let source = self.source()?;
        let snapshot = open()?.archive(
            &BackupOptions::default(),
            parent,
            &source,
            SnapshotOptions::default().to_snapshot()?,
            &Silent,
        )?;
        assert_eq!(snapshot.parent, parent.map(|parent| parent.id));

        let repo = open()?;
        let mut nodes = BTreeMap::new();
        for entry in self.source()?.entries() {
            let entry = entry.map_err(|err| anyhow::anyhow!("{err:?}"))?;
            // Other tests change the directories above the root meanwhile.
            if !entry.path.starts_with(&source.roots()[0]) {
                continue;
            }
            let path = entry.path.to_str().context("non-Unicode path")?;
            let stored = repo.node_from_snapshot_and_path(&snapshot, path)??;
            // The archive adds only what the content and the children are.
            let mut walked = entry.node;
            walked.content.clone_from(&stored.content);
            walked.subtree = stored.subtree;
            // Windows has no numeric owners. The tree format has no way to say so, and like
            // restic hodd writes zeros.
            if cfg!(windows) {
                assert_eq!((walked.meta.uid, walked.meta.gid), (None, None), "{path}");
                (walked.meta.uid, walked.meta.gid) = (Some(0), Some(0));
            }
            assert_eq!(stored, walked, "{path}");
            assert_eq!(stored.content.is_some(), stored.is_file(), "{path}");
            assert_eq!(stored.subtree.is_some(), stored.is_dir(), "{path}");
            let relative = entry.path.strip_prefix(&source.roots()[0])?;
            assert!(nodes.insert(relative.to_path_buf(), stored).is_none());
        }
        // Nothing is stored that the walk did not give.
        let mut stored = BTreeSet::from([PathBuf::new()]);
        let mut dirs = vec![(PathBuf::new(), nodes[Path::new("")].subtree)];
        while let Some((dir, tree)) = dirs.pop() {
            let tree = repo.get_tree(&tree.context("directory without a tree")?)?;
            assert!(tree.rejected().is_empty());
            for node in tree.nodes() {
                let path = dir.join(node.name());
                if node.is_dir() {
                    dirs.push((path.clone(), node.subtree));
                }
                assert!(stored.insert(path));
            }
        }
        assert!(stored.iter().eq(nodes.keys()), "{stored:?}");

        let mut opened =
            std::mem::take(&mut *source.opened.lock().unwrap_or_else(PoisonError::into_inner));
        for path in &mut opened {
            *path = path.strip_prefix(&source.roots()[0])?.to_path_buf();
        }
        opened.sort();
        Ok(Backup {
            snapshot,
            nodes,
            opened,
        })
    }
}

/// Asserts the ids of the stored content: each small file is one blob, named by its SHA-256.
fn assert_content(backup: &Backup, expected: &[(&str, &str)]) -> anyhow::Result<()> {
    for (name, id) in expected {
        let node = &backup.nodes[Path::new(name)];
        assert_eq!(
            serde_json::to_value(&node.content)?,
            serde_json::json!([id]),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn a_later_backup_opens_exactly_the_changed_files() -> anyhow::Result<()> {
    const KEPT: (&str, &str) = (
        "sub/kept",
        "d81053642fed03af9755fa0ac682d89d2430e7d0003aee70b1abec68293dd160",
    );
    const BEFORE: [(&str, &str); 3] = [
        (
            "grown",
            "f9b0078b5df596d2ea19010c001bbd009e651de2c57e8fb7e355f31eb9d3f739",
        ),
        (
            "edited",
            "e44dcc0f7f02f42b878fd132de40a0f0b4629539f593d9291abda51eb532c1cf",
        ),
        (
            "replaced",
            "65892be10983370462badce4d0fa9c9dee0cf6f5173e07f5ea53d763c818b826",
        ),
    ];
    const AFTER: [(&str, &str); 3] = [
        (
            "grown",
            "178a5b6a25fbfeb5e88220fee8cc7e1a09a5e9e2674040f5ebe16bd04c9eae3f",
        ),
        (
            "edited",
            "7cffd3d35f39f329ba948a44a7b98b48e2aaaf42300f89c4b14102d2586f843f",
        ),
        (
            "replaced",
            "ab9fe1fbb729c0d4e5963c9e2a7e4a86014b1442566bac140ef53d913b1b85a6",
        ),
    ];

    let dir = hodd_test_fixture::TestDir::new()?;
    let repo = dir.path().join("repo");
    let backend = Arc::new(LocalBackend::new(repo.to_str().context("repository path")?));
    let _ = Repository::new(
        &RepositoryOptions::default(),
        Arc::<LocalBackend>::clone(&backend),
    )
    .init("test", &KeyOptions::default(), &ConfigOptions::default())?;
    let root = dir.path().join("root");
    fs::create_dir_all(root.join("sub/empty-dir"))?;
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // A write that leaves the size and the modification time alone, as some programs do.
    let write = |name: &str, content: &[u8]| -> anyhow::Result<()> {
        fs::write(root.join(name), content)?;
        File::options()
            .write(true)
            .open(root.join(name))?
            .set_times(FileTimes::new().set_modified(time))?;
        Ok(())
    };
    write("sub/kept", b"never touched")?;
    write("sub/empty", b"")?;
    write("grown", b"short")?;
    write("edited", b"same size: a")?;
    write("replaced", b"the original")?;
    let fixture = Fixture {
        root: root.clone(),
        backend,
        _dir: dir,
    };

    let first = fixture.back_up(None)?;
    let paths: BTreeSet<_> = first.nodes.keys().map(PathBuf::as_path).collect();
    let all = [
        "",
        "edited",
        "grown",
        "replaced",
        "sub",
        "sub/empty",
        "sub/empty-dir",
        "sub/kept",
    ];
    assert_eq!(paths, all.iter().map(Path::new).collect());
    let files = ["edited", "grown", "replaced", "sub/empty", "sub/kept"];
    assert_eq!(first.opened, files.map(PathBuf::from));
    assert_content(&first, &BEFORE)?;
    assert_content(&first, &[KEPT])?;
    // What a later backup tells files apart by.
    for (path, node) in &first.nodes {
        let meta = &node.meta;
        assert!(meta.mtime.is_some() && meta.ctime.is_some(), "{path:?}");
        assert!(meta.inode != 0 && meta.device_id != 0, "{path:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let found = root.join(path).symlink_metadata()?;
            assert_eq!((meta.inode, meta.device_id), (found.ino(), found.dev()));
            let ctime = meta.ctime.context("ctime")?;
            assert_eq!(ctime.as_second(), found.ctime(), "{path:?}");
            assert_eq!(i64::from(ctime.subsec_nanosecond()), found.ctime_nsec());
        }
    }

    let second = fixture.back_up(Some(&first.snapshot))?;
    assert!(second.opened.is_empty(), "{:?}", second.opened);
    let subtree = |run: &Backup| run.nodes[Path::new("")].subtree;
    assert_eq!(subtree(&second), subtree(&first));
    let summary = second.snapshot.summary.as_ref().context("summary")?;
    let counts = (summary.files_new, summary.files_changed);
    assert_eq!((counts, summary.files_unmodified), ((0, 0), 5));

    write("grown", b"longer than before")?;
    write("edited", b"same size: b")?;
    // The original stays, so its file id cannot be used again.
    fs::rename(root.join("replaced"), root.with_file_name("moved-away"))?;
    write("replaced", b"its follower")?;
    for name in ["edited", "replaced"] {
        let (meta, before) = (root.join(name).metadata()?, &first.nodes[Path::new(name)]);
        assert_eq!((meta.len(), meta.modified()?), (before.meta.size, time));
    }

    let third = fixture.back_up(Some(&second.snapshot))?;
    // Only its change time tells the edited file from the one before.
    let [before, after] = [&first, &third].map(|run| &run.nodes[Path::new("edited")].meta);
    assert_eq!((before.inode, before.mtime), (after.inode, after.mtime));
    assert_ne!(before.ctime, after.ctime);
    assert_eq!(
        third.opened,
        ["edited", "grown", "replaced"].map(PathBuf::from)
    );
    assert_content(&third, &AFTER)?;
    assert_content(&third, &[KEPT])?;
    let summary = third.snapshot.summary.as_ref().context("summary")?;
    let counts = (summary.files_new, summary.files_changed);
    assert_eq!((counts, summary.files_unmodified), ((0, 3), 2));
    Ok(())
}
