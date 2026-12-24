use std::{io::Read, num::NonZeroUsize};

use crate::{
    archiver::{
        parent::{ItemWithParent, ParentResult},
        tree::TreeType,
        tree_archiver::TreeItem,
        until_cancelled,
    },
    backend::{ReadSourceOpen, decrypt::DecryptWriteBackend, node::Node},
    blob::{
        BlobId, BlobType, DataId,
        packer::{Cancel, Cancelled, PackSizer, Packer, PackerStats},
    },
    chunker::{ChunkIter, ChunkerParams},
    crypto::hasher::hash,
    diagnostics::{BackupDiagnostics, IndexLengthMismatch},
    error::{ErrorKind, RusticError, RusticResult},
    index::{ReadGlobalIndex, indexer::SharedIndexer},
    repofile::RepoConfig,
};

/// Why a file was not archived.
pub(crate) enum FileError {
    /// The backup was stopped; the cause is in its [`Cancel`], not in this file.
    Cancelled,
    /// The file could not be opened or read: a source error, counted and reported under
    /// the file's own logical path.
    Source {
        path: std::path::PathBuf,
        error: Box<RusticError>,
    },
}

impl From<Cancelled> for FileError {
    fn from(Cancelled: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// How reading a file ended early.
enum ReadError {
    Cancelled,
    Source(Box<RusticError>),
}

impl From<Cancelled> for ReadError {
    fn from(Cancelled: Cancelled) -> Self {
        Self::Cancelled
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
    chunker: ChunkerParams,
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
    /// * `chunker` - The checked repository chunker parameters.
    /// * `cancel` - The backup's stop signal.
    /// * `compressors` - The data packer's compression workers.
    ///
    /// # Errors
    ///
    /// * If a data packer thread could not start.
    pub(crate) fn new<BE: DecryptWriteBackend>(
        be: BE,
        index: &'a I,
        indexer: SharedIndexer<BE>,
        config: &RepoConfig,
        chunker: ChunkerParams,
        cancel: Cancel,
        compressors: NonZeroUsize,
    ) -> RusticResult<Self> {
        let pack_sizer = PackSizer::new(
            config.packs(BlobType::Data),
            index.total_size(BlobType::Data),
        );
        let data_packer = Packer::try_new(
            be,
            BlobType::Data,
            indexer,
            pack_sizer,
            cancel.clone(),
            compressors,
        )?;

        let chunk_len_zeroes = chunker.zero_chunk_len();
        let zero_chunk = (
            chunk_len_zeroes,
            DataId::from(hash(&vec![0; chunk_len_zeroes])),
        );

        Ok(Self {
            index,
            data_packer,
            cancel,
            chunker,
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
    /// * `diagnostics` - Receives a file whose read length differed from its stat, or whose
    ///   chunks the index lists with a wrong length.
    ///
    /// # Errors
    ///
    /// * [`FileError::Source`] if the file could not be opened or read.
    /// * [`FileError::Cancelled`] if the backup was stopped, checked before the file is
    ///   opened and before each chunk is read.
    ///
    /// # Returns
    ///
    /// The processed item.
    pub(crate) fn process<O: ReadSourceOpen>(
        &self,
        item: ItemWithParent<Option<O>>,
        diagnostics: &dyn BackupDiagnostics,
    ) -> Result<TreeItem, FileError> {
        Ok(match item {
            TreeType::NewTree(item) => TreeType::NewTree(item),
            TreeType::EndTree => TreeType::EndTree,
            TreeType::Other((dir, node, (open, parent))) => {
                let (node, filesize) = if !node.is_file() {
                    (node, 0)
                } else if matches!(parent, ParentResult::Matched(())) {
                    let size = node.meta.size;
                    (node, size)
                } else {
                    if self.cancel.is_set() {
                        return Err(FileError::Cancelled);
                    }
                    // The tree iterator carries the containing directory for files; the
                    // walk has checked that the entry's path is `dir` plus the node name.
                    let path = dir.join(&*node.name());
                    let source = |error: Box<RusticError>| FileError::Source {
                        error,
                        path: path.clone(),
                    };
                    // The walk refuses a file entry without a reader before this point.
                    let Some(open) = open else {
                        self.cancel.fail(
                            RusticError::new(
                                ErrorKind::Internal,
                                "Backup traversal did not provide a reader for source file `{path}`.",
                            )
                            .attach_context("path", path.display().to_string())
                            .ask_report(),
                        );
                        return Err(FileError::Cancelled);
                    };
                    let r = open.open().map_err(|mut err| {
                        err.overwrite_kind(ErrorKind::InputOutput);
                        source(
                            err.prepend_guidance_line("Failed to open source file `{path}`")
                                .attach_context("path", path.display().to_string()),
                        )
                    })?;

                    if let Some(observer) = self.cancel.observer() {
                        observer.file_opened();
                    }
                    let stat_size = node.meta.size;
                    let (node, filesize, mismatch) = match self.backup_reader(r, node) {
                        Ok(read) => read,
                        Err(ReadError::Cancelled) => return Err(FileError::Cancelled),
                        Err(ReadError::Source(err)) => {
                            return Err(source(
                                err.prepend_guidance_line("Error while backing up `{path}`")
                                    .attach_context("path", path.display().to_string()),
                            ));
                        }
                    };
                    if filesize != stat_size {
                        diagnostics.file_size_changed(&path, stat_size, filesize);
                    }
                    if let Some(mismatch) = mismatch {
                        diagnostics.index_length_mismatch(&path, &mismatch);
                    }
                    (node, filesize)
                };
                TreeType::Other((dir, node, (parent, filesize)))
            }
        })
    }

    /// Reads, chunks and packs one file. The node's size becomes the number of bytes read.
    ///
    /// A chunk the index lists is not stored again, even if the index is wrong about its
    /// length: a reader may still take the wrong entry first, so another copy does not
    /// help. Such chunks are returned for a warning.
    fn backup_reader(
        &self,
        r: impl Read + Send + 'static,
        node: Node,
    ) -> Result<(Node, u64, Option<IndexLengthMismatch>), ReadError> {
        let iter = ChunkIter::new(
            self.chunker,
            r,
            usize::try_from(node.meta.size).unwrap_or(usize::MAX),
        );
        let mut chunks = Vec::new();
        let mut offset = 0;
        let mut mismatch: Option<IndexLengthMismatch> = None;
        for chunk in until_cancelled(&self.cancel, iter) {
            let chunk = chunk.map_err(ReadError::Source)?;
            // Checking for zeros is much faster than hashing, which speeds up sparse files and
            // disk images.
            let id = if chunk.len() == self.zero_chunk.0 && is_zero(&chunk) {
                self.zero_chunk.1
            } else {
                DataId::from(hash(&chunk))
            };
            let size = chunk.len() as u64;
            if let Some(observer) = self.cancel.observer() {
                observer.chunk_read(size);
            }

            if self.index.has_data(&id) {
                let indexed = self.index.data_len(&id);
                if indexed.is_none_or(|len| u64::from(len.get()) != size) {
                    mismatch
                        .get_or_insert(IndexLengthMismatch {
                            chunks: 0,
                            offset,
                            id,
                            length: size,
                            indexed,
                        })
                        .chunks += 1;
                }
            } else {
                self.data_packer.add(chunk.into(), BlobId::from(id))?;
            }
            offset += size;
            chunks.push((id, size));
        }
        if self.cancel.is_set() {
            return Err(ReadError::Cancelled);
        }

        let filesize = chunks.iter().map(|x| x.1).sum();
        let content = chunks.into_iter().map(|x| x.0).collect();

        // Live files and filters can supply a different length from stat. Store the
        // size of the bytes actually read so the node agrees with its content list.
        let mut node = node;
        node.meta.size = filesize;
        node.content = Some(content);
        Ok((node, filesize, mismatch))
    }

    /// Finalizes the archiver.
    ///
    /// # Returns
    ///
    /// The statistics of the archiver.
    ///
    /// # Errors
    ///
    /// * If the backup stops while the packer finishes.
    ///
    /// # Panics
    ///
    /// * If the packer thread panicked. Finalization resumes that panic.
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
    use std::{ffi::OsStr, io::Empty, path::Path, sync::Arc};

    use super::*;
    use crate::{
        ConfigOptions, KeyOptions, Repository, RepositoryOptions,
        backend::node::{Metadata, NodeType},
        backends::LocalBackend,
        diagnostics::Recorded,
        index::indexer::Indexer,
    };

    #[test]
    fn matched_entries_count_bytes_only_for_regular_files() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(dir.path().to_str().unwrap());
        let backend = Arc::new(backend);
        let repo = Repository::new(&RepositoryOptions::default(), backend)
            .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let be = repo.dbe().clone();
        let indexer = Indexer::new(be.clone()).into_shared();
        let archiver = FileArchiver::new(
            be,
            repo.index(),
            indexer.clone(),
            repo.config(),
            repo.config().chunker().for_backup()?,
            Cancel::default(),
            NonZeroUsize::MIN,
        )?;
        let diagnostics = Recorded::default();
        let size = 7;
        let cases = [
            (NodeType::File, size),
            (NodeType::from_link(Path::new("target")), 0),
            (NodeType::Dev { device: 1 }, 0),
        ];
        for (node_type, expected_bytes) in cases {
            let meta = Metadata {
                size,
                ..Metadata::default()
            };
            let node = Node::new_node(OsStr::new("entry"), node_type, meta);
            let item = TreeType::Other((
                dir.path().to_path_buf(),
                node,
                (None::<Empty>, ParentResult::Matched(())),
            ));
            let Ok(TreeType::Other((_, node, (ParentResult::Matched(()), bytes)))) =
                archiver.process(item, &diagnostics)
            else {
                panic!("expected a matched entry");
            };
            assert_eq!(bytes, expected_bytes, "{}", node.node_type);
            assert_eq!(node.meta.size, size);
        }
        _ = archiver.finalize()?;
        indexer.finalize()?;
        Ok(())
    }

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
