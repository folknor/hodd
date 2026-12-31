use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::Bytes;
use log::trace;

use super::leftovers::{self, Leftovers};
use crate::backend::{
    FILE_EXISTS, FileSink, ensure_type_dir, existing_file_conflict, io_err,
    layout::{PreparedDirs, RepoLayout, ensure_shard_dir, has_entry_named},
    read_file_at_most, read_file_range, write_atomically,
};

use crate::{
    BackendFile, BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult,
    WriteBackend,
    durable::{sync_dir, sync_up_to},
};

/// A local backend.
#[derive(Clone, Debug)]
pub struct LocalBackend {
    /// The base path of the backend.
    path: PathBuf,
    /// The file directories already created, checked and durable below the root.
    prepared: PreparedDirs,
}

impl LocalBackend {
    /// The explicit local repository prefix.
    pub const PREFIX: &str = "local:";

    /// Create a new [`LocalBackend`]
    ///
    /// # Arguments
    ///
    /// * `path` - The base path of the backend
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            prepared: PreparedDirs::default(),
        }
    }

    /// Finds temporary files of killed uploads that were last written at least `min_age`
    /// ago: those of hodd, restic and rest-server, by the exact names they use, wherever
    /// one of them writes files other than the repository config.
    ///
    /// Like the file listing it follows a type folder that is a link, but not a shard.
    ///
    /// Their age does not prove that nobody is writing them. Delete them only while
    /// nothing else may use the repository, as in the window that prune needs.
    #[must_use]
    pub fn leftover_uploads(&self, min_age: Duration) -> Leftovers {
        leftovers::scan(&self.path, min_age)
    }

    fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
        RepoLayout::Local.file_path(&self.path, tpe, id)
    }

    /// Lists the files of `tpe`, with their sizes if `sized` (else size 0).
    fn list_with_size_inner(&self, tpe: FileType, sized: bool) -> RusticResult<Vec<(Id, u32)>> {
        trace!("listing tpe: {tpe:?}");
        if tpe != FileType::Config {
            return RepoLayout::Local.list(&self.path, tpe, sized);
        }
        // The config may be a symbolic link to a file; a dangling one counts as absent.
        let path = self.path(FileType::Config, &Id::default());
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                absent_config(&path).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to query the repository config `{path}`.",
                        err,
                    )
                    .attach_context("path", path.display().to_string())
                })?;
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to query the repository config `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string()));
            }
        };
        if !meta.is_file() {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "The repository config `{path}` is not a file.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if !sized {
            return Ok(vec![(Id::default(), 0)]);
        }
        let size = meta.len().try_into().map_err(|_| {
            RusticError::new(
                ErrorKind::Backend,
                "The repository config `{path}` is too large.",
            )
            .attach_context("path", path.display().to_string())
        })?;
        Ok(vec![(Id::default(), size)])
    }
}

/// Decides whether a config that `metadata` reported as not found is truly absent.
/// Windows reports a path under a regular file as not found (`ERROR_PATH_NOT_FOUND`), so a
/// file anywhere in the repository path would otherwise pass for a missing repository. An
/// entry at the config path itself (a dangling link) is absent. Otherwise the nearest
/// existing ancestor decides: a directory means absent, anything else is an error.
fn absent_config(config: &Path) -> io::Result<()> {
    if fs::symlink_metadata(config).is_ok() {
        return Ok(());
    }
    for ancestor in config.ancestors().skip(1) {
        // A relative path ends in the empty path: the current directory, which exists.
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match fs::metadata(ancestor) {
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("`{}` is not a directory", ancestor.display()),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Compares an existing file to the proposed content without buffering a second copy.
fn check_existing_file(
    path: &Path,
    tpe: FileType,
    id: &Id,
    expected: &BytesList,
) -> RusticResult<()> {
    const CHUNK_SIZE: usize = 8192;

    let read_error = |err| io_err("Failed to read the existing file `{path}`.", path, err);
    let mut file = File::open(path).map_err(read_error)?;
    let mut buffer = [0; CHUNK_SIZE];
    for chunk in expected
        .slice()
        .iter()
        .flat_map(|bytes| bytes.chunks(CHUNK_SIZE))
    {
        let bytes = &mut buffer[..chunk.len()];
        match file.read_exact(bytes) {
            Ok(()) if &*bytes == chunk => {}
            Ok(()) => return Err(existing_file_conflict(tpe, id)),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(existing_file_conflict(tpe, id));
            }
            Err(err) => return Err(read_error(err)),
        }
    }
    match file.read_exact(&mut buffer[..1]) {
        Ok(()) => Err(existing_file_conflict(tpe, id)),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(err) => Err(read_error(err)),
    }
}

impl ReadBackend for LocalBackend {
    /// Returns the location of the backend.
    ///
    /// This is `local:<path>`.
    fn location(&self) -> String {
        format!("{}{}", Self::PREFIX, self.path.display())
    }

    /// Lists all files of the given type.
    ///
    /// The listing is strict (see [`RepoLayout::list`]): a type folder that cannot be read is an
    /// error, never a short or empty list; only a missing folder lists empty.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the files could not be listed completely.
    ///
    /// # Notes
    ///
    /// If the file type is `FileType::Config`, this will return a list with a single default id.
    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        Ok(self
            .list_with_size_inner(tpe, false)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Lists all files with their size of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Errors
    ///
    /// * If the files could not be listed completely.
    /// * If the size of a file could not be queried or does not fit `u32`.
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.list_with_size_inner(tpe, true)
    }

    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        trace!("reading tpe: {tpe:?}, id: {}", id.short());
        let path = self.path(tpe, id);
        let read_error = |err| io_err("Failed to read the file `{path}`.", &path, err);
        let file = File::open(&path).map_err(read_error)?;
        read_file_at_most(file, &path, tpe, id, limit)
    }

    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        let path = self.path(tpe, id);
        let read_error = |err| io_err("Failed to read the file `{path}`.", &path, err);
        let mut file = File::open(&path).map_err(read_error)?;
        sink.restart()?;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(len) => sink.write(&buffer[..len])?,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(read_error(err)),
            }
        }
    }

    /// Reads partial data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `offset` - The offset to read from.
    /// * `length` - The length to read.
    ///
    /// # Errors
    ///
    /// * If the file could not be opened.
    /// * If the file could not be sought to the given position.
    /// * If the range extends beyond the file.
    /// * If the exact length of the file could not be read.
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        trace!(
            "reading tpe: {tpe:?}, id: {}, offset: {offset}, length: {length}",
            id.short()
        );
        let path = self.path(tpe, id);
        let file = File::open(&path)
            .map_err(|err| io_err("Failed to open the file `{path}`.", &path, err))?;
        read_file_range(file, &path, tpe, id, offset, length)
    }
}

impl LocalBackend {
    /// Publishes a file atomically, allowing config replacement when requested.
    fn write_file(
        &self,
        tpe: FileType,
        id: &Id,
        content: &BytesList,
        replace: bool,
    ) -> RusticResult<()> {
        trace!("writing tpe: {tpe:?}, id: {}", id.short());
        let filename = self.path(tpe, id);
        let parent = RepoLayout::Local.file_dir(&self.path, tpe, id);

        // Create the type (and for packs the shard) directory if it is missing, but never
        // the repository itself: its durability is `create`'s job, and a missing root is
        // an error. A shard must be a real directory, where the listing looks. Then sync
        // each directory above, up to the repository root, so the directory itself survives
        // a crash before a file goes into it. That is done whoever created it, so a shard
        // another writer created but has not synced yet is covered too, and once per
        // directory: its entry above does not change again.
        if tpe != FileType::Config {
            let sharded = RepoLayout::Local.is_sharded(tpe);
            self.prepared.ensure(&parent, !sharded, || {
                let type_dir = RepoLayout::Local.type_dir(&self.path, tpe);
                ensure_type_dir(&type_dir)?;
                let above = if sharded {
                    ensure_shard_dir(&parent)?;
                    &type_dir
                } else {
                    &self.path
                };
                sync_up_to(above, Some(&self.path)).map_err(|err| {
                    io_err(
                        "Failed to sync the directories above `{path}` to disk.",
                        &parent,
                        err,
                    )
                })
            })?;
        }

        let basename = RepoLayout::Local.filename(tpe, id);
        let reader = content.reader();
        let size = reader.left();
        let published = write_atomically(
            &parent,
            &basename,
            &filename,
            reader,
            Some(size),
            replace,
            // Logged, not reported to the repository's warning sink. After a failed write the
            // error is reported and stops the backup. After a successful one a name is left
            // only where publishing fell back to a hard link and the unlink then failed. It
            // keeps the file's space allocated until `hodd maintenance` removes it, which
            // reports what it cannot remove, so a status warning would ask for nothing more.
            None,
        )?;
        if !published {
            // The name is taken. Accept it only as the file listing would see it (a regular
            // file, not a link, under exactly this spelling) holding exactly our bytes; it
            // still gets the sync below, so a retry after a failed sync does not skip it.
            let meta = fs::symlink_metadata(&filename).map_err(|err| {
                RusticError::with_source(ErrorKind::InputOutput, "Failed to query `{path}`.", err)
                    .attach_context("path", filename.display().to_string())
            })?;
            let listed =
                meta.is_file() && has_entry_named(&parent, std::ffi::OsStr::new(&basename))?;
            if !listed {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "`{path}` already exists, but not as a regular file under that spelling.",
                )
                .attach_context("path", filename.display().to_string())
                .attach_error_code(FILE_EXISTS));
            }
            check_existing_file(&filename, tpe, id, content)?;
        }

        // Make the rename durable. On Windows neither this nor the sync above does anything:
        // our own publish was a write-through rename, but a file another writer published
        // (the not-`published` path) and the directories above are not made durable here,
        // since Windows documents no directory flush.
        sync_dir(&parent).map_err(|err| {
            io_err("Failed to sync the directory `{path}` to disk.", &parent, err)
                .prepend_guidance_line(
                    "{written_type}:{written_id} was written, but whether it survives a crash is uncertain.",
                )
                .attach_context("written_type", tpe.to_string())
                .attach_context("written_id", id.to_string())
        })?;

        Ok(())
    }
}

impl WriteBackend for LocalBackend {
    /// Create a repository on the backend.
    ///
    /// # Errors
    ///
    /// * If the directory could not be created.
    fn create(&self) -> RusticResult<()> {
        trace!("creating repo at {}", self.path.display());
        fs::create_dir_all(&self.path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create the repository directory `{path}`.",
                err,
            )
            .attach_context("path", self.path.display().to_string())
        })?;

        for tpe in crate::backend::DIRECTORY_FILE_TYPES {
            // The first lock creates its directory, here and in restic.
            if tpe == FileType::Lock {
                continue;
            }
            ensure_type_dir(&RepoLayout::Local.type_dir(&self.path, tpe))?;
        }

        let pack_dir = RepoLayout::Local.type_dir(&self.path, FileType::Pack);
        for i in 0..=u8::MAX {
            ensure_shard_dir(&RepoLayout::shard_dir(&pack_dir, i))?;
        }

        // On Unix make the layout durable: `data/` holds the shard entries, the root the type
        // directories, and every ancestor the entry of the next (any may have just been
        // created, here or by an earlier failed attempt). On Windows both sync calls
        // are no-ops. The write-through rename of a file cannot cover these ancestors.
        for dir in [&pack_dir, &self.path] {
            sync_dir(dir).map_err(|err| {
                io_err("Failed to sync the directory `{path}` to disk.", dir, err)
            })?;
        }
        sync_up_to(&self.path, None).map_err(|err| {
            io_err(
                "Failed to sync ancestors of `{path}` to disk.",
                &self.path,
                err,
            )
        })?;

        Ok(())
    }

    /// Write the given bytes to the given file.
    ///
    /// The config can be replaced. For content-addressed files, a duplicate succeeds
    /// only if the existing file holds identical bytes.
    ///
    /// # Arguments
    ///
    /// * `file` - The file being written.
    /// * `id` - The id of the file.
    /// * `content` - The bytes to write.
    ///
    /// # Errors
    ///
    /// * If the file could not be opened.
    /// * If the length of the file could not be set.
    /// * If the bytes could not be written to the file.
    /// * If the OS Metadata could not be synced to disk.
    /// * If the file does not have a parent directory.
    /// * If the parent directory could not be created.
    /// * If the file cannot be opened, due to missing permissions.
    /// * If the file cannot be written to, due to lack of space on the disk.
    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        let tpe = file.file_type();
        self.write_file(tpe, id, &content, tpe == FileType::Config)
    }

    /// Publishes a file that must not exist yet: a no-replace rename, and on a taken name
    /// a byte comparison with what is there.
    ///
    /// # Errors
    ///
    /// * See [`WriteBackend::write_new`].
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.write_file(tpe, id, &content.into(), false)
    }

    /// Unlink without syncing the directory. A stale lock can reappear after a
    /// power loss. Prune and repair need durable ordering across directories,
    /// since a resurrected index can point to a pack that stayed deleted.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        trace!("removing tpe: {tpe:?}, id: {}", id.short());
        let filename = self.path(tpe, id);
        fs::remove_file(&filename).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to remove the repository file `{path}`.",
                err,
            )
            .attach_context("path", filename.to_string_lossy())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{BackendFile, BytesList, FILE_EXISTS, FileType, Id, ReadBackend, WriteBackend};
    use bytes::Bytes;

    use super::LocalBackend;

    #[test]
    fn content_addressed_writes_preserve_an_occupied_path() -> anyhow::Result<()> {
        let repo = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(repo.path().to_str().unwrap());
        backend.create().unwrap();
        let id = Id::random()?;
        let mut content = BytesList::from(Bytes::from_static(b"first"));
        content.add(Bytes::from_static(b"second"));
        backend
            .write_bytes(BackendFile::UnclassifiedPack, &id, content.clone())
            .unwrap();
        backend
            .write_bytes(BackendFile::UnclassifiedPack, &id, content)
            .unwrap();

        let err = backend
            .write_bytes(
                BackendFile::UnclassifiedPack,
                &id,
                Bytes::from_static(b"first").into(),
            )
            .unwrap_err();
        assert!(err.is_code(FILE_EXISTS));
        assert_eq!(
            &*backend.read_full_at_most(FileType::Pack, &id, 11).unwrap(),
            b"firstsecond"
        );
        Ok(())
    }

    #[test]
    fn a_partial_read_past_the_end_of_the_file_is_refused() -> anyhow::Result<()> {
        let repo = hodd_test_fixture::TestDir::new()?;
        let backend = LocalBackend::new(repo.path().to_str().unwrap());
        backend.create().unwrap();
        let id = Id::random()?;
        backend
            .write_bytes(
                BackendFile::UnclassifiedPack,
                &id,
                Bytes::from_static(b"0123456789").into(),
            )
            .unwrap();

        let full = backend.read_full_at_most(FileType::Pack, &id, 10);
        let over_ceiling = backend.read_full_at_most(FileType::Pack, &id, 9);
        let exact = backend.read_partial(FileType::Pack, &id, 4, 6);
        // a damaged index length must not be allocated before the range is checked
        let huge = backend.read_partial(FileType::Pack, &id, 4, u32::MAX);
        let past = backend.read_partial(FileType::Pack, &id, 4, 7);
        assert_eq!(&*full.unwrap(), b"0123456789");
        assert!(over_ceiling.unwrap_err().is_code(crate::FILE_TOO_LARGE));
        assert_eq!(&*exact.unwrap(), b"456789");
        assert!(huge.unwrap_err().is_code(crate::RANGE_PAST_END));
        assert!(past.unwrap_err().is_code(crate::RANGE_PAST_END));
        Ok(())
    }
}
