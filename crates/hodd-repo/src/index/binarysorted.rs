use std::num::NonZeroU32;

use crate::{
    blob::tree::TreeId,
    blob::{BlobId, BlobLocation, BlobType, BlobTypeMap, DataId},
    index::{IndexEntry, ReadIndex},
    repofile::{
        indexfile::IndexPack,
        packfile::{PACK_FIXED_OVERHEAD, PackId, blob_pack_bytes},
    },
};

/// A sorted entry in the index, held for trees only.
///
/// On x86-64 an entry takes 56 bytes, and 48 with a `u32` pack index. The index had that
/// once, with an `expect` that index files could trip. The 8 bytes saved per tree are not
/// worth a load error for too many packs, or a wider fallback.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SortedEntry {
    /// The ID of the entry.
    id: BlobId,
    /// The index of the pack containing the entry.
    pack_idx: usize,
    /// The location of the entry in the pack.
    location: BlobLocation,
}

/// A data blob in the index.
#[derive(Debug)]
pub(crate) struct DataEntry {
    id: BlobId,
    /// The plaintext length, `None` if the index file states an impossible one.
    len: Option<NonZeroU32>,
}

/// What the index keeps for one blob type: full entries (locations) for trees,
/// which a backup reads back as parents, and ids with plaintext lengths for data
/// blobs, which a backup dedupes against and adds up to check a parent's file
/// sizes. Restic-format repositories keep full
/// locations in their index files either way; this is only what is held in memory.
#[derive(Debug)]
pub(crate) enum EntriesVariants {
    Data(Vec<DataEntry>),
    FullEntries(Vec<SortedEntry>),
}

#[derive(Debug)]
pub(crate) struct TypeIndexCollector {
    packs: Vec<PackId>,
    entries: EntriesVariants,
    total_size: u64,
}

/// Tree blobs of packs a pruner has marked (`packs_to_delete` or
/// `packs_to_recover` in an index file).
///
/// Such a pack may vanish at the next prune and stock restic does not load
/// these lists, so a marked blob is never "in the index": `get_id` and `has`
/// ignore it, and nothing may dedupe against it or treat it as proof that the
/// repository holds a blob. It serves only as a read hint for parent trees
/// ([`ReadIndex::get_marked_trees`]), tried only after every live copy
/// failed: a parent read from a marked pack still
/// passes every reuse decision through the live index (`has_data` for file
/// content, `tree_slot` before a tree is skipped), so it saves re-reading
/// source files without letting a snapshot rely on the marked pack. Data
/// blobs of marked packs are not kept, since no reader may use them.
#[derive(Default, Debug)]
pub(crate) struct MarkedTrees {
    packs: Vec<PackId>,
    entries: Vec<SortedEntry>,
}

impl MarkedTrees {
    fn extend(&mut self, packs: impl IntoIterator<Item = IndexPack>) {
        for p in packs {
            // Filter per blob, not by the pack's first blob: a mixed pack
            // loses no tree.
            let mut idx = None;
            for blob in p.blobs.iter().filter(|b| b.tpe == BlobType::Tree) {
                let pack_idx = *idx.get_or_insert_with(|| {
                    self.packs.push(p.id);
                    self.packs.len() - 1
                });
                self.entries.push(SortedEntry {
                    id: blob.id,
                    pack_idx,
                    location: blob.location,
                });
            }
        }
    }

    fn get_all(&self, id: &BlobId) -> Vec<IndexEntry> {
        equal_range(&self.entries, id)
            .iter()
            .map(|e| IndexEntry {
                blob_type: BlobType::Tree,
                pack: self.packs[e.pack_idx],
                location: e.location,
            })
            .collect()
    }
}

/// The entries for `id` in a slice sorted by id (duplicates are kept).
fn equal_range<'e>(entries: &'e [SortedEntry], id: &BlobId) -> &'e [SortedEntry] {
    let start = entries.partition_point(|e| e.id < *id);
    let len = entries[start..].partition_point(|e| e.id == *id);
    &entries[start..start + len]
}

#[derive(Debug)]
pub struct IndexCollector {
    types: BlobTypeMap<TypeIndexCollector>,
    marked_trees: MarkedTrees,
}

#[derive(Debug)]
pub(crate) struct TypeIndex {
    packs: Vec<PackId>,
    entries: EntriesVariants,
    total_size: u64,
}

