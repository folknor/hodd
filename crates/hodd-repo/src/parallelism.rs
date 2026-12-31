//! How many threads each parallel stage of hodd-repo runs.
//!
//! Each stage is capped independently of the host. The effective values are
//! logged once per process.
//!
//! The internal caps bound memory and NAS load while allowing CPU work to overlap.
//!
//! * `file_readers`: files read and chunked at once. Each holds one chunk in
//!   flight to the data packer.
//! * `data_compressors`: chunks compressed and encrypted at once. zstd at the default
//!   level on a few cores outruns the link to the NAS.
//! * `tree_compressors`: tree blobs are serialized one at a time upstream, so one worker.
//!
//! [`METADATA_READS`] is not host-derived and is not part of [`Parallelism`].
//!
//! An ordered map reserves a place before it pulls an item and frees it at the ordered
//! yield, including the time an out-of-order result spends waiting for its predecessors.
//! The compressors have as many places as workers, since a result is a stored blob. The
//! file readers have many more, since a result holds no content.
//!
//! The backup payload equation and shared persistence policy live in [`budget`].

use std::{num::NonZeroUsize, sync::OnceLock, thread::available_parallelism};

use crate::blob::BlobType;

pub(crate) mod budget;

/// Repository files (index, snapshot) read at once by one enumeration, whatever the
/// host. Each read may hold up to the stored-metadata ceiling plus its decoded form. The
/// limit is per enumeration, not for the whole NAS: two enumerations running at once
/// read twice as many, and pack uploads and single-file reads are not counted. Hodd
/// bounds in-flight requests within each process through its callers. The REST client
/// has no request cap. The server's admission control is where a NAS-wide limit
/// belongs, since it can account for work from other processes and hosts and work that
/// continues after a client times out.
pub(crate) const METADATA_READS: usize = 4;

/// The most files read and chunked at once.
const MAX_FILE_READERS: usize = 3;

/// The thread count of every parallel stage. See the module documentation.
///
/// The caps are deliberately fixed, not operator settings: only typed config keys are
/// settings, and every other limit is a fixed value kept beside the code it bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Parallelism {
    /// Logical cores the host offers this process.
    pub(crate) cores: usize,
    /// Files read and chunked at once by the archiver.
    pub(crate) file_readers: NonZeroUsize,
    /// Data blobs compressed and encrypted at once.
    pub(crate) data_compressors: NonZeroUsize,
    /// Tree blobs compressed and encrypted at once.
    pub(crate) tree_compressors: NonZeroUsize,
}

impl Parallelism {
    /// The values for this host, computed and logged on first use. Read only by the
    /// public backup entry and the bench: the pipeline itself takes its widths as an
    /// argument of `Archiver::with_cancel`, so tests and the verifier pin a host size instead of
    /// running at whatever the machine has.
    pub(crate) fn host() -> Self {
        static HOST: OnceLock<Parallelism> = OnceLock::new();
        *HOST.get_or_init(|| {
            let host = Self::for_cores(available_parallelism().map_or(1, NonZeroUsize::get));
            log::debug!(
                "parallelism: {} cores; {} file readers, {} data and {} tree compressors",
                host.cores,
                host.file_readers,
                host.data_compressors,
                host.tree_compressors,
            );
            host
        })
    }

    /// The values for a host with `cores` logical cores.
    pub(crate) fn for_cores(cores: usize) -> Self {
        let cores = cores.max(1);
        // Move one data slot from compression to chunking on hosts with
        // four or more cores. The combined cap is six payload slots.
        let file_readers = if cores >= 4 {
            MAX_FILE_READERS
        } else {
            cores.min(2)
        };
        Self {
            cores,
            file_readers: NonZeroUsize::new(file_readers).unwrap_or(NonZeroUsize::MIN),
            data_compressors: NonZeroUsize::new(cores.min(3)).unwrap_or(NonZeroUsize::MIN),
            tree_compressors: NonZeroUsize::MIN,
        }
    }

    /// The compression workers of the packer for `blob_type`.
    pub(crate) fn compressors(&self, blob_type: BlobType) -> NonZeroUsize {
        match blob_type {
            BlobType::Data => self.data_compressors,
            BlobType::Tree => self.tree_compressors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_cores_do_not_widen_any_stage() {
        assert_eq!(
            Parallelism::for_cores(64),
            Parallelism {
                cores: 64,
                file_readers: NonZeroUsize::new(3).unwrap(),
                data_compressors: NonZeroUsize::new(3).unwrap(),
                tree_compressors: NonZeroUsize::MIN,
            }
        );
    }

    #[test]
    fn one_core_gets_one_worker_per_cpu_stage() {
        let p = Parallelism::for_cores(1);
        assert_eq!((p.file_readers.get(), p.data_compressors.get()), (1, 1));
        assert_eq!(Parallelism::for_cores(0).cores, 1);
    }
}
