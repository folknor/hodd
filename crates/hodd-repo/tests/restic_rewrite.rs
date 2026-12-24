//! Stock restic must encode every tree hodd writes to the bytes hodd wrote.
//!
//! `restic rewrite` decodes each tree, encodes it again and refuses the snapshot if the id
//! differs. Without that, nobody can remove a file from a hodd snapshot. `repair snapshots`
//! skips the check and instead replaces a healthy snapshot whose trees it spells otherwise.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Cursor,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use hodd_repo::{
    BackupDiagnostics, BackupOptions, ConfigOptions, Credentials, KeyOptions, ReadSource,
    ReadSourceEntry, ReadSourceError, Repository, RepositoryOptions, SnapshotOptions, SourceStage,
    backends::LocalBackend,
    jiff::Timestamp,
    repofile::{ExtendedAttribute, Metadata, Node, NodeType, SnapshotFile},
};
use hodd_test_fixture::{TestDir, interop::Restic};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

const ROOT: &str = "/ancestor/data";
const WINDOWS_TREE: &str = include_str!("fixtures/restic_windows_tree.json");

type Entry = (PathBuf, Node, Option<Vec<u8>>);

struct Source {
    roots: [PathBuf; 1],
    entries: Vec<Entry>,
}

impl ReadSource for Source {
    type Open = Cursor<Vec<u8>>;
    type Iter =
        Box<dyn Iterator<Item = Result<ReadSourceEntry<Self::Open>, ReadSourceError>> + Send>;

    fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    fn entries(&self) -> Self::Iter {
        let entries = self.entries.clone().into_iter();
        Box::new(entries.map(|(path, node, content)| {
            Ok(ReadSourceEntry {
                path,
                node,
                open: content.map(Cursor::new),
            })
        }))
    }
}

struct NoDiagnostics;

