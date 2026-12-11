//! How many threads each parallel stage of hodd-repo runs.
//!
//! Left to their defaults, pariter's maps and rayon's global pool each size themselves by
//! the host's logical core count, so a large file server ran one file-reading pool, two
//! compression pools and as many concurrent repository reads as it had cores, each map
//! buffering twice its thread count of chunks. Every stage is sized here instead, capped
//! independently of the host, and the effective values are logged once per process.
//!
//! The caps are internal defaults, not configuration: no host has yet shown a need to
//! change them. They bound memory and NAS load, not throughput:
//!
//! * `file_readers`: files read and chunked at once (restic reads two files at once by
//!   default). Each holds one chunk in flight to the data packer.
//! * `data_compressors`: chunks compressed and encrypted at once. zstd at the default
//!   level on a few cores outruns the link to the NAS.
//! * `tree_compressors`: tree blobs are serialized one at a time upstream, so one worker.
//! * `metadata_reads`: repository files (index, snapshot) read at once by one
//!   enumeration. Each read may hold up to the stored-metadata ceiling plus its decoded
//!   form. The limit is per enumeration, not for the whole NAS: two enumerations running
//!   at once read twice as many, and pack uploads and single-file reads are not counted.
//!   Hodd bounds in-flight requests within each process through its callers. The REST
//!   client has no request cap. The server's admission control is where a NAS-wide
//!   limit belongs, since it can account for work from other processes and hosts and
//!   work that continues after a client times out.
//!
//! Each pariter map gets a window (its `buffer_size`) equal to its thread count, so a map
//! holds at most that many items between being submitted and yielded, in place of
//! pariter's default of twice the thread count.
//!
//! Data chunks in flight scale with these windows times the repository's maximum chunk
//! size, which a backup refuses above `chunker::MAX_BACKUP_CHUNK`. Trees and pack
//! assembly have their own sizing.

use std::{num::NonZeroUsize, sync::OnceLock, thread::available_parallelism};

use crate::blob::BlobType;

/// The thread count of every parallel stage. See the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Parallelism {
    /// Logical cores the host offers this process.
    pub(crate) cores: usize,
    /// Files read and chunked at once by the archiver.
    pub(crate) file_readers: usize,
    /// Data blobs compressed and encrypted at once.
    pub(crate) data_compressors: usize,
    /// Tree blobs compressed and encrypted at once.
    pub(crate) tree_compressors: usize,
    /// Repository files read at once by one enumeration.
    pub(crate) metadata_reads: usize,
}

impl Parallelism {
    /// The values for this host, computed and logged on first use.
    pub(crate) fn get() -> &'static Self {
        static HOST: OnceLock<Parallelism> = OnceLock::new();
        HOST.get_or_init(|| {
            let host = Self::for_cores(available_parallelism().map_or(1, NonZeroUsize::get));
            log::info!(
                "parallelism: {} cores; {} file readers, {} data and {} tree compressors, \
                 {} metadata reads per enumeration",
                host.cores,
                host.file_readers,
                host.data_compressors,
                host.tree_compressors,
                host.metadata_reads,
            );
            host
        })
    }

    /// The values for a host with `cores` logical cores.
    pub(crate) fn for_cores(cores: usize) -> Self {
        let cores = cores.max(1);
        Self {
            cores,
            file_readers: cores.min(2),
            data_compressors: cores.min(4),
            tree_compressors: 1,
            metadata_reads: 4,
        }
    }

    /// The compression workers of the packer for `blob_type`.
    pub(crate) fn compressors(&self, blob_type: BlobType) -> usize {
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
                file_readers: 2,
                data_compressors: 4,
                tree_compressors: 1,
                metadata_reads: 4,
            }
        );
    }

    #[test]
    fn one_core_gets_one_worker_per_cpu_stage() {
        let p = Parallelism::for_cores(1);
        assert_eq!((p.file_readers, p.data_compressors), (1, 1));
        assert_eq!(Parallelism::for_cores(0).cores, 1);
    }
}
