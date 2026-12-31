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
}