#[derive(Debug)]
pub struct Index {
    types: BlobTypeMap<TypeIndex>,
    marked_trees: MarkedTrees,
}

impl IndexCollector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            types: BlobTypeMap::from_fn(|blob_type| TypeIndexCollector {
                packs: Vec::new(),
                entries: match blob_type {
                    BlobType::Tree => EntriesVariants::FullEntries(Vec::new()),
                    BlobType::Data => EntriesVariants::Data(Vec::new()),
                },
                total_size: 0,
            }),
            marked_trees: MarkedTrees::default(),
        }
    }

    // Turns Collector into an index by sorting the entries by ID.
    #[must_use]
    pub fn into_index(self) -> Index {
        let mut marked_trees = self.marked_trees;
        marked_trees.entries.sort_unstable_by_key(|e| e.id);
        Index {
            types: self.types.map(|_, mut tc| {
                match &mut tc.entries {
                    EntriesVariants::Data(entries) => entries.sort_unstable_by_key(|e| e.id),
                    EntriesVariants::FullEntries(entries) => {
                        entries.sort_unstable_by_key(|e| e.id);
                    }
                }

                TypeIndex {
                    packs: tc.packs,
                    entries: tc.entries,
                    total_size: tc.total_size,
                }
            }),
            marked_trees,
        }
    }

    /// Collect the tree blobs of packs a pruner has marked for deletion or
    /// recovery. They are only ever returned by
    /// [`ReadIndex::get_marked_trees`], never by `get_id`, `get_ids` or `has`.
    pub fn extend_marked(&mut self, packs: impl IntoIterator<Item = IndexPack>) {
        self.marked_trees.extend(packs);
    }
}

impl Extend<IndexPack> for IndexCollector {
    fn extend<T>(&mut self, iter: T)
    where
        T: IntoIterator<Item = IndexPack>,
    {
        // Each blob is filed under its own type. A pack is not assumed to
        // hold one type: restic writes pure packs, but it reads mixed ones
        // (and so must we, for foreign repositories). A mixed pack gets a
        // slot in each type's pack list that holds full entries for one of
        // its blobs; every entry's `pack_idx` points into its own type's list.
        //
        // `total_size` only feeds the pack sizer, so it is a per-record
        // estimate derived from the blob records (an index `size` override
        // is ignored: it cannot be split by type). Each type gets the bytes
        // of its own blobs; the fixed pack overhead goes to the sole type of
        // a pure record and to Data for an empty or mixed one, so the totals
        // do not depend on blob order. A pack split over several index
        // records is counted per record.
        for p in iter {
            let mut slot: BlobTypeMap<Option<usize>> = BlobTypeMap::default();
            let mut bytes: BlobTypeMap<u64> = BlobTypeMap::default();
            for blob in &p.blobs {
                let tc = &mut self.types[blob.tpe];
                bytes[blob.tpe] = bytes[blob.tpe].saturating_add(blob_pack_bytes(blob));
                match &mut tc.entries {
                    EntriesVariants::Data(entries) => entries.push(DataEntry {
                        id: blob.id,
                        len: blob.location.plaintext_length(),
                    }),
                    EntriesVariants::FullEntries(entries) => {
                        let pack_idx = *slot[blob.tpe].get_or_insert_with(|| {
                            tc.packs.push(p.id);
                            tc.packs.len() - 1
                        });
                        entries.push(SortedEntry {
                            id: blob.id,
                            pack_idx,
                            location: blob.location,
                        });
                    }
                }
            }

            let overhead_type = match p.blobs.first() {
                Some(first) if p.blobs.iter().all(|b| b.tpe == first.tpe) => first.tpe,
                _ => BlobType::Data,
            };
            bytes[overhead_type] =
                bytes[overhead_type].saturating_add(u64::from(PACK_FIXED_OVERHEAD));
            for (tpe, b) in bytes {
                self.types[tpe].total_size = self.types[tpe].total_size.saturating_add(b);
            }
        }
    }
}

impl ReadIndex for Index {
    fn get_ids(&self, blob_type: BlobType, id: &BlobId) -> Vec<IndexEntry> {
        let EntriesVariants::FullEntries(vec) = &self.types[blob_type].entries else {
            return Vec::new();
        };
        equal_range(vec, id)
            .iter()
            .map(|be| IndexEntry {
                blob_type,
                pack: self.types[blob_type].packs[be.pack_idx],
                location: be.location,
            })
            .collect()
    }

