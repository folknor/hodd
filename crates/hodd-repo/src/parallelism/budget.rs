//! Backup pipeline payload and persistence budget.
//!
//! For each packer, let R be its upstream producer count (file readers or one
//! tree serializer), W its compression width, U the maximum input blob bytes,
//! E the maximum stored blob bytes, and T its effective pack target. Use the
//! active repository chunk size for data U and the largest serialized tree for
//! tree U. The pack sizer grows T with repository size up to its resolved limit.
//!
//! Per packer, count R producer slots, two raw readaheads and W compressor
//! inputs. Count W stored outputs, one output readahead and one assembler input.
//! Each rendezvous leaves one payload with its sender even with a zero-length
//! queue. The pack term covers one assembling or blocked on send, one writing,
//! and the configured writer queue. Each pack can cross T by one E and then
//! append a full header. The assembler input term conservatively counts the
//! incoming blob even when it aliases bytes already in that pack term.
//!
//! `PackerPayload` is that equation. The payload budget adds both packers and the
//! skipped-tree bytes. The test below evaluates it with the production limits. Its
//! ceiling applies to the supplied blob sizes. The skipped-tree limit bounds
//! retained repair bytes, and ordinary serialized tree size depends on the
//! directory. Repository defaults set operating points for chunk size and pack
//! target within the backup's policies. The pipeline benchmark evaluates it for the
//! blobs it saw and fails if the pipeline held more.
//!
//! What the file readers have finished waits for the items before it. It holds no file
//! content, only chunk IDs, attributes and the trees of the next paragraph, and has a budget
//! of its own: no item is admitted while the results hold [`FILE_WINDOW_BYTES`], so they
//! exceed it by at most one result for each reader. Paths and the fixed size of the up to
//! [`FILE_WINDOW_ITEMS`] items come on top.
//!
//! A damaged repository adds to this. A directory whose parent tree has no readable live
//! copy carries the bytes of a marked copy from the parent match to the tree archiver: at
//! most one tree for each item in the second walk queue, one in the parent match's hand,
//! what the budget of the finished results admits, one handed on and one being added. Each
//! is as large as the parent's tree was, whatever the size of the trees built now.
//!
//! Index entries are a separate budget, `MAX_PENDING_INDEX_BLOBS`. With two writers, a
//! batch can cross the threshold by up to two packs while waiting for the upload lock.
//! That allows for the entries across a detached upload and pending batch, including when
//! a failed upload merges them.
//!
//! Payload lengths exclude allocation slack, plaintext header and index
//! serialization scratch, codec workspace, backend buffering, tree construction,
//! chunk IDs outside the finished file results, and what grows with the backup or the
//! repository: the loaded index and the admitted ID sets.

use std::time::Duration;

use crate::units::MIB_USIZE;

/// Readahead and packer input exchange payloads directly with the receiver.
pub(crate) const RENDEZVOUS_CAPACITY: usize = 0;

/// Entries queued after the source walk, and again after the parent match.
///
/// Neither then waits for the other or for a file reader over a short run of slow steps.
/// Sixteen did as well as 64 in every workload measured, and one queue without the other
/// lost up to a third.
///
/// The entries carry no file content. The largest things they hold are a node's security
/// descriptor and, after the parent match, a copy of the matched file's chunk ids: 32 bytes
/// for each chunk of the file. The parent tree the ids were copied from may be gone by then.
pub(crate) const WALK_QUEUE: usize = 16;

/// Walk items the file readers may take before the oldest of them is done: how far they look
/// past a long file for more to read. Most of a walk needs no reading, markers of directories
/// and files reused from the parent, so this is much more than there are readers.
pub(crate) const FILE_WINDOW_ITEMS: usize = 1024;

/// The readers take no further item while their finished results hold this much. It is the
/// chunk IDs of about 512 GiB in chunks of 1 MiB.
pub(crate) const FILE_WINDOW_BYTES: usize = 16 * MIB_USIZE;

