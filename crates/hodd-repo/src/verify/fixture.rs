use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use hodd_test_fixture::interop::Restic;
use serde::Deserialize;

use crate::blob::BlobId;
use crate::{
    BlobType, DataId, FileType, ReadBackend, TreeId,
    backend::{
        decrypt::DecryptReadBackend,
        node::{Metadata, Node, NodeType},
    },
    blob::tree::{StoredTree, Tree},
    chunker::DataChunker,
    crypto::hasher::hash,
    index::{GlobalIndex, read_first},
    jiff::Timestamp,
    repofile::{
        configfile::constants::{DEFAULT_CHUNK_MAX_SIZE, DEFAULT_CHUNK_MIN_SIZE},
        snapshotfile::SnapshotFile,
    },
};

use super::{
    Fault, GateStatus, Handoff, Harness, Probe, Source,
    storage::{Blobs, Locations},
};

/// Go's `os.ModeDir`: production unix nodes carry the Go type bits above the permissions
/// (`hodd_source::mode`), so the fixture's directory nodes do too.
const GO_MODE_DIR: u32 = 1 << 31;

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) node: Node,
    pub(super) content: Option<Bytes>,
    /// What a stock restic restore must reproduce, kept apart from `node` so the restore
    /// comparison does not lean on hodd-repo's node model.
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "read by the unix restore comparison")
    )]
    stat: Stat,
}

/// The metadata of a fixture entry as it is on disk. The manifest also states modes and
/// mtimes, but only for the generator's own files, and for the benchmark's records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    permissions: u32,
    mtime: (i64, i64),
    uid: u32,
    gid: u32,
}

#[derive(Deserialize)]
struct Manifest {
    planned_edit_files: usize,
}

pub(super) struct Fixture {
    entries: Vec<Entry>,
    order: Vec<Handoff>,
    planned_edits: usize,
}

fn generate(work: &Path, args: &[&str]) -> Result<()> {
    let recipes = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benches/fixtures");
    let status = Command::new("python3")
        .arg(recipes.join("backup-v1.py"))
        .args(args)
        .current_dir(work)
        .status()
        .context("launch Python 3.11+ fixture generator")?;
    ensure!(status.success(), "fixture generator exited with {status}");
    Ok(())
}

impl Fixture {
    pub(super) fn prepare(work: &Path, count: usize) -> Result<Self> {
        Self::prepare_recipe(work, "small-v1.json", count, "0")?;
        Self::load(work)
    }