    fn total_size(&self, blob_type: BlobType) -> u64 {
        self.types[blob_type].total_size
    }

    fn has(&self, blob_type: BlobType, id: &BlobId) -> bool {
        match &self.types[blob_type].entries {
            EntriesVariants::FullEntries(entries) => {
                entries.binary_search_by_key(id, |e| e.id).is_ok()
            }
            EntriesVariants::Data(entries) => entries.binary_search_by_key(id, |e| e.id).is_ok(),
        }
    }

    fn data_len(&self, id: &DataId) -> Option<NonZeroU32> {
        let EntriesVariants::Data(entries) = &self.types[BlobType::Data].entries else {
            return None;
        };
        let id = BlobId::from(**id);
        let start = entries.partition_point(|e| e.id < id);
        let mut lens = entries[start..]
            .iter()
            .take_while(|e| e.id == id)
            .map(|e| e.len);
        let first = lens.next()??;
        lens.all(|len| len == Some(first)).then_some(first)
    }

    fn tree_slot(&self, id: &TreeId) -> Option<usize> {
        let EntriesVariants::FullEntries(entries) = &self.types[BlobType::Tree].entries else {
            return None;
        };
        let id = BlobId::from(**id);
        let slot = entries.partition_point(|e| e.id < id);
        (entries.get(slot)?.id == id).then_some(slot)
    }

    fn tree_slots(&self) -> usize {
        match &self.types[BlobType::Tree].entries {
            EntriesVariants::FullEntries(entries) => entries.len(),
            EntriesVariants::Data(_) => 0,
        }
    }

