use std::io::Read;

use crate::{
    archiver::{
        parent::{ItemWithParent, ParentResult},
        tree::TreeType,
        tree_archiver::TreeItem,
    },
    backend::{
        ReadSourceOpen,
        decrypt::DecryptWriteBackend,
        node::{Node, NodeType},
    },
    blob::{
        BlobId, BlobType, DataId,
        packer::{Cancel, Cancelled, PackSizer, Packer, PackerStats},
    },
    chunker::{ChunkIter, chunk_len_zeroes},
    crypto::hasher::hash,
    error::{ErrorKind, RusticError, RusticResult},
    index::{ReadGlobalIndex, indexer::SharedIndexer},
    progress::Progress,
    repofile::configfile::ConfigFile,
};

/// Why a file was not archived.
pub(crate) enum FileError {
    /// The backup was stopped; the cause is in its [`Cancel`], not in this file.
    Cancelled,
    /// The file could not be read: a source error, counted and reported.
    Source(Box<RusticError>),
}

impl From<Cancelled> for FileError {
    fn from(Cancelled: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<Box<RusticError>> for FileError {
    fn from(err: Box<RusticError>) -> Self {
        Self::Source(err)
    }
}

impl FileError {
    /// Applies `f` to a source error.
    fn map_source(self, f: impl FnOnce(Box<RusticError>) -> Box<RusticError>) -> Self {
        match self {
            Self::Cancelled => Self::Cancelled,
            Self::Source(err) => Self::Source(f(err)),
        }
    }
}

/// The `FileArchiver` is responsible for archiving files.
/// It will read the file, chunk it, and write the chunks to the backend.
///
/// # Type Parameters
///
/// * `I` - The index to read from.
pub(crate) struct FileArchiver<'a, I: ReadGlobalIndex> {
    index: &'a I,
    data_packer: Packer,
    /// The backup's stop signal, checked before each file and each chunk.
    cancel: Cancel,
    config: ConfigFile,
    /// Length and id of the chunks the chunker cuts from a run of zeros.
    zero_chunk: (usize, DataId),
}

impl<'a, I: ReadGlobalIndex> FileArchiver<'a, I> {
    /// Creates a new `FileArchiver`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The backend type.
    /// * `I` - The index to read from.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `index` - The index to read from.
    /// * `indexer` - The indexer to write to.
    /// * `config` - The config file.
    /// * `cancel` - The backup's stop signal.
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    /// * If converting the data length to u64 fails
    pub(crate) fn new<BE: DecryptWriteBackend>(
        be: BE,
        index: &'a I,
        indexer: SharedIndexer<BE>,
        config: &ConfigFile,
        cancel: Cancel,
    ) -> RusticResult<Self> {
        let pack_sizer =
            PackSizer::from_config(config, BlobType::Data, index.total_size(BlobType::Data));
        let data_packer = Packer::new(be, BlobType::Data, indexer, pack_sizer, cancel.clone())?;

        let chunk_len_zeroes = chunk_len_zeroes(config);
        let zero_chunk = (
            chunk_len_zeroes,
            DataId::from(hash(&vec![0; chunk_len_zeroes])),
        );

        Ok(Self {
            index,
            data_packer,
            cancel,
            config: config.clone(),
            zero_chunk,
        })
    }

