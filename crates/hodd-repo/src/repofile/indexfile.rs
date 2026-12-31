use crate::blob::BlobLocation;
use std::{cmp::Ordering, num::NonZeroU32};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    backend::FileType,
    blob::{BlobId, BlobType},
    repofile::{RepoFile, impl_repoid, packfile::PackHeaderRef},
};

use super::packfile::PackId;

impl_repoid!(IndexId, FileType::Index);

/// Index files describe index information about multiple `pack` files.
///
/// They are usually stored in the repository under `/index/<ID>`
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub(crate) struct IndexFile {
    /// which other index files are superseded by this (not actively used)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Vec<IndexId>>,
    /// Index information about used packs
    pub packs: Vec<IndexPack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Index information about unused packs which are already marked for deletion
    pub packs_to_delete: Vec<IndexPack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Index information about packs which are marked for recovery
    pub packs_to_recover: Vec<IndexPack>,
}

impl RepoFile for IndexFile {
    /// The [`FileType`] associated with the [`IndexFile`]
    const TYPE: FileType = FileType::Index;
    type Id = IndexId;
}

impl IndexFile {
    #[must_use]
    /// the total count of all packs (marked or unmarked)
    pub(crate) fn len(&self) -> usize {
        self.packs.len() + self.packs_to_delete.len() + self.packs_to_recover.len()
    }

    #[must_use]
    /// returns whether the index contains no packs (marked or unmarked) at all
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add a new pack to the index file
    ///
    /// # Arguments
    ///
    /// * `p` - The pack to add
    pub(crate) fn add(&mut self, p: IndexPack) {
        self.packs.push(p);
    }
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
/// Index information about a `pack`
pub(crate) struct IndexPack {
    /// pack Id
    pub id: PackId,
    /// Index information about contained blobs
    pub blobs: Vec<IndexBlob>,
    #[serde(default, with = "crate::repofile::optional_timestamp")]
    /// The pack creation time or time when the pack was marked for deletion
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<Timestamp>,
    /// The pack size
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u32>,
}

impl IndexPack {
    /// Add a new blob to the pack
    ///
    /// # Arguments
    ///
    /// * `id` - The blob id
    /// * `tpe` - The blob type
    /// * `offset` - The blob offset within the pack
    /// * `length` - The blob length within the pack
    /// * `uncompressed_length` - The blob uncompressed length within the pack
    pub(crate) fn add(
        &mut self,
        id: BlobId,
        tpe: BlobType,
        offset: u32,
        length: u32,
        uncompressed_length: Option<NonZeroU32>,
    ) {
        self.blobs.push(IndexBlob {
            id,
            tpe,
            location: BlobLocation {
                offset,
                length,
                uncompressed_length,
            },
        });
    }