    pub(super) fn prepare_chunked(work: &Path) -> Result<Self> {
        // The mixed file exceeds the default maximum chunk size. The zero file
        // cuts twice at the minimum and ends with a short partial chunk.
        Self::prepare_recipe(work, "large-mixed-v1.json", 1, "9")?;
        // The escaped name sorts before ASCII in serialized form and after it
        // when decoded. Exercise the latter through tree comparison and restore.
        #[cfg(unix)]
        let zero_name = {
            use std::os::unix::ffi::OsStrExt;
            OsStr::from_bytes(b"\xffzeros")
        };
        #[cfg(not(unix))]
        let zero_name = OsStr::new("zeros");
        let zeros = work.join("source").join(zero_name);
        fs::write(&zeros, vec![0; 2 * DEFAULT_CHUNK_MIN_SIZE + 17])?;
        // The generator's mtimes are whole seconds. A microsecond is fine enough to catch a
        // lost fraction, and some file systems store nothing finer.
        let fractional = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_000);
        fs::File::options()
            .write(true)
            .open(&zeros)?
            .set_modified(fractional)?;
        let stored = fs::metadata(&zeros)?.modified()?;
        ensure!(
            stored == fractional,
            "the scratch file system stored mtime {stored:?} for {fractional:?}"
        );
        fs::write(work.join("source/empty"), b"")?;
        Self::load(work)
    }

    fn prepare_recipe(work: &Path, recipe: &str, count: usize, mib: &str) -> Result<()> {
        let recipes = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benches/fixtures");
        let recipe = recipes.join(recipe);
        generate(
            work,
            &[
                "prepare",
                recipe.to_str().context("non-Unicode recipe path")?,
                ".",
                "fixture.toml",
                &count.to_string(),
                mib,
            ],
        )
    }

    fn load(work: &Path) -> Result<Self> {
        let manifest: Manifest = serde_json::from_slice(&fs::read(work.join("fixture.json"))?)?;
        let mut fixture = Self {
            entries: Vec::new(),
            order: Vec::new(),
            planned_edits: manifest.planned_edit_files,
        };
        fixture.walk(work, Path::new("source"))?;
        Ok(fixture)
    }

    /// Take the entry at `path` and all below it as they are on disk.
    ///
    /// This is a plain `stat`, not hodd's walker, so a case proves that the archiver keeps
    /// the metadata it is given. The interop tests of the hodd crate compare what the real
    /// walker captures with what stock restic restores.
    fn walk(&mut self, work: &Path, path: &Path) -> Result<()> {
        let name = path.file_name().context("fixture entry has no name")?;
        let physical = work.join(path);
        let meta = fs::symlink_metadata(&physical)?;
        let dir = meta.is_dir();
        ensure!(
            dir || meta.is_file(),
            "{} is neither a file nor a directory",
            path.display()
        );
        let content = if dir {
            None
        } else {
            let content = Bytes::from(fs::read(&physical)?);
            ensure!(
                content.len() as u64 == meta.len(),
                "{} changed while it was read",
                path.display()
            );
            Some(content)
        };
        let stat = stat(&meta);
        // Go has its own bits for these, which the nodes here do not map.
        ensure!(
            stat.permissions & 0o7000 == 0,
            "{} has special mode bits: {:o}",
            path.display(),
            stat.permissions
        );
        let node = Node::new_node(
            name,
            if dir { NodeType::Dir } else { NodeType::File },
            Metadata {
                mode: Some(if dir {
                    GO_MODE_DIR | stat.permissions
                } else {
                    stat.permissions
                }),
                mtime: Some(Timestamp::new(stat.mtime.0, i32::try_from(stat.mtime.1)?)?),
                uid: Some(stat.uid),
                gid: Some(stat.gid),
                size: if dir { 0 } else { meta.len() },
                ..Metadata::default()
            },
        );
        self.entries.push(Entry {
            path: path.to_path_buf(),
            node,
            content,
            stat,
        });
        if dir {
            self.order.push(Handoff::Enter(path.to_path_buf()));
            let mut children = fs::read_dir(physical)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            children.sort_unstable();
            for child in children {
                self.walk(work, &path.join(child))?;
            }
            self.order.push(Handoff::Leave);
        } else {
            self.order.push(Handoff::File(path.to_path_buf()));
        }
        Ok(())
    }

    pub(super) fn first_file(&self) -> Result<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.content.is_some())
            .context("fixture has no files")
    }

    pub(super) fn first_payloads(&self, count: usize) -> Result<Vec<Bytes>> {
        let files: Vec<_> = self
            .entries
            .iter()
            .filter_map(|entry| entry.content.clone())
            .take(count)
            .collect();
        ensure!(files.len() == count, "fixture has too few files");
        Ok(files)
    }

    pub(super) fn source(&self, fault: Fault, gate_status: Option<Arc<GateStatus>>) -> Source {
        Source {
            entries: self.entries.clone(),
            fault,
            opens: Arc::default(),
            probe: Arc::new(gate_status.map_or_else(Probe::default, Probe::with_gate_status)),
        }
    }

    pub(super) fn check_order(&self, observed: &[Handoff]) -> Result<()> {
        for (position, (actual, expected)) in observed.iter().zip(&self.order).enumerate() {
            ensure!(
                actual == expected,
                "tree item {position}: expected {expected:?}, got {actual:?}"
            );
        }
        ensure!(
            observed.len() == self.order.len(),
            "wrong number of tree handoffs"
        );
        Ok(())
    }

    pub(super) fn verify(
        &self,
        harness: &Harness,
        snapshot: &SnapshotFile,
        skipped: bool,
        previous: &Blobs,
    ) -> Result<()> {
        let (_, limit) = harness
            .store
            .list_with_size(FileType::Snapshot)?
            .into_iter()
            .find(|(id, _)| id == &*snapshot.id)
            .context("snapshot was not published")?;
        let persisted = harness
            .backend
            .get_file_at_most::<SnapshotFile>(&snapshot.id, limit)?;
        ensure!(
            persisted.tree == snapshot.tree,
            "published snapshot root changed"
        );

        let (collector, locations) = super::storage::read_index(&harness.backend)?;
        // Before any collector collapses them: each blob is indexed exactly once.
        for ((tpe, id), copies) in &locations {
            ensure!(
                copies.len() == 1,
                "{tpe:?} blob {id} is indexed {} times: {copies:?}",
                copies.len()
            );
        }
        let index = GlobalIndex::new_from_index(collector.into_index());
        let mut expected_blobs = Blobs::new();
        let skip_path = skipped
            .then(|| self.first_file().map(|entry| &entry.path))
            .transpose()?;
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for entry in &self.entries {
            if Some(&entry.path) != skip_path {
                let parent = entry.path.parent().context("fixture path has no parent")?;
                children.entry(parent).or_default().push(entry);
            }
        }
        let root = check_tree(
            harness,
            &harness.config.chunker().for_backup()?,
            &index,
            &locations,
            &children,
            Path::new(""),
            &mut expected_blobs,
        )?;
        ensure!(
            persisted.tree == root,
            "snapshot points to a different root tree"
        );
        expected_blobs.extend(previous);
        let actual_blobs: Blobs = locations.keys().copied().collect();
        ensure!(
            actual_blobs == expected_blobs,
            "blob ID set differs (missing {}, unexpected {})",
            expected_blobs.difference(&actual_blobs).count(),
            actual_blobs.difference(&expected_blobs).count()
        );
        self.check_restic(harness, snapshot, skip_path)
    }

    /// Stock restic must accept the repository and restore this exact snapshot to the
    /// fixture's plaintext, permissions, mtimes and owners, with no path missing or extra.
    fn check_restic(
        &self,
        harness: &Harness,
        snapshot: &SnapshotFile,
        skip_path: Option<&PathBuf>,
    ) -> Result<()> {
        let restic = Restic::new(harness.path.as_os_str(), &harness.password_file)?;
        _ = restic.run(&["check", "--read-data"])?;
        let target = harness.path.with_extension("restored");
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        let id = snapshot.id.to_hex();
        _ = restic.run(&[
            OsStr::new("restore"),
            OsStr::new(id.as_str()),
            OsStr::new("--target"),
            target.as_os_str(),
        ])?;
        let expected: BTreeMap<&Path, &Entry> = self
            .entries
            .iter()
            .filter(|entry| Some(&entry.path) != skip_path)
            .map(|entry| (entry.path.as_path(), entry))
            .collect();
        let mut restored = 0;
        compare_restored(&target, Path::new(""), &expected, &mut restored)?;
        ensure!(
            restored == expected.len(),
            "stock restic restored {restored} of {} fixture entries",
            expected.len()
        );
        fs::remove_dir_all(&target)?;
        Ok(())
    }

    pub(super) fn check_incremental(
        &self,
        harness: &Harness,
        parent: &SnapshotFile,
        work: &Path,
    ) -> Result<()> {
        let (_, locations) = super::storage::read_index(&harness.backend)?;
        let previous = locations.into_keys().collect();
        fs::create_dir_all(work.join("state"))?;
        fs::write(
            work.join("state/status.json"),
            serde_json::to_vec(&serde_json::json!({
                "snapshot_id": parent.id,
            }))?,
        )?;
        generate(work, &["mutate", "."])?;
        let edited = Self::load(work)?;
        let source = edited.source(Fault::None, None);
        let (outcome, _) = harness.archive(&source, Some(parent))?;
        let snapshot = outcome?;
        ensure!(
            snapshot.parent == Some(parent.id),
            "incremental backup did not record the seed as its parent"
        );
        ensure!(
            self.entries.len() == edited.entries.len()
                && self
                    .entries
                    .iter()
                    .zip(&edited.entries)
                    .all(|(old, new)| old.path == new.path
                        && old.content.is_some() == new.content.is_some()),
            "fixture edits added, removed or replaced an entry"
        );
        let expected_opens: BTreeSet<_> = self
            .entries
            .iter()
            .zip(&edited.entries)
            .filter(|(old, new)| old.content != new.content)
            .map(|(_, new)| new.path.clone())
            .collect();
        ensure!(
            expected_opens.len() == self.planned_edits && !expected_opens.is_empty(),
            "fixture edits did not match recipe"
        );
        ensure!(
            *source
                .opens
                .lock()
                .map_err(|_| anyhow::anyhow!("source open tracker poisoned"))?
                == expected_opens,
            "incremental backup opened a different set of files than the edited files"
        );
        let summary = snapshot
            .summary
            .as_ref()
            .context("incremental summary missing")?;
        ensure!(
            summary.files_changed == expected_opens.len() as u64
                && summary.files_unmodified
                    == (self
                        .entries
                        .iter()
                        .filter(|entry| entry.content.is_some())
                        .count()
                        - expected_opens.len()) as u64,
            "incremental summary does not account for changed and reused files"
        );
        edited.verify(harness, &snapshot, false, &previous)
    }
}