    /// Processes the given item.
    ///
    /// # Type Parameters
    ///
    /// * `O` - The type of the tree item.
    ///
    /// # Arguments
    ///
    /// * `item` - The item to process.
    /// * `p` - The progress tracker.
    ///
    /// # Errors
    ///
    /// * [`FileError::Source`] if the file could not be read.
    /// * [`FileError::Cancelled`] if the backup was stopped, checked before the file is
    ///   opened and before each chunk is read.
    ///
    /// # Returns
    ///
    /// The processed item.
    pub(crate) fn process<O: ReadSourceOpen>(
        &self,
        item: ItemWithParent<Option<O>>,
        p: &Progress,
    ) -> Result<TreeItem, FileError> {
        Ok(match item {
            TreeType::NewTree(item) => TreeType::NewTree(item),
            TreeType::EndTree => TreeType::EndTree,
            TreeType::Other((path, node, (open, parent))) => {
                let (node, filesize) = if matches!(parent, ParentResult::Matched(())) {
                    let size = node.meta.size;
                    p.inc(size);
                    (node, size)
                } else if node.node_type == NodeType::File {
                    if self.cancel.is_set() {
                        return Err(FileError::Cancelled);
                    }
                    let r = open
                        .ok_or_else(
                            || RusticError::new(
                                ErrorKind::Internal,
                                "Failed to unpack tree type optional at `{path}`. Option should contain a value, but contained `None`.",
                            )
                            .attach_context("path", path.display().to_string())
                            .ask_report(),
                        )?
                        .open()
                        .map_err(|err| {
                            err
                            .overwrite_kind(ErrorKind::InputOutput)
                            .prepend_guidance_line("Failed to open ReadSourceOpen at `{path}`")
                            .attach_context("path", path.display().to_string())
                        })?;

                    self.backup_reader(r, node, p).map_err(|err| {
                        err.map_source(|err| {
                            err.prepend_guidance_line("Error while backing up `{path}`")
                                .attach_context("path", path.display().to_string())
                        })
                    })?
                } else {
                    (node, 0)
                };
                TreeType::Other((path, node, (parent, filesize)))
            }
        })
    }

    /// Reads, chunks and packs one file.
    fn backup_reader(
        &self,
        r: impl Read + Send + 'static,
        node: Node,
        p: &Progress,
    ) -> Result<(Node, u64), FileError> {
        let mut iter = ChunkIter::from_config(
            &self.config,
            r,
            usize::try_from(node.meta.size).unwrap_or(usize::MAX),
        )?;
        let mut chunks = Vec::new();
        // checked before every read, whether or not the chunk needs packing
        while !self.cancel.is_set() {
            let Some(chunk) = iter.next() else {
                break;
            };
            let chunk = chunk?;
            // Checking for zeros is much faster than hashing, which speeds up sparse files and
            // disk images.
            let id = if chunk.len() == self.zero_chunk.0 && is_zero(&chunk) {
                self.zero_chunk.1
            } else {
                DataId::from(hash(&chunk))
            };
            let size = chunk.len() as u64;

            if !self.index.has_data(&id) {
                self.data_packer.add(chunk.into(), BlobId::from(id))?;
            }
            p.inc(size);
            chunks.push((id, size));
        }
        if self.cancel.is_set() {
            return Err(FileError::Cancelled);
        }

        let filesize = chunks.iter().map(|x| x.1).sum();
        let content = chunks.into_iter().map(|x| x.0).collect();

        let mut node = node;
        node.content = Some(content);
        Ok((node, filesize))
    }

    /// Finalizes the archiver.
    ///
    /// # Returns
    ///
    /// The statistics of the archiver.
    ///
    /// # Panics
    ///
    /// * If the channel could not be dropped
    pub(crate) fn finalize(self) -> RusticResult<PackerStats> {
        self.data_packer.finalize()
    }
}

/// Checks if `data` contains only zeros. Unlike `iter().all()`, the inner loop is vectorized.
fn is_zero(data: &[u8]) -> bool {
    data.chunks(4096)
        .all(|block| block.iter().fold(0, |acc, &b| acc | b) == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_zero_finds_any_nonzero_byte() {
        let mut data = vec![0; 3 * 4096 + 7];
        assert!(is_zero(&data));
        assert!(is_zero(&[]));
        for i in [0, 4095, 4096, data.len() - 1] {
            data[i] = 1;
            assert!(!is_zero(&data), "byte {i}");
            data[i] = 0;
        }
    }
}