    /// Calculate the pack size from the contained blobs
    #[must_use]
    pub(crate) fn pack_size(&self) -> u32 {
        self.size.unwrap_or_else(|| {
            // Pack files use u32 offsets and sizes. Keep a malformed index sum from wrapping
            // when this legacy API narrows the wide calculation for the pack sizer.
            u32::try_from(PackHeaderRef::from_index_pack(self).pack_size()).unwrap_or(u32::MAX)
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq, Copy)]
#[serde(from = "BlobRecord", into = "BlobRecord")]
/// Index information about a `blob`
pub(crate) struct IndexBlob {
    /// Blob Id
    pub id: BlobId,
    /// Type of the blob
    pub tpe: BlobType,
    /// Location of the blob within the `pack` file
    pub location: BlobLocation,
}

/// An [`IndexBlob`] as an index file states it, with the location's fields beside the id.
///
/// `#[serde(flatten)]` on the location would say the same, but it buffers every record and
/// made parsing an index file about a third slower.
#[derive(Serialize, Deserialize)]
struct BlobRecord {
    id: BlobId,
    #[serde(rename = "type")]
    tpe: BlobType,
    offset: u32,
    length: u32,
    /// Left out for an uncompressed blob, as restic does. `null`, which hodd used to write,
    /// is refused by the index decoder in restic's development tree. When reading, a
    /// missing field, `null` and 0 all mean uncompressed.
    #[serde(skip_serializing_if = "Option::is_none")]
    uncompressed_length: Option<u32>,
}

impl From<BlobRecord> for IndexBlob {
    fn from(record: BlobRecord) -> Self {
        Self {
            id: record.id,
            tpe: record.tpe,
            location: BlobLocation {
                offset: record.offset,
                length: record.length,
                uncompressed_length: record.uncompressed_length.and_then(NonZeroU32::new),
            },
        }
    }
}

impl From<IndexBlob> for BlobRecord {
    fn from(blob: IndexBlob) -> Self {
        Self {
            id: blob.id,
            tpe: blob.tpe,
            offset: blob.location.offset,
            length: blob.location.length,
            uncompressed_length: blob.location.uncompressed_length.map(NonZeroU32::get),
        }
    }
}

impl PartialOrd<Self> for IndexBlob {
    /// Compare by offset, stored length, uncompressed length, type, then id.
    ///
    /// # Arguments
    ///
    /// * `other` - The other blob to compare to
    ///
    /// # Returns
    ///
    /// The ordering of the two blobs
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IndexBlob {
    /// Compare by offset, stored length, uncompressed length, type, then id.
    ///
    /// # Arguments
    ///
    /// * `other` - The other blob to compare to
    ///
    /// # Returns
    ///
    /// The ordering of the two blobs
    fn cmp(&self, other: &Self) -> Ordering {
        self.location
            .offset
            .cmp(&other.location.offset)
            .then_with(|| self.location.length.cmp(&other.location.length))
            .then_with(|| {
                self.location
                    .uncompressed_length
                    .cmp(&other.location.uncompressed_length)
            })
            .then_with(|| self.tpe.cmp(&other.tpe))
            .then_with(|| self.id.cmp(&other.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_null_or_zero_uncompressed_length_is_uncompressed() -> anyhow::Result<()> {
        let id = BlobId::default().to_hex().to_string();
        let base = serde_json::json!({"id": id, "type": "tree", "offset": 1, "length": 40});
        for (value, expected) in [
            (None, None),
            (Some(serde_json::Value::Null), None),
            (Some(0.into()), None),
            (Some(80.into()), NonZeroU32::new(80)),
        ] {
            let mut json = base.clone();
            if let Some(value) = value {
                json["uncompressed_length"] = value;
            }
            let blob: IndexBlob = serde_json::from_str(&json.to_string())?;
            assert_eq!(blob.location.uncompressed_length, expected, "{json}");
            let written = serde_json::to_value(blob)?;
            assert_eq!(
                written.get("uncompressed_length"),
                expected.map(|n| n.get().into()).as_ref(),
                "{json}"
            );
        }
        let mut json = base;
        json["uncompressed_length"] = (1_u64 << 32).into();
        assert!(serde_json::from_str::<IndexBlob>(&json.to_string()).is_err());
        Ok(())
    }

    /// The bytes of a record decide the index file's id, and restic reads them.
    #[test]
    fn a_blob_record_is_one_flat_object() -> anyhow::Result<()> {
        let id = BlobId::default().to_hex().to_string();
        let head = format!(r#"{{"id":"{id}","type":"tree","offset":1,"length":40"#);
        for record in [
            format!("{head}}}"),
            format!(r#"{head},"uncompressed_length":80}}"#),
        ] {
            let blob: IndexBlob = serde_json::from_str(&record)?;
            assert_eq!(serde_json::to_string(&blob)?, record);
        }
        let read = |rest: &str| serde_json::from_str::<IndexBlob>(&format!("{head}{rest}}}"));
        assert_eq!(read(r#","new":{"offset":[2]}"#)?, read("")?);
        assert!(read(r#","offset":1"#).is_err());
        assert!(read(r#","uncompressed_length":null,"uncompressed_length":80"#).is_err());
        assert!(
            serde_json::from_str::<IndexBlob>(&format!(
                r#"{{"id":"{id}","type":"tree","offset":1}}"#
            ))
            .is_err()
        );
        Ok(())
    }

    /// Older hodd builds wrote `null` for uncompressed blobs. Stock restic reads that up to
    /// 0.20.0, and its development tree refuses it when built with Go 1.27. If this fails after the pinned restic
    /// changed, repositories with such indexes need the rebuild shown here, by the old
    /// restic, before the new one can be used (docs/maintenance.md). The pin covers the official
    /// binary only: which decoder a restic has also depends on the Go release it is built with.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn restic_reads_null_lengths_and_a_rebuild_removes_them() -> anyhow::Result<()> {
        use anyhow::Context;
        use serde_json::Value;

        use crate::{
            Credentials, ReadBackend, Repository, RepositoryOptions, WriteBackend,
            backend::decrypt::{DecryptReadBackend, DecryptWriteBackend},
            backends::LocalBackend,
        };

        let dir = hodd_test_fixture::TestDir::new()?;
        let path = dir.path().join("repo");
        let password = dir.path().join("password");
        let source = dir.path().join("source");
        std::fs::write(&password, "test\n")?;
        std::fs::write(&source, "uncompressed")?;
        let restic = hodd_test_fixture::interop::Restic::new(&path, &password)?;
        _ = restic.run(&["init"])?;
        let source = source.to_str().context("UTF-8 path")?;
        _ = restic.run(&["backup", "--compression", "off", source])?;
        // Restic's word for the file type is the name of its directory.
        let index_word = FileType::Index.dirname();
        // The field of every blob in every index, `None` where it is missing.
        let lengths = || -> anyhow::Result<Vec<Option<Value>>> {
            let ids = String::from_utf8(restic.run(&["list", index_word])?.stdout)?;
            let mut found = Vec::new();
            for id in ids.lines() {
                let index: Value =
                    serde_json::from_slice(&restic.run(&["cat", index_word, id])?.stdout)?;
                for pack in index["packs"].as_array().context("packs")? {
                    for blob in pack["blobs"].as_array().context("blobs")? {
                        found.push(blob.get("uncompressed_length").cloned());
                    }
                }
            }
            Ok(found)
        };

        let open = || {
            Repository::new(
                &RepositoryOptions::default(),
                std::sync::Arc::new(LocalBackend::new(&path)),
            )
            .open(&Credentials::password("test"))
        };
        let repo = open()?;
        let be = repo.dbe();
        for (id, size) in be.list_with_size(FileType::Index)? {
            let data = be.read_encrypted_full(FileType::Index, &id, size)?;
            let mut index: Value = serde_json::from_slice(&data)?;
            for pack in index["packs"].as_array_mut().context("packs")? {
                for blob in pack["blobs"].as_array_mut().context("blobs")? {
                    // Restic compresses the trees all the same.
                    if blob.get("uncompressed_length").is_none() {
                        blob["uncompressed_length"] = Value::Null;
                    }
                }
            }
            _ = be.hash_write_full(FileType::Index, &serde_json::to_vec(&index)?)?;
            be.remove(FileType::Index, &id)?;
        }
        let written = lengths()?;
        assert!(written.contains(&Some(Value::Null)));
        assert!(!written.contains(&None));

        // `check` decodes the index, which `cat` does not.
        _ = restic.run(&["check", "--read-data"])?;
        _ = open()?.to_indexed_ids()?;
        _ = restic.run(&["repair", index_word, "--read-all-packs"])?;
        let rebuilt = lengths()?;
        assert_eq!(rebuilt.len(), written.len());
        assert!(rebuilt.contains(&None));
        assert!(!rebuilt.contains(&Some(Value::Null)));
        _ = restic.run(&["check", "--read-data"])?;
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod wrong_lengths {
        use std::{
            collections::BTreeSet,
            io::Cursor,
            path::{Path, PathBuf},
            sync::{Arc, LazyLock},
        };

        use anyhow::Context;
        use hodd_test_fixture::{TestDir, interop::Restic};

        use super::*;
        use crate::{
            BackupOptions, ByteSize, ConfigOptions, Credentials, IndexLengthMismatch,
            IndexedIdsStatus, KeyOptions, ReadSource, ReadSourceEntry, ReadSourceError, Repository,
            RepositoryOptions, SnapshotOptions, WriteBackend,
            backend::decrypt::{DecryptReadBackend, DecryptWriteBackend, ListedFile},
            backends::LocalBackend,
            crypto::hasher::hash,
            diagnostics::Recorded,
            repofile::{Node, NodeType, SnapshotFile, configfile::Chunker},
        };

        const CHUNK: u32 = 16 * 1024;

        fn chunk(byte: u8) -> Vec<u8> {
            vec![byte; CHUNK as usize]
        }

        /// Files below `/src`, by name.
        struct Files(Vec<(&'static str, Vec<u8>)>);

        impl ReadSource for Files {
            type Open = Cursor<Vec<u8>>;
            type Iter = std::vec::IntoIter<Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

            fn roots(&self) -> &[PathBuf] {
                static ROOT: LazyLock<[PathBuf; 1]> = LazyLock::new(|| ["/src".into()]);
                &ROOT[..]
            }

            fn entries(&self) -> Self::Iter {
                let root = &self.roots()[0];
                let mut entries = ReadSourceEntry::synthesised_directories(root);
                // Restic gives a restored file the owner in its node.
                let owner = entries[0].node.meta.clone();
                entries.extend(self.0.iter().map(|(name, content)| {
                    let mut meta = owner.clone();
                    meta.mode = Some(0o600);
                    meta.size = content.len() as u64;
                    ReadSourceEntry {
                        path: root.join(name),
                        node: Node::new_node(name.as_ref(), NodeType::File, meta),
                        open: Some(Cursor::new(content.clone())),
                    }
                }));
                entries.into_iter().map(Ok).collect::<Vec<_>>().into_iter()
            }
        }

        type Indexed = Repository<IndexedIdsStatus>;

        struct Fixture {
            dir: TestDir,
            backend: Arc<LocalBackend>,
            restic: Restic,
        }

        impl Fixture {
            /// A repository with chunks of a fixed size.
            fn new() -> anyhow::Result<Self> {
                let dir = TestDir::new()?;
                let path = dir.path().join("repo");
                let password = dir.path().join("password");
                std::fs::write(&password, "test\n")?;
                let backend = Arc::new(LocalBackend::new(&path));
                let config = ConfigOptions {
                    set_chunker: Some(Chunker::FixedSize),
                    set_chunk_size: Some(ByteSize::kib(16)),
                    ..ConfigOptions::default()
                };
                _ = Repository::new(&RepositoryOptions::default(), backend.clone()).init(
                    "test",
                    &KeyOptions::cheap_kdf(),
                    &config,
                )?;
                // Restic wants to write its locks there.
                std::fs::create_dir_all(path.join("locks"))?;
                Ok(Self {
                    backend,
                    restic: Restic::new(&path, &password)?,
                    dir,
                })
            }

            fn open(&self) -> anyhow::Result<Indexed> {
                let repo = Repository::new(&RepositoryOptions::default(), self.backend.clone());
                Ok(repo
                    .open(&Credentials::password("test"))?
                    .to_indexed_ids()?)
            }

            fn indexes(&self) -> anyhow::Result<Vec<(IndexId, IndexFile)>> {
                let mut indexes = Vec::new();
                for listed in self.open()?.dbe().stream_all::<IndexFile>()? {
                    let ListedFile::Read(id, index) = listed? else {
                        anyhow::bail!("expected a readable index");
                    };
                    indexes.push((id, index));
                }
                Ok(indexes)
            }

            /// The lengths the index states for `id`, one for each pack that has it.
            fn lengths(&self, id: BlobId) -> anyhow::Result<Vec<Option<u32>>> {
                let mut packs = BTreeSet::new();
                let mut lengths = Vec::new();
                for pack in self
                    .indexes()?
                    .into_iter()
                    .flat_map(|(_, index)| index.packs)
                {
                    for blob in pack.blobs.iter().filter(|blob| blob.id == id) {
                        assert!(packs.insert(pack.id), "twice in one pack");
                        lengths.push(blob.location.uncompressed_length.map(NonZeroU32::get));
                    }
                }
                lengths.sort_unstable();
                Ok(lengths)
            }

            /// Makes one index entry of each of `ids` say a byte too much.
            fn falsify(&self, ids: [BlobId; 2]) -> anyhow::Result<()> {
                let repo = self.open()?;
                let mut wrong = BTreeSet::new();
                for (index_id, mut index) in self.indexes()? {
                    for blob in index.packs.iter_mut().flat_map(|pack| &mut pack.blobs) {
                        if ids.contains(&blob.id) && wrong.insert(blob.id) {
                            blob.location.uncompressed_length = NonZeroU32::new(CHUNK + 1);
                        }
                    }
                    // An index file that did not change keeps its name.
                    if repo.dbe().save_file(&index)? != *index_id {
                        repo.dbe().remove(FileType::Index, &index_id)?;
                    }
                }
                Ok(())
            }

            fn restore(&self, snapshot: &SnapshotFile, target: &str) -> anyhow::Result<PathBuf> {
                let target = self.dir.path().join(target);
                let id = format!("{}:/src", snapshot.id.to_hex().as_str());
                let to = target.to_str().context("UTF-8 path")?;
                _ = self.restic.run(&["restore", &id, "--target", to])?;
                Ok(target)
            }
        }

        /// Backs up without a parent, so every file is read.
        fn back_up(
            repo: &Indexed,
            files: &[(&'static str, &Vec<u8>)],
        ) -> anyhow::Result<(SnapshotFile, Vec<(PathBuf, IndexLengthMismatch)>)> {
            let files = files
                .iter()
                .map(|&(name, content)| (name, content.clone()))
                .collect();
            let diagnostics = Recorded::default();
            let snapshot = repo.archive(
                &BackupOptions::default(),
                None,
                &Files(files),
                SnapshotOptions::default().to_snapshot()?,
                &diagnostics,
            )?;
            assert_eq!(diagnostics.source_errors(), []);
            let mut found = std::mem::take(&mut *diagnostics.length_mismatches.lock().unwrap());
            found.sort_by(|a, b| a.0.cmp(&b.0));
            Ok((snapshot, found))
        }

        /// The procedure docs/maintenance.md gives for a backup's warning about chunk lengths.
        /// Only the index is wrong here: the pack headers, which the repair reads, are right.
        #[test]
        fn a_rebuilt_index_ends_the_reports() -> anyhow::Result<()> {
            let single = [chunk(b'a'), chunk(b'b')].concat();
            let double = [chunk(b'c'), chunk(b'd')].concat();
            let in_one_pack = BlobId::from(hash(&chunk(b'a')));
            let in_two_packs = BlobId::from(hash(&chunk(b'c')));
            let fixture = Fixture::new()?;

            // Neither of two backups at the same time knows the other's packs, so both store
            // the file.
            let (one, other) = (fixture.open()?, fixture.open()?);
            _ = back_up(&one, &[("double", &double)])?;
            _ = back_up(&other, &[("double", &double)])?;
            let both = [("double", &double), ("single", &single)];
            let (first, found) = back_up(&fixture.open()?, &both)?;
            assert_eq!(found, []);
            assert_eq!(fixture.lengths(in_one_pack)?, [Some(CHUNK)]);
            assert_eq!(fixture.lengths(in_two_packs)?, [Some(CHUNK); 2]);

            fixture.falsify([in_one_pack, in_two_packs])?;
            assert_eq!(fixture.lengths(in_one_pack)?, [Some(CHUNK + 1)]);
            assert_eq!(
                fixture.lengths(in_two_packs)?,
                [Some(CHUNK), Some(CHUNK + 1)]
            );

            // What the warning says of restores, apart from the repair: restic reports success
            // and puts the second chunk a byte too far. If another restic does better, the
            // guide should say for which versions this holds.
            let restored = std::fs::read(fixture.restore(&first, "before")?.join("single"))?;
            let shifted = [chunk(b'a'), vec![0], chunk(b'b')].concat();
            assert!(restored == shifted, "{} bytes", restored.len());

            let (second, found) = back_up(&fixture.open()?, &both)?;
            let found: Vec<_> = found
                .iter()
                .map(|(path, m)| {
                    let indexed = m.indexed.map(NonZeroU32::get);
                    (path.as_path(), m.chunks, m.offset, m.length, indexed)
                })
                .collect();
            let length = u64::from(CHUNK);
            assert_eq!(
                found,
                [
                    (Path::new("/src/double"), 1, 0, length, None),
                    (Path::new("/src/single"), 1, 0, length, Some(CHUNK + 1)),
                ]
            );

            let repair = ["repair", FileType::Index.dirname(), "--read-all-packs"];
            _ = fixture.restic.run(&repair)?;
            assert_eq!(fixture.lengths(in_one_pack)?, [Some(CHUNK)]);
            assert_eq!(fixture.lengths(in_two_packs)?, [Some(CHUNK); 2]);
            let (third, found) = back_up(&fixture.open()?, &both)?;
            assert_eq!(found, []);
            for (snapshot, target) in [(&first, "first"), (&second, "second"), (&third, "third")] {
                assert_eq!(snapshot.tree, first.tree);
                let target = fixture.restore(snapshot, target)?;
                assert!(std::fs::read(target.join("single"))? == single);
                assert!(std::fs::read(target.join("double"))? == double);
            }
            for snapshot in [second, third] {
                let summary = snapshot.summary.context("summary")?;
                assert_eq!((summary.files_new, summary.data_blobs), (2, 0));
            }
            _ = fixture.restic.run(&["check", "--read-data"])?;
            Ok(())
        }
    }
}