#[cfg(unix)]
fn stat(meta: &fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        permissions: meta.mode() & 0o7777,
        mtime: (meta.mtime(), meta.mtime_nsec()),
        uid: meta.uid(),
        gid: meta.gid(),
    }
}

/// Only lets the module compile: the verifier needs Linux.
#[cfg(not(unix))]
fn stat(_: &fs::Metadata) -> Stat {
    Stat {
        permissions: 0,
        mtime: (0, 0),
        uid: 0,
        gid: 0,
    }
}

/// Walk what stock restic restored under `root`, matching every entry to the fixture
/// without following symlinks, and count the entries seen.
#[cfg(unix)]
fn compare_restored(
    root: &Path,
    relative: &Path,
    expected: &BTreeMap<&Path, &Entry>,
    seen: &mut usize,
) -> Result<()> {
    for child in fs::read_dir(root.join(relative))? {
        let path = relative.join(child?.file_name());
        let entry = expected
            .get(path.as_path())
            .with_context(|| format!("stock restic restored unexpected {}", path.display()))?;
        let meta = fs::symlink_metadata(root.join(&path))?;
        *seen += 1;
        if let Some(content) = &entry.content {
            ensure!(
                meta.file_type().is_file(),
                "{} restored as {:?}, not a file",
                path.display(),
                meta.file_type()
            );
            ensure!(
                fs::read(root.join(&path))? == *content,
                "stock restic restored wrong bytes at {}",
                path.display()
            );
        } else {
            ensure!(
                meta.file_type().is_dir(),
                "{} restored as {:?}, not a directory",
                path.display(),
                meta.file_type()
            );
            compare_restored(root, &path, expected, seen)?;
        }
        let restored = stat(&meta);
        ensure!(
            restored == entry.stat,
            "stock restic restored {restored:?} at {}, expected {:?}",
            path.display(),
            entry.stat
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn compare_restored(_: &Path, _: &Path, _: &BTreeMap<&Path, &Entry>, _: &mut usize) -> Result<()> {
    anyhow::bail!("the restore comparison reads unix permissions")
}

fn check_tree(
    harness: &Harness,
    chunker: &DataChunker,
    index: &GlobalIndex,
    locations: &Locations,
    children: &BTreeMap<&Path, Vec<&Entry>>,
    path: &Path,
    blobs: &mut Blobs,
) -> Result<TreeId> {
    let mut nodes = Vec::new();
    for entry in children.get(path).into_iter().flatten() {
        let mut node = entry.node.clone();
        if let Some(content) = &entry.content {
            node.content = Some(check_file_chunks(
                harness, chunker, locations, entry, content, blobs,
            )?);
        } else {
            node.subtree = Some(check_tree(
                harness,
                chunker,
                index,
                locations,
                children,
                &entry.path,
                blobs,
            )?);
        }
        nodes.push(node);
    }
    nodes.sort_by_cached_key(|node| node.name_bytes().into_owned());
    let expected = Tree { nodes };
    let (_, id) = expected.serialize()?;
    // The id is the hash of the expected bytes, so loading it proves the stored order.
    let actual = StoredTree::from_backend(&harness.backend, index, id)
        .with_context(|| format!("expected tree at {}", path.display()))?;
    ensure!(
        actual.rejected().is_empty()
            && actual.nodes().len() == expected.nodes.len()
            && expected
                .nodes
                .iter()
                .all(|node| actual.get(&node.name()) == Some(node)),
        "tree nodes differ at {}",
        path.display()
    );
    _ = blobs.insert((BlobType::Tree, BlobId::from(*id)));
    Ok(id)
}

fn check_file_chunks(
    harness: &Harness,
    chunker: &DataChunker,
    locations: &Locations,
    entry: &Entry,
    content: &[u8],
    blobs: &mut Blobs,
) -> Result<Vec<DataId>> {
    let min = chunker.zero_chunk_len();
    let mut ids = Vec::new();
    let mut check_chunk = |chunk: &[u8]| -> Result<()> {
        // Hash the plaintext even for zero chunks, independently of the archive's shortcut.
        let hash = hash(chunk);
        let id = BlobId::from(hash);
        if blobs.insert((BlobType::Data, id)) {
            let copies = locations
                .get(&(BlobType::Data, id))
                .map_or(&[][..], Vec::as_slice);
            let stored = read_first(&harness.backend, copies, &id)
                .with_context(|| format!("missing file blob at {}", entry.path.display()))??;
            ensure!(
                stored.as_ref() == chunk,
                "wrong chunk bytes at {}",
                entry.path.display()
            );
        }
        ids.push(DataId::from(hash));
        Ok(())
    };
    if content.len() < min || content.iter().all(|&byte| byte == 0) {
        // Below the minimum there is only a partial chunk. A zero run always cuts
        // at the minimum, so the reference can derive these IDs without the chunker.
        for chunk in content.chunks(min) {
            check_chunk(chunk)?;
        }
    } else {
        let mut remaining = content;
        for chunk in chunker.chunks(Cursor::new(content), content.len()) {
            let chunk = chunk?;
            let (expected, rest) = remaining
                .split_at_checked(chunk.len())
                .context("chunker consumed more bytes than the fixture contains")?;
            ensure!(
                !expected.is_empty(),
                "empty chunk at {}",
                entry.path.display()
            );
            check_chunk(expected)?;
            remaining = rest;
        }
        ensure!(
            remaining.is_empty(),
            "chunker left unread fixture bytes at {}",
            entry.path.display()
        );
    }
    // The harness always uses the default maximum. A shared chunker regression
    // must not turn the oversized mixed fixture into a single-blob test.
    ensure!(
        content.len() <= DEFAULT_CHUNK_MAX_SIZE || ids.len() > 1,
        "oversized fixture file did not split at {}",
        entry.path.display()
    );
    Ok(ids)
}