    fn get_marked_trees(&self, id: &TreeId) -> Vec<IndexEntry> {
        self.marked_trees.get_all(&BlobId::from(**id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RusticResult, repofile::indexfile::IndexFile};

    const JSON_INDEX: &str = r#"
{"packs":[{"id":"217f145b63fbc10267f5a686186689ea3389bed0d6a54b50ffc84d71f99eb7fa",
           "blobs":[{"id":"a3e048f1073299310981d8f5447861df0eca26a706645b5e2fa355c31c2205ed",
                     "type":"data",
                     "offset":0,
                     "length":2869,
                     "uncompressed_length":9987},
                    {"id":"458c0b9b656a6593b7ba85ecdbfe85d6cb32af70c2e9c5fd1871cf3dccc39044",
                     "type":"data",
                     "offset":2869,
                     "length":2316,
                     "uncompressed_length":7370},
                    {"id":"fac5e908151e565267570108127b96e6bae22bcdda1d3d867f63ed1555fc8aef",
                     "type":"data",
                     "offset":5185,
                     "length":2095,
                     "uncompressed_length":6411}
                   ]},
          {"id":"3b25ec6d16401c31099c259311562160b1b5efbcf70bd69d0463104d3b8148fc",
           "blobs":[{"id":"620b2cef43d4c7aab3d7c911a3c0e872d2e0e70f170201002b8af8fb98c59da5",
                     "type":"data",
                     "offset":6324,
                     "length":1413,
                     "uncompressed_length":3752},
                    {"id":"ee67585c7c53324e74537ab7aa44f889c0767c1b67e7e336fae6204aef2d4c73",
                     "type":"data",
                     "offset":7737,
                     "length":7686,
                     "uncompressed_length":29928},
                    {"id":"8aaa5f7f6c7b4a5ea5c70a744bf40002c54542e5a573c13d41ac9c8b17f426c1",
                     "type":"data",
                     "offset":15423,
                     "length":1419,
                     "uncompressed_length":3905},
                   {"id":"f2ca1bb6c7e907d06dafe4687e579fce76b37e4e93b7605022da52e6ccc26fd2",
                    "type":"data",
                    "offset":16842,
                    "length":46,
                    "uncompressed_length":5}
                  ]},
         {"id":"8431a27d38dd7d192dc37abd43a85d6dc4298de72fc8f583c5d7cdd09fa47274",
          "blobs":[{"id":"3b25ec6d16401c31099c259311562160b1b5efbcf70bd69d0463104d3b8148fc",
                    "type":"tree",
                    "offset":0,
                    "length":794,
                    "uncompressed_length":3030},
                   {"id":"2ef8decbd2a17d9bfb1b35cfbdcd368175ea86d05dd93a4751fdacbe5213e611",
                    "type":"tree",
                    "offset":794,
                    "length":592,
                    "uncompressed_length":1912}
                  ]}
        ]}"#;

    fn index() -> Index {
        let index: IndexFile = serde_json::from_str(JSON_INDEX).unwrap();
        let mut collector = IndexCollector::new();
        collector.extend(index.packs);
        collector.into_index()
    }

    #[test]
    fn lookups() -> RusticResult<()> {
        let index = index();

        let id = "0000000000000000000000000000000000000000000000000000000000000000".parse()?;
        assert!(!index.has(BlobType::Data, &id));
        assert_eq!(index.get_ids(BlobType::Data, &id), []);
        assert!(!index.has(BlobType::Tree, &id));
        assert_eq!(index.get_ids(BlobType::Tree, &id), []);

        let id = "aac5e908151e5652b7570108127b96e6bae22bcdda1d3d867f63ed1555fc8aef".parse()?;
        assert!(!index.has(BlobType::Data, &id));
        assert_eq!(index.get_ids(BlobType::Data, &id), []);
        assert!(!index.has(BlobType::Tree, &id));
        assert_eq!(index.get_ids(BlobType::Tree, &id), []);

        let id = "2ef8decbd2a17d9bfb1b35cfbdcd368175ea86d05dd93a4751fdacbe5213e611".parse()?;
        assert!(!index.has(BlobType::Data, &id));
        assert_eq!(index.get_ids(BlobType::Data, &id), []);
        assert!(index.has(BlobType::Tree, &id));
        assert_eq!(
            index.get_ids(BlobType::Tree, &id),
            vec![IndexEntry {
                blob_type: BlobType::Tree,
                pack: "8431a27d38dd7d192dc37abd43a85d6dc4298de72fc8f583c5d7cdd09fa47274".parse()?,
                location: BlobLocation {
                    offset: 794,
                    length: 592,
                    uncompressed_length: Some(NonZeroU32::new(1912).unwrap()),
                }
            }],
        );
        Ok(())
    }

    #[test]
    fn marked_trees_are_parent_hints_only() -> RusticResult<()> {
        let mut index_file: IndexFile = serde_json::from_str(JSON_INDEX).unwrap();
        // Mark the tree pack, with a data blob put first (a mixed pack must
        // not lose its trees), and the second data pack.
        let mut marked = index_file.packs.split_off(1);
        let tree_pack = marked.pop().unwrap();
        let mut mixed = marked[0].blobs[..1].to_vec();
        mixed.extend(tree_pack.blobs.iter().copied());
        let mut mixed_pack = tree_pack.clone();
        mixed_pack.blobs = mixed;
        let mut collector = IndexCollector::new();
        collector.extend(index_file.packs);
        collector.extend_marked(marked);
        collector.extend_marked([mixed_pack]);
        let index = collector.into_index();

        let tree: TreeId =
            "2ef8decbd2a17d9bfb1b35cfbdcd368175ea86d05dd93a4751fdacbe5213e611".parse()?;
        let tree_blob = BlobId::from(*tree);
        assert!(!index.has(BlobType::Tree, &tree_blob));
        assert_eq!(index.get_ids(BlobType::Tree, &tree_blob), []);
        assert_eq!(index.get_ids(BlobType::Tree, &tree_blob).len(), 0);
        assert_eq!(
            index.get_marked_trees(&tree),
            vec![IndexEntry {
                blob_type: BlobType::Tree,
                pack: tree_pack.id,
                location: BlobLocation {
                    offset: 794,
                    length: 592,
                    uncompressed_length: Some(NonZeroU32::new(1912).unwrap()),
                }
            }],
        );

        // Data of marked packs is neither deduped against nor readable.
        let data = "620b2cef43d4c7aab3d7c911a3c0e872d2e0e70f170201002b8af8fb98c59da5".parse()?;
        assert!(!index.has(BlobType::Data, &data));
        assert_eq!(index.get_ids(BlobType::Data, &data), []);
        // Live data stays.
        let data = "fac5e908151e565267570108127b96e6bae22bcdda1d3d867f63ed1555fc8aef".parse()?;
        assert!(index.has(BlobType::Data, &data));
        // Only live packs count towards pack sizing.
        assert_eq!(index.total_size(BlobType::Tree), 0);
        Ok(())
    }

    #[test]
    fn live_and_marked_copies_are_listed_apart() -> RusticResult<()> {
        let index_file: IndexFile = serde_json::from_str(JSON_INDEX).unwrap();
        let mut marked = index_file.packs[2].clone();
        marked.id = "1111111111111111111111111111111111111111111111111111111111111111".parse()?;
        let mut collector = IndexCollector::new();
        collector.extend(index_file.packs);
        collector.extend_marked([marked]);
        let index = collector.into_index();

        let tree: TreeId =
            "2ef8decbd2a17d9bfb1b35cfbdcd368175ea86d05dd93a4751fdacbe5213e611".parse()?;
        let packs = |entries: Vec<IndexEntry>| entries.into_iter().map(|e| e.pack).collect();
        let live: Vec<PackId> = packs(index.get_ids(BlobType::Tree, &BlobId::from(*tree)));
        let marked: Vec<PackId> = packs(index.get_marked_trees(&tree));
        assert_eq!(
            live,
            vec!["8431a27d38dd7d192dc37abd43a85d6dc4298de72fc8f583c5d7cdd09fa47274".parse()?],
        );
        assert_eq!(
            marked,
            vec!["1111111111111111111111111111111111111111111111111111111111111111".parse()?],
        );
        Ok(())
    }

    /// A blob written again into a second pack keeps both entries, so a reader
    /// can fall back to the second copy.
    #[test]
    fn duplicate_entries_are_all_returned() -> RusticResult<()> {
        let index_file: IndexFile = serde_json::from_str(JSON_INDEX).unwrap();
        let mut copy = index_file.packs[2].clone();
        copy.id = "2222222222222222222222222222222222222222222222222222222222222222".parse()?;
        let mut collector = IndexCollector::new();
        collector.extend(index_file.packs);
        collector.extend([copy.clone()]);
        let index = collector.into_index();

        let tree: BlobId =
            "2ef8decbd2a17d9bfb1b35cfbdcd368175ea86d05dd93a4751fdacbe5213e611".parse()?;
        let mut packs: Vec<PackId> = index
            .get_ids(BlobType::Tree, &tree)
            .into_iter()
            .map(|e| e.pack)
            .collect();
        packs.sort();
        let mut expected: Vec<PackId> = vec![
            "8431a27d38dd7d192dc37abd43a85d6dc4298de72fc8f583c5d7cdd09fa47274".parse()?,
            copy.id,
        ];
        expected.sort();
        assert_eq!(packs, expected);
        // Neighbouring ids are not swept in.
        assert_eq!(
            index
                .get_ids(
                    BlobType::Tree,
                    &"3b25ec6d16401c31099c259311562160b1b5efbcf70bd69d0463104d3b8148fc".parse()?
                )
                .len(),
            2
        );
        Ok(())
    }

    /// A live pack holding both types (foreign repositories may have them)
    /// files each blob under its own type, whatever the blob order.
    #[test]
    fn mixed_live_pack_files_blobs_by_their_own_type() -> RusticResult<()> {
        const MIXED: &str = r#"
{"packs":[{"id":"4444444444444444444444444444444444444444444444444444444444444444",
           "blobs":[{"id":"5555555555555555555555555555555555555555555555555555555555555555",
                     "type":"data","offset":0,"length":100},
                    {"id":"5555555555555555555555555555555555555555555555555555555555555555",
                     "type":"tree","offset":100,"length":50,"uncompressed_length":80},
                    {"id":"6666666666666666666666666666666666666666666666666666666666666666",
                     "type":"tree","offset":150,"length":30}]}]}"#;
        let pack: PackId =
            "4444444444444444444444444444444444444444444444444444444444444444".parse()?;
        let shared: BlobId =
            "5555555555555555555555555555555555555555555555555555555555555555".parse()?;
        let tree: BlobId =
            "6666666666666666666666666666666666666666666666666666666666666666".parse()?;
        let tree_loc = BlobLocation {
            offset: 100,
            length: 50,
            uncompressed_length: Some(NonZeroU32::new(80).unwrap()),
        };
        let entry = |blob_type, location| IndexEntry {
            blob_type,
            pack,
            location,
        };

        let mut sizes = Vec::new();
        for reverse in [false, true] {
            let mut index_file: IndexFile = serde_json::from_str(MIXED).unwrap();
            if reverse {
                index_file.packs[0].blobs.reverse();
            }
            // A second record of the same pack (a fragment in another
            // index file) is kept, not merged away.
            let mut fragment = index_file.packs[0].clone();
            fragment.blobs.retain(|b| b.id == tree);
            let mut collector = IndexCollector::new();
            collector.extend(index_file.packs);
            let index = collector.into_index();

            assert!(index.has(BlobType::Data, &shared));
            assert!(index.has(BlobType::Tree, &shared));
            assert!(index.has(BlobType::Tree, &tree));
            assert!(!index.has(BlobType::Data, &tree));
            assert_eq!(
                index.get_ids(BlobType::Tree, &shared),
                vec![entry(BlobType::Tree, tree_loc)]
            );
            // Data blobs have no location.
            assert_eq!(index.get_ids(BlobType::Data, &shared), []);
            sizes.push((
                index.total_size(BlobType::Data),
                index.total_size(BlobType::Tree),
            ));

            let mut collector = IndexCollector::new();
            collector.extend(serde_json::from_str::<IndexFile>(MIXED).unwrap().packs);
            collector.extend([fragment]);
            assert_eq!(
                collector.into_index().get_ids(BlobType::Tree, &tree).len(),
                2
            );
        }
        // Data: 100 + 37 + 36 fixed (mixed pack); tree: 50 + 41 + 30 + 37.
        assert!(sizes.iter().all(|s| *s == (173, 158)));
        Ok(())
    }

    #[test]
    fn data_lengths_need_agreeing_possible_entries() {
        let pack = |id: char, blobs: &[(char, u32, Option<u32>)]| -> IndexPack {
            let hex = |c: char| c.to_string().repeat(64);
            let blobs: Vec<_> = blobs
                .iter()
                .map(|(blob, length, uncompressed)| {
                    let mut json = serde_json::json!({
                        "id": hex(*blob), "type": BlobType::Data, "offset": 0, "length": length,
                    });
                    if let Some(len) = uncompressed {
                        json["uncompressed_length"] = (*len).into();
                    }
                    json
                })
                .collect();
            serde_json::from_value(serde_json::json!({ "id": hex(id), "blobs": blobs })).unwrap()
        };
        let mut collector = IndexCollector::new();
        collector.extend([
            pack(
                '1',
                &[
                    ('a', 42, None),
                    ('b', 60, Some(500)),
                    ('c', 32, None),
                    ('d', 32, Some(500)),
                    ('e', 42, None),
                ],
            ),
            // `a` again, compressed; `e` with another plaintext length.
            pack('2', &[('a', 40, Some(10)), ('e', 43, None)]),
        ]);
        // Marked packs have no say.
        collector.extend_marked([pack('3', &[('a', 99, None), ('f', 42, None)])]);
        let index = collector.into_index();
        for (blob, expected) in [
            ('a', Some(10)),
            ('b', Some(500)),
            ('c', None),
            ('d', None),
            ('e', None),
            ('f', None),
        ] {
            let id: DataId = blob.to_string().repeat(64).parse().unwrap();
            assert_eq!(index.data_len(&id).map(NonZeroU32::get), expected, "{blob}");
        }
    }

    #[test]
    fn live_data_blobs_have_ids_without_locations() -> RusticResult<()> {
        let index = index();

        let id = "fac5e908151e565267570108127b96e6bae22bcdda1d3d867f63ed1555fc8aef".parse()?;
        assert!(index.has(BlobType::Data, &id));
        assert_eq!(index.get_ids(BlobType::Data, &id), []);
        assert!(!index.has(BlobType::Tree, &id));
        assert_eq!(index.get_ids(BlobType::Tree, &id), []);

        let id = "620b2cef43d4c7aab3d7c911a3c0e872d2e0e70f170201002b8af8fb98c59da5".parse()?;
        assert!(index.has(BlobType::Data, &id));
        assert_eq!(index.get_ids(BlobType::Data, &id), []);
        assert!(!index.has(BlobType::Tree, &id));
        assert_eq!(index.get_ids(BlobType::Tree, &id), []);
        Ok(())
    }
}
