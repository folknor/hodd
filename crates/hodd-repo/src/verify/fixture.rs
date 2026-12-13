use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::Deserialize;

use crate::{
    BlobId, BlobType, DataId, FileType, ReadBackend, TreeId,
    backend::{
        decrypt::DecryptReadBackend,
        node::{Metadata, Node, NodeType},
    },
    blob::tree::Tree,
    crypto::hasher::hash,
    index::{GlobalIndex, read_first},
    jiff::Timestamp,
    repofile::snapshotfile::SnapshotFile,
};

use super::{
    Fault, Handoff, Harness, Source,
    storage::{Blobs, Locations},
};

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) node: Node,
    pub(super) content: Option<Bytes>,
}

#[derive(Deserialize)]
struct Manifest {
    mtime_unix: i64,
    file_mode: String,
    directory_mode: String,
    planned_edit_files: usize,
    mutation: Option<Mutation>,
}

#[derive(Deserialize)]
struct Mutation {
    mtime_unix: i64,
    regions: Vec<(usize, usize, usize)>,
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
        let recipes = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benches/fixtures");
        let recipe = recipes.join("small-v1.json");
        generate(
            work,
            &[
                "prepare",
                recipe.to_str().context("non-Unicode recipe path")?,
                ".",
                "fixture.toml",
                &count.to_string(),
                "0",
            ],
        )?;
        Self::load(work)
    }

    fn load(work: &Path) -> Result<Self> {
        let manifest: Manifest = serde_json::from_slice(&fs::read(work.join("fixture.json"))?)?;
        let mut fixture = Self {
            entries: Vec::new(),
            order: Vec::new(),
            planned_edits: manifest.planned_edit_files,
        };
        fixture.walk(work, Path::new("source"), &manifest)?;
        Ok(fixture)
    }

    fn walk(&mut self, work: &Path, path: &Path, manifest: &Manifest) -> Result<()> {
        let name = path.file_name().context("fixture entry has no name")?;
        let physical = work.join(path);
        let dir = physical.is_dir();
        let mode = if dir {
            &manifest.directory_mode
        } else {
            &manifest.file_mode
        };
        let mut mtime = manifest.mtime_unix;
        let content = if dir {
            None
        } else {
            if let Some(mutation) = &manifest.mutation {
                let number: usize = name
                    .to_str()
                    .context("non-Unicode fixture entry")?
                    .strip_prefix('f')
                    .context("unexpected fixture filename")?
                    .parse()?;
                if mutation
                    .regions
                    .iter()
                    .any(|&(edited, _, _)| edited == number)
                {
                    mtime = mutation.mtime_unix;
                }
            }
            Some(Bytes::from(fs::read(&physical)?))
        };
        let node = Node::new_node(
            name,
            if dir { NodeType::Dir } else { NodeType::File },
            Metadata {
                mode: Some(u32::from_str_radix(mode, 8)?),
                mtime: Some(Timestamp::from_second(mtime)?),
                size: content.as_ref().map_or(0, |content| content.len() as u64),
                ..Metadata::default()
            },
        );
        self.entries.push(Entry {
            path: path.to_path_buf(),
            node,
            content,
        });
        if dir {
            self.order.push(Handoff::Enter(path.to_path_buf()));
            let mut children = fs::read_dir(physical)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            children.sort_unstable();
            for child in children {
                self.walk(work, &path.join(child), manifest)?;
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

    pub(super) fn source(&self, fault: Fault) -> Source {
        Source {
            entries: self.entries.clone(),
            fault,
            opens: Arc::default(),
            probe: Arc::default(),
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
        let source = edited.source(Fault::None);
        let snapshot = harness.archive(&source, Some(parent))??;
        ensure!(
            snapshot.parent == Some(parent.id),
            "incremental backup did not record the seed as its parent"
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

fn check_tree(
    harness: &Harness,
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
            ensure!(
                content.len() < harness.config.chunker().zero_chunk_len(),
                "fixture file is larger than one chunk"
            );
            let hash = hash(content);
            let id = BlobId::from(hash);
            if blobs.insert((BlobType::Data, id)) {
                let copies = locations
                    .get(&(BlobType::Data, id))
                    .map_or(&[][..], Vec::as_slice);
                let stored = read_first(&harness.backend, copies, &id)
                    .with_context(|| format!("missing file blob at {}", entry.path.display()))??;
                ensure!(
                    stored == *content,
                    "wrong bytes at {}",
                    entry.path.display()
                );
            }
            node.content = Some(vec![DataId::from(hash)]);
        } else {
            node.subtree = Some(check_tree(
                harness,
                index,
                locations,
                children,
                &entry.path,
                blobs,
            )?);
        }
        nodes.push(node);
    }
    nodes.sort_by_key(|node| node.name().into_owned());
    let expected = Tree { nodes };
    let (_, id) = expected.serialize()?;
    let actual = Tree::from_backend(&harness.backend, index, id)
        .with_context(|| format!("expected tree at {}", path.display()))?;
    ensure!(
        actual.nodes == expected.nodes,
        "tree nodes differ at {}",
        path.display()
    );
    _ = blobs.insert((BlobType::Tree, BlobId::from(*id)));
    Ok(id)
}