/// The most entries of a source that wait to be opened.
///
/// Each of the two walk stages has its queue and one entry in hand, and each file reader has
/// one. A reader is done with an entry's opener before it takes the next entry. An entry may
/// hold a handle of its directory through its [`ReadSourceEntry::open`](crate::ReadSourceEntry).
pub const MAX_UNOPENED_ENTRIES: usize = 2 * (WALK_QUEUE + 1) + super::MAX_FILE_READERS;

/// Retained serialized trees available to repair failed parent reads, with a fixed charge for
/// each. Retaining every rebuilt tree could hold all of a backup's metadata in memory.
pub(crate) const MAX_SKIPPED_TREE_BYTES: usize = 64 * MIB_USIZE;

/// Pack assembly and index publication get the same age allowance. They
/// check it on blob and pack admission respectively. Under continued admission
/// their nominal allowances add to ten minutes. Idle periods and slow I/O can
/// extend elapsed time without limit, and a crash before index publication can
/// orphan packs. The entry limits bound how many, whatever the time.
pub(crate) const PERSISTENCE_STAGE_AGE: Duration = Duration::from_mins(5);

/// The most blobs of written packs that no saved index lists yet.
#[cfg(any(test, feature = "bench-harness"))]
pub(crate) const MAX_PENDING_INDEX_BLOBS: usize = 2
    * (crate::index::indexer::INDEX_BATCH_BLOB_THRESHOLD - 1
        + 2 * crate::blob::packer::PACK_BLOB_LIMIT as usize);

/// What one packer's payload depends on. See the module documentation.
#[cfg(any(test, feature = "bench-harness"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PackerPayload {
    /// Threads that hand blobs to the packer.
    pub(crate) producers: usize,
    pub(crate) compressors: usize,
    /// The largest blob before compression.
    pub(crate) raw: u64,
    /// The largest blob as stored.
    pub(crate) stored: u64,
    pub(crate) pack_target: u64,
}

#[cfg(any(test, feature = "bench-harness"))]
impl PackerPayload {
    /// The blobs waiting for a compressor when the packer is full.
    pub(crate) const fn waiting(&self) -> usize {
        self.producers + 2 + 3 * RENDEZVOUS_CAPACITY
    }

    /// The most payload bytes the packer holds.
    pub(crate) fn ceiling(&self) -> u64 {
        use crate::{
            blob::packer::{PACK_BLOB_LIMIT, PACK_WRITER_QUEUE},
            repofile::packfile::{HeaderEntry, PACK_FIXED_OVERHEAD},
        };

        let compressors = self.compressors as u64;
        let header = u64::from(PACK_BLOB_LIMIT) * u64::from(HeaderEntry::ENTRY_LEN_COMPRESSED)
            + u64::from(PACK_FIXED_OVERHEAD);
        let pack = self.pack_target + self.stored + header;
        (self.waiting() as u64 + compressors) * self.raw
            + (compressors + 2 + RENDEZVOUS_CAPACITY as u64) * self.stored
            + (2 + PACK_WRITER_QUEUE as u64) * pack
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blob::packer::PACK_TARGET_CEILING, chunker::MAX_BACKUP_CHUNK, parallelism::Parallelism,
    };

    #[test]
    fn payload_budget_at_max_width_and_pack_targets() {
        // Reference workload: trees no larger than the data chunk ceiling,
        // with 1 MiB per blob allowed for compression expansion and encryption.
        let raw = MAX_BACKUP_CHUNK as u64;
        let stored = raw + MIB_USIZE as u64;
        let widths = Parallelism::for_cores(64);
        let packer = |producers, compressors| {
            PackerPayload {
                producers,
                compressors,
                raw,
                stored,
                pack_target: PACK_TARGET_CEILING.into(),
            }
            .ceiling()
        };
        let total = packer(widths.file_readers.get(), widths.data_compressors.get())
            + packer(1, widths.tree_compressors.get())
            + (MAX_SKIPPED_TREE_BYTES + FILE_WINDOW_BYTES) as u64;

        let ceiling = 2560 * MIB_USIZE as u64;
        assert!(
            total <= ceiling,
            "pipeline payload budget: {total} > {ceiling}"
        );
    }
}
