use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
};

use aho_corasick::AhoCorasick;
use bytes::Bytes;
use log::{debug, trace, warn};

use crate::{
    backend::{
        FILE_EXISTS, FileSink, check_at_most, check_range, existing_file_conflict, io_err,
        layout::{RepoLayout, ensure_shard_dir, has_entry_named, sync_dir},
        write_atomically,
    },
    repository::command_input::CommandInput,
};

use crate::{
    ALL_FILE_TYPES, BackendFile, BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError,
    RusticResult, WriteBackend,
};

/// A local backend.
#[derive(Clone, Debug)]
pub struct LocalBackend {
    /// The base path of the backend.
    path: PathBuf,
    /// The command to call after a file was created.
    post_create_command: Option<String>,
    /// The command to call after a file was deleted.
    post_delete_command: Option<String>,
}

/// Commands a [`LocalBackend`] runs after it creates or deletes a repository file.
#[derive(Clone, Debug, Default)]
pub struct LocalHooks {
    /// The command to call after a file was created.
    pub post_create_command: Option<String>,
    /// The command to call after a file was deleted.
    pub post_delete_command: Option<String>,
}

impl LocalBackend {
    /// Create a new [`LocalBackend`]
    ///
    /// # Arguments
    ///
    /// * `path` - The base path of the backend
    /// * `hooks` - The commands to run after files are created or deleted
    ///
    /// # Errors
    ///
    /// * If the directory could not be created.
    pub fn new(path: impl AsRef<str>, hooks: LocalHooks) -> RusticResult<Self> {
        let LocalHooks {
            post_create_command,
            post_delete_command,
        } = hooks;
        Ok(Self {
            path: path.as_ref().into(),
            post_create_command,
            post_delete_command,
        })
    }

    fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
        RepoLayout::Local.file_path(&self.path, tpe, id)
    }

    /// Call the given command.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `filename` - The path to the file.
    /// * `command` - The command to call.
    ///
    /// # Errors
    ///
    /// * If the patterns could not be compiled.
    /// * If the command could not be parsed.
    /// * If the command could not be executed.
    /// * If the command was not successful.
    ///
    /// # Notes
    ///
    /// The following placeholders are supported:
    /// * `%file` - The path to the file.
    /// * `%type` - The type of the file.
    /// * `%id` - The id of the file.
    fn call_command(tpe: FileType, id: &Id, filename: &Path, command: &str) -> RusticResult<()> {
        let id = id.to_hex();

        let patterns = &["%file", "%type", "%id"];

        let ac = AhoCorasick::new(patterns).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Experienced an error building AhoCorasick automaton for command replacement.",
                err,
            )
            .ask_report()
        })?;

        let filename = filename.to_str().ok_or_else(|| {
            RusticError::new(
                ErrorKind::ExternalCommand,
                "The local backend hook path `{path}` is not valid UTF-8.",
            )
            .attach_context("path", filename.display().to_string())
        })?;
        let replace_with = &[filename, tpe.dirname(), id.as_str()];

        // Split the configured template first and substitute within each word, so spaces
        // or quotes in the repository path cannot change the argument boundaries.
        let template: CommandInput = command.parse().map_err(|err| {
            RusticError::with_source(
                ErrorKind::ExternalCommand,
                "Failed to parse command input: `{command}` is not a valid command.",
                err,
            )
            .attach_context("command", command.to_string())
        })?;
        let command = template.map_words(|word| ac.replace_all(word, replace_with));

        debug!("calling {command}...");

        let status = Command::new(command.command())
            .args(command.args())
            .status()
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::ExternalCommand,
                    "Failed to execute the local backend hook `{command}`.",
                    err,
                )
                .attach_context("command", command.to_string())
            })?;

        if !status.success() {
            return Err(RusticError::new(
                ErrorKind::ExternalCommand,
                "Command was not successful: `{command}` failed with status `{status}`.",
            )
            .attach_context("command", command.to_string())
            .attach_context("file_name", replace_with[0])
            .attach_context("file_type", replace_with[1])
            .attach_context("id", replace_with[2])
            .attach_context("status", status.to_string()));
        }
        Ok(())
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
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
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
        let mut location = "local:".to_string();
        location.push_str(&self.path.to_string_lossy());
        location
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
        trace!("reading tpe: {tpe:?}, id: {id}");
        let path = self.path(tpe, id);
        let read_error = |err| io_err("Failed to read the file `{path}`.", &path, err);
        let file = File::open(&path).map_err(read_error)?;
        check_at_most(tpe, id, file.metadata().map_err(read_error)?.len(), limit)?;
        let mut data = Vec::new();
        _ = file
            .take(u64::from(limit) + 1)
            .read_to_end(&mut data)
            .map_err(read_error)?;
        check_at_most(tpe, id, data.len() as u64, limit)?;
        Ok(data.into())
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
        trace!("reading tpe: {tpe:?}, id: {id}, offset: {offset}, length: {length}");
        let path = self.path(tpe, id);
        let mut file = File::open(&path)
            .map_err(|err| io_err("Failed to open the file `{path}`.", &path, err))?;
        let file_len = file
            .metadata()
            .map_err(|err| io_err("Failed to query the file `{path}`.", &path, err))?
            .len();
        check_range(tpe, id, offset, length, file_len)
            .map_err(|err| err.attach_context("path", path.display().to_string()))?;
        _ = file.seek(SeekFrom::Start(offset.into())).map_err(|err| {
            io_err("Failed to seek to offset {offset} in `{path}`.", &path, err)
                .attach_context("offset", offset.to_string())
        })?;

        let mut vec = vec![0; length as usize];
        file.read_exact(&mut vec).map_err(|err| {
            io_err(
                "Failed to read {length} bytes at offset {offset} from `{path}`.",
                &path,
                err,
            )
            .attach_context("length", length.to_string())
            .attach_context("offset", offset.to_string())
        })?;
        Ok(vec.into())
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
        trace!("writing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        let replaces_existing_config =
            replace && self.post_delete_command.is_some() && filename.exists();
        let parent = RepoLayout::Local.file_dir(&self.path, tpe, id);

        // Create the type (and for packs the shard) directory if it is missing, but never
        // the repository itself: its durability is `create`'s job, and a missing root is
        // an error. A shard must be a real directory, where the listing looks.
        let type_dir = RepoLayout::Local.type_dir(&self.path, tpe);
        if tpe != FileType::Config {
            match fs::create_dir(&type_dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to create the directory `{path}`. Does the repository exist?",
                        err,
                    )
                    .attach_context("path", type_dir.display().to_string()));
                }
            }
        }
        if RepoLayout::Local.is_sharded(tpe) {
            ensure_shard_dir(&parent)?;
        }

        let basename = RepoLayout::Local.filename(tpe, id);
        let size = content.size();
        let published = write_atomically(
            &parent,
            &basename,
            &filename,
            content.clone().reader(),
            Some(size.try_into().expect("size too large for u64")), // should not happen
            replace,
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

        // Make the rename durable: sync the file's directory and each one above it up to
        // the repository root. Done on every write, whoever created those directories, so
        // a shard another writer created but has not synced yet is covered too. On Windows
        // this does nothing: our own publish was a write-through rename, but a file another
        // writer published (the not-`published` path) and the directories above are not
        // made durable here, since Windows documents no directory flush.
        let mut dir = parent.as_path();
        loop {
            sync_dir(dir).map_err(|err| {
                err.prepend_guidance_line(
                    "{written_type}:{written_id} was written, but whether it survives a crash is uncertain.",
                )
                .attach_context("written_type", tpe.to_string())
                .attach_context("written_id", id.to_string())
            })?;
            if dir == self.path {
                break;
            }
            match dir.parent() {
                Some(up) => dir = up,
                None => break,
            }
        }

        // Replacing the config bypasses `remove`, so invoke its hook explicitly.
        if replaces_existing_config
            && let Some(command) = &self.post_delete_command
            && let Err(err) = Self::call_command(tpe, id, &filename, command)
        {
            warn!("post-delete: {}", err.display_log());
        }

        if published
            && let Some(command) = &self.post_create_command
            && let Err(err) = Self::call_command(tpe, id, &filename, command)
        {
            warn!("post-create: {}", err.display_log());
        }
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

        for tpe in ALL_FILE_TYPES {
            let path = RepoLayout::Local.type_dir(&self.path, tpe);
            fs::create_dir_all(path.clone()).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create the repository directory `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
        }

        let pack_dir = RepoLayout::Local.type_dir(&self.path, FileType::Pack);
        for i in 0..=u8::MAX {
            ensure_shard_dir(&RepoLayout::shard_dir(&pack_dir, i))?;
        }

        // Make the layout durable: `data/` holds the shard entries, the root the type
        // directories, and every ancestor the entry of the next (any may have just been
        // created, here or by an earlier failed attempt).
        sync_dir(&pack_dir)?;
        let root = fs::canonicalize(&self.path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to resolve the repository path `{path}`.",
                err,
            )
            .attach_context("path", self.path.display().to_string())
        })?;
        // `sync_dir` does nothing on Windows, so the prefixed drive-root ancestors that
        // canonicalize gives there are never opened; a Windows directory flush would have
        // to handle them.
        for dir in root.ancestors() {
            sync_dir(dir)?;
        }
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
    /// * If the length of the bytes could not be converted to u64.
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

    /// Remove the given file.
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
        trace!("removing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        fs::remove_file(&filename).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to remove the repository file `{path}`.",
                err,
            )
            .attach_context("path", filename.to_string_lossy())
        })?;
        if let Some(command) = &self.post_delete_command
            && let Err(err) = Self::call_command(tpe, id, &filename, command)
        {
            warn!("post-delete: {}", err.display_log());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{BackendFile, BytesList, FILE_EXISTS, FileType, Id, ReadBackend, WriteBackend};
    use bytes::Bytes;

    use super::{LocalBackend, LocalHooks};

    #[cfg(unix)]
    #[test]
    fn replacing_config_runs_delete_hook_before_create_hook() {
        let repo = tempfile::tempdir().unwrap();
        let marker = repo.path().join("hooks-ran");
        let marker_arg = shell_words::quote(marker.to_str().unwrap());
        let hooks = LocalHooks {
            post_create_command: Some(format!("sh -c 'printf create >> \"$1\"' sh {marker_arg}")),
            post_delete_command: Some(format!("sh -c 'printf delete >> \"$1\"' sh {marker_arg}")),
        };
        let backend = LocalBackend::new(repo.path().to_str().unwrap(), hooks).unwrap();
        backend.create().unwrap();

        backend
            .write_bytes(
                BackendFile::Config,
                &Id::default(),
                Bytes::from_static(b"first").into(),
            )
            .unwrap();
        backend
            .write_bytes(
                BackendFile::Config,
                &Id::default(),
                Bytes::from_static(b"second").into(),
            )
            .unwrap();

        let hooks_ran = std::fs::read_to_string(marker).unwrap();
        assert_eq!(hooks_ran, "createdeletecreate");
    }

    #[test]
    fn content_addressed_writes_preserve_an_occupied_path() {
        let repo = tempfile::tempdir().unwrap();
        let backend =
            LocalBackend::new(repo.path().to_str().unwrap(), LocalHooks::default()).unwrap();
        backend.create().unwrap();
        let id = Id::random();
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
    }

    #[test]
    fn a_partial_read_past_the_end_of_the_file_is_refused() {
        let repo = tempfile::tempdir().unwrap();
        let backend =
            LocalBackend::new(repo.path().to_str().unwrap(), LocalHooks::default()).unwrap();
        backend.create().unwrap();
        let id = Id::random();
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
        assert!(huge.is_err());
        assert!(past.is_err());
    }
}