impl BackupDiagnostics for NoDiagnostics {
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

fn add(entries: &mut Vec<Entry>, dir: &str, name: &OsStr, node_type: NodeType, meta: Metadata) {
    let node = Node::new_node(name, node_type, meta);
    entries.push((Path::new(dir).join(name), node, None));
}

fn add_file(entries: &mut Vec<Entry>, dir: &str, name: &str, mut node: Node, content: &[u8]) {
    node.meta.size = content.len() as u64;
    entries.push((Path::new(dir).join(name), node, Some(content.to_vec())));
}

/// Every code point a name can hold. No file is behind them, so they are not files.
fn add_names(entries: &mut Vec<Entry>, dir: &str) {
    let points: Vec<char> = ('\u{1}'..=char::MAX).filter(|&c| c != '/').collect();
    for chunk in points.chunks(1000) {
        let name: String = chunk.iter().collect();
        add(
            entries,
            dir,
            name.as_ref(),
            NodeType::Fifo,
            Metadata::default(),
        );
    }
    for name in [&b"raw \xff\xfe"[..], b"cut \xe2\x82", b"wtf-8 \xed\xa0\x80"] {
        let name = OsStr::from_bytes(name);
        add(entries, dir, name, NodeType::Fifo, Metadata::default());
    }
}

fn add_types(entries: &mut Vec<Entry>, dir: &str) -> Result<()> {
    let mut number = 0;
    let mut add = |node_type, meta| {
        number += 1;
        add(entries, dir, format!("n{number}").as_ref(), node_type, meta);
    };
    for target in [
        &b""[..],
        b"plain",
        b"<a>&b \"\\ \x01\x08\x0b\x0c\n\r\t\x7f",
        "\u{85}\u{a0}\u{200d}\u{2028}\u{2029}\u{fffd}\u{1f600}".as_bytes(),
        b"raw \xff\xfe",
        b"cut \xe2\x82",
        b"wtf-8 \xed\xa0\x80",
    ] {
        let link = NodeType::from_link(Path::new(OsStr::from_bytes(target)));
        add(link, Metadata::default());
    }
    for device in [0, 7] {
        add(NodeType::Dev { device }, Metadata::default());
        add(NodeType::Chardev { device }, Metadata::default());
    }
    add(NodeType::Socket, Metadata::default());
    for time in [
        "-009999-02-03T04:05:06Z",
        "-000004-02-29T00:00:00Z",
        "0000-01-01T00:00:00Z",
        "0001-01-01T00:00:00Z",
        "1969-12-31T23:59:59.999999999Z",
        "2024-01-02T03:04:05Z",
        "2024-01-02T03:04:05.120Z",
        "9999-12-30T22:00:00.999999999Z",
    ] {
        let time: Timestamp = time.parse()?;
        let meta = Metadata {
            mode: Some(0),
            mtime: Some(time),
            atime: None,
            ctime: Some(time),
            uid: Some(1),
            gid: None,
            user: Some("<user>\u{2028}".into()),
            group: Some(String::new()),
            inode: 1,
            device_id: 2,
            size: 0,
            links: 3,
            extended_attributes: vec![
                ExtendedAttribute {
                    name: "user.<&>\u{2029}\u{1}\u{7f}".into(),
                    value: Some(vec![0xfb, 0xff]),
                },
                ExtendedAttribute {
                    name: "user.empty".into(),
                    value: Some(Vec::new()),
                },
                ExtendedAttribute {
                    name: "user.none".into(),
                    value: None,
                },
            ],
        };
        add(
            NodeType::from_link(Path::new("all fields")),
            Metadata::clone(&meta),
        );
        add(NodeType::Chardev { device: 9 }, meta);
    }
    Ok(())
}

/// Nodes with Windows metadata, and generic attribute values of any shape.
fn add_generic(entries: &mut Vec<Entry>, dir: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Tree {
        nodes: Vec<Node>,
    }

    let tree: Tree = serde_json::from_str(WINDOWS_TREE)?;
    for mut node in tree.nodes.into_iter().filter(Node::is_file) {
        node.content = None;
        let name = node.name.clone();
        add_file(entries, dir, &name, node, b"windows");
    }
    let mut node = Node::new_node("shapes".as_ref(), NodeType::Fifo, Metadata::default());
    for (key, value) in [
        ("&", r#"{ "z" : 1e+00,  "a": "\u0061 \" { x }" , "a":[ ] }"#),
        ("A", "\"<b> & \u{2028} \u{fffd} \\u003c\""),
        ("windows.\u{e9}", "[1,\n\t2]"),
    ] {
        _ = node
            .generic_attributes
            .insert(key.into(), RawValue::from_string(value.into())?);
    }
    entries.push((Path::new(dir).join("shapes"), node, None));
    Ok(())
}

fn source() -> Result<Source> {
    let mut entries = Vec::new();
    let dir = |entries: &mut Vec<Entry>, path: &str| {
        let name = Path::new(path).file_name().unwrap_or_default().to_owned();
        let node = Node::new_node(&name, NodeType::Dir, Metadata::default());
        entries.push((PathBuf::from(path), node, None));
    };
    let file = |name: &str| Node::new_node(name.as_ref(), NodeType::File, Metadata::default());
    dir(&mut entries, ROOT);
    add_file(&mut entries, ROOT, "empty", file("empty"), b"");
    add_file(&mut entries, ROOT, "keep", file("keep"), b"kept");
    add_file(&mut entries, ROOT, "secret", file("secret"), b"removed");
    let sub = |name: &str| format!("{ROOT}/{name}");
    dir(&mut entries, &sub("empty-dir"));
    dir(&mut entries, &sub("generic"));
    add_generic(&mut entries, &sub("generic"))?;
    dir(&mut entries, &sub("names"));
    add_names(&mut entries, &sub("names"));
    dir(&mut entries, &sub("types"));
    add_types(&mut entries, &sub("types"))?;
    Ok(Source {
        roots: [PathBuf::from(ROOT)],
        entries,
    })
}

struct Fixture {
    _dir: TestDir,
    backend: Arc<LocalBackend>,
    restic: Restic,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = TestDir::new()?;
        let (path, password) = (dir.path().join("repo"), dir.path().join("pw"));
        fs::write(&password, b"secret\n")?;
        let backend = Arc::new(LocalBackend::new(
            path.to_str().context("non-Unicode fixture path")?,
        ));
        _ = Repository::new(&RepositoryOptions::default(), backend.clone()).init(
            "secret",
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
        fs::create_dir_all(path.join("locks"))?;
        Ok(Self {
            backend,
            restic: Restic::new(path.into_os_string(), password)?,
            _dir: dir,
        })
    }

    fn back_up(&self, source: &Source, parent: Option<&SnapshotFile>) -> Result<SnapshotFile> {
        let (snapshot, _) = Repository::new(&RepositoryOptions::default(), self.backend.clone())
            .open(&Credentials::password("secret"))?
            .to_indexed_ids()?
            .archive_with_parent_outcome(
                &BackupOptions::default(),
                parent,
                source,
                SnapshotOptions::default()
                    .host("interop".to_owned())
                    .to_snapshot()?,
                &NoDiagnostics,
            )?;
        Ok(snapshot)
    }

    fn json(&self, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_slice(&self.restic.run(args)?.stdout)?)
    }

    fn nodes(&self, id: &str) -> Result<Vec<Value>> {
        let tree = self.json(&["cat", "tree", &format!("{id}:{ROOT}")])?;
        Ok(tree["nodes"].as_array().context("tree nodes")?.clone())
    }
}

#[test]
fn stock_restic_rewrites_hodd_trees_and_finds_nothing_to_repair() -> Result<()> {
    let fixture = Fixture::new()?;
    let snapshot = fixture.back_up(&source()?, None)?;
    let id = snapshot.id.to_hex().as_str().to_owned();
    _ = fixture.restic.run(&["check", "--read-data"])?;

    let repair = fixture
        .restic
        .run(&["repair", "snapshots", "--dry-run", &id])?;
    let report = String::from_utf8(repair.stdout)?;
    ensure!(
        report.contains("no snapshots would be modified"),
        "{report}"
    );

    let secret: OsString = format!("{ROOT}/secret").into();
    _ = fixture.restic.run(&[
        OsStr::new("rewrite"),
        OsStr::new("--exclude"),
        &secret,
        OsStr::new(&id),
    ])?;
    let snapshots = fixture.json(&["snapshots", "--json"])?;
    let rewritten = snapshots
        .as_array()
        .context("snapshots")?
        .iter()
        .find(|other| other["id"] != id.as_str())
        .and_then(|other| other["id"].as_str())
        .context("restic saved no rewritten snapshot")?;
    let mut expected = fixture.nodes(&id)?;
    let before = expected.len();
    expected.retain(|node| node["name"] != "secret");
    assert_eq!(expected.len(), before - 1);
    assert_eq!(fixture.nodes(rewritten)?, expected);
    Ok(())
}

/// The trees spell a missing timestamp as a date. It must still read as missing, or every
/// file without one is read again by each backup.
#[test]
fn a_file_without_timestamps_matches_its_parent() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = source()?;
    let first = fixture.back_up(&source, None)?;
    let second = fixture.back_up(&source, Some(&first))?;
    let summary = second.summary.context("summary")?;
    assert_eq!(first.tree, second.tree);
    // Two entries each at the dates that do not survive: both before the year 0, and the
    // one that stands for no date.
    assert_eq!((summary.files_new, summary.files_changed), (0, 6));
    Ok(())
}
