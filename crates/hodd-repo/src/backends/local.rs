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
        FILE_EXISTS, check_existing,
        layout::{ensure_shard_dir, has_entry_named, list_files, sync_dir},
        write_atomically,
    },
    repository::command_input::CommandInput,
};

use crate::{
    ALL_FILE_TYPES, BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult,
    WriteBackend,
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

impl LocalBackend {
    /// Create a new [`LocalBackend`]
    ///
    /// # Arguments
    ///
    /// * `path` - The base path of the backend
    /// * `options` - Additional options for the backend
    ///
    /// # Errors
    ///
    /// * If the directory could not be created.
    ///
    /// # Options
    ///
    /// * `post-create-command` - The command to call after a file was created.
    /// * `post-delete-command` - The command to call after a file was deleted.
    pub fn new(
        path: impl AsRef<str>,
        options: impl IntoIterator<Item = (String, String)>,
    ) -> RusticResult<Self> {
        let path = path.as_ref().into();
        let mut post_create_command = None;
        let mut post_delete_command = None;
        for (option, value) in options {
            match option.as_str() {
                "post-create-command" => {
                    post_create_command = Some(value);
                }
                "post-delete-command" => {
                    post_delete_command = Some(value);
                }
                opt => {
                    warn!("Option {opt} is not supported! Ignoring it.");
                }
            }
        }

        Ok(Self {
            path,
            post_create_command,
            post_delete_command,
        })
    }

    /// Base path of the given file type and id.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Returns
    ///
    /// The base path of the file.
    fn base_path(&self, tpe: FileType, id: &Id) -> PathBuf {
        let hex_id = id.to_hex();
        match tpe {
            FileType::Config => self.path.clone(),
            FileType::Pack => self.path.join("data").join(&hex_id[0..2]),
            _ => self.path.join(tpe.dirname()),
        }
    }

    fn filename(tpe: FileType, id: &Id) -> String {
        match tpe {
            FileType::Config => "config".to_string(),
            _ => id.to_hex().to_string(),
        }
    }

    /// Path to the given file type and id.
    ///
    /// If the file type is `FileType::Pack`, the id will be used to determine the subdirectory.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Returns
    ///
    /// The path to the file.
    fn path(&self, tpe: FileType, id: &Id) -> PathBuf {
        self.base_path(tpe, id).join(Self::filename(tpe, id))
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

        let replace_with = &[filename.to_str().unwrap(), tpe.dirname(), id.as_str()];

        let actual_command = ac.replace_all(command, replace_with);

        debug!("calling {actual_command}...");

        let command: CommandInput = actual_command.parse().map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to parse command input: `{command}` is not a valid command.",
                err,
            )
            .attach_context("command", actual_command)
            .attach_context("replacement", replace_with.join(", "))
            .ask_report()
        })?;

        let status = Command::new(command.command())
            .args(command.args())
            .status()
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::ExternalCommand,
                    "Failed to execute `{command}`. Please check the command and try again.",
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
            return list_files(
                &self.path.join(tpe.dirname()),
                tpe,
                tpe == FileType::Pack,
                sized,
            );
        }
        // The config may be a symbolic link to a file; a dangling one counts as absent.
        let path = self.path.join("config");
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
    /// The listing is strict (see [`list_files`]): a type folder that cannot be read is an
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

    /// Reads full data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If the file could not be found.
    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        trace!("reading tpe: {tpe:?}, id: {id}");
        Ok(fs::read(self.path(tpe, id))
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Failed to read the contents of the file. Please check the file and try again.",
                    err,
                )
                .attach_context("path", self.path(tpe, id).to_string_lossy())
            })?
            .into())
    }

    /// Reads partial data of the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    /// * `offset` - The offset to read from.
    /// * `length` - The length to read.
    ///
    /// # Errors
    ///
    /// * If the file could not be opened.
    /// * If the file could not be sought to the given position.
    /// * If the length of the file could not be converted to u32.
    /// * If the exact length of the file could not be read.
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        trace!("reading tpe: {tpe:?}, id: {id}, offset: {offset}, length: {length}");
        let filename = self.path(tpe, id);
        let mut file = File::open(filename.clone()).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to open the file `{path}`. Please check the file and try again.",
                err,
            )
            .attach_context("path", filename.to_string_lossy())
        })?;
        _ = file.seek(SeekFrom::Start(offset.into())).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to seek to the position `{offset}` in the file `{path}`. Please check the file and try again.",
                err,
            )
            .attach_context("path", self.path(tpe, id).to_string_lossy())
            .attach_context("offset", offset.to_string())
        })?;

        // `length` comes from the index and may be damaged: refuse a range the file
        // cannot hold before allocating for it.
        let file_len = file
            .metadata()
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Failed to get the metadata of the file `{path}`.",
                    err,
                )
                .attach_context("path", filename.to_string_lossy())
            })?
            .len();
        if u64::from(offset) + u64::from(length) > file_len {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "Range `{offset}`+`{length}` is past the end of the file `{path}` ({file_len} bytes).",
            )
            .attach_context("path", filename.to_string_lossy())
            .attach_context("offset", offset.to_string())
            .attach_context("length", length.to_string())
            .attach_context("file_len", file_len.to_string()));
        }

        let mut vec = vec![
            0;
            length.try_into().map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Failed to convert length `{length}` to u64.",
                    err,
                )
                .attach_context("length", length.to_string())
                .ask_report()
            })?
        ];

        file.read_exact(&mut vec).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to read the exact length `{length}` of the file `{path}`. Please check the file and try again.",
                err,
            )
            .attach_context("path", self.path(tpe, id).to_string_lossy())
            .attach_context("length", length.to_string())
        })?;

        Ok(vec.into())
    }
}

impl LocalBackend {
    /// Writes a file atomically; with `new_only` (the content) it must not exist yet.
    fn write_file(
        &self,
        tpe: FileType,
        id: &Id,
        content: BytesList,
        new_only: Option<&Bytes>,
    ) -> RusticResult<()> {
        trace!("writing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        let replaces_existing_config = new_only.is_none()
            && tpe == FileType::Config
            && self.post_delete_command.is_some()
            && filename.exists();
        let parent = self.base_path(tpe, id);

        // Create the type (and for packs the shard) directory if it is missing, but never
        // the repository itself: its durability is `create`'s job, and a missing root is
        // an error. A shard must be a real directory, where the listing looks.
        let type_dir = self.path.join(tpe.dirname());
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
        if tpe == FileType::Pack {
            ensure_shard_dir(&parent)?;
        }

        let size = content.size();
        let published = write_atomically(
            &parent,
            &Self::filename(tpe, id),
            &filename,
            content.reader(),
            Some(size.try_into().expect("size too large for u64")), // should not happen
            new_only.is_none(),
        )?;
        if let Some(expected) = new_only
            && !published
        {
            // The name is taken. Accept it only as the file listing would see it (a regular
            // file, not a link, under exactly this spelling) holding exactly our bytes; it
            // still gets the sync below, so a retry after a failed sync does not skip it.
            let meta = fs::symlink_metadata(&filename).map_err(|err| {
                RusticError::with_source(ErrorKind::InputOutput, "Failed to query `{path}`.", err)
                    .attach_context("path", filename.display().to_string())
            })?;
            let listed = meta.is_file()
                && has_entry_named(&parent, std::ffi::OsStr::new(&Self::filename(tpe, id)))?;
            if !listed {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "`{path}` already exists, but not as a regular file under that spelling.",
                )
                .attach_context("path", filename.display().to_string())
                .attach_error_code(FILE_EXISTS));
            }
            check_existing(tpe, id, &self.read_full(tpe, id)?, expected)?;
        }

        // Make the rename durable: sync the file's directory and each one above it up to
        // the repository root. Done on every write, whoever created those directories, so
        // a shard another writer created but has not synced yet is covered too.
        let mut dir = parent.as_path();
        loop {
            sync_dir(dir).map_err(|err| {
                err.prepend_guidance_line(format!(
                    "{tpe}:{id} was written, but whether it survives a crash is uncertain."
                ))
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
                "Failed to create the directory `{path}`. Please check the path and try again.",
                err,
            )
            .attach_context("path", self.path.display().to_string())
        })?;

        for tpe in ALL_FILE_TYPES {
            let path = self.path.join(tpe.dirname());
            fs::create_dir_all(path.clone()).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create the directory `{path}`. Please check the path and try again.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
        }

        for i in 0u8..=255 {
            ensure_shard_dir(&self.path.join("data").join(hex::encode([i])))?;
        }

        // Make the layout durable: `data/` holds the shard entries, the root the type
        // directories, and every ancestor the entry of the next (any may have just been
        // created, here or by an earlier failed attempt).
        sync_dir(&self.path.join("data"))?;
        let root = fs::canonicalize(&self.path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to resolve the repository path `{path}`.",
                err,
            )
            .attach_context("path", self.path.display().to_string())
        })?;
        for dir in root.ancestors() {
            sync_dir(dir)?;
        }
        Ok(())
    }

    /// Write the given bytes to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    /// * `buf` - The bytes to write.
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
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        self.write_file(tpe, id, content, None)
    }

    /// Publishes a file that must not exist yet: a no-replace rename, and on a taken name
    /// a byte comparison with what is there.
    ///
    /// # Errors
    ///
    /// * See [`WriteBackend::write_new`].
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.write_file(tpe, id, BytesList::from(content.clone()), Some(&content))
    }

    /// Remove the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    ///
    /// # Errors
    ///
    /// * If the file could not be removed.
    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        trace!("removing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        fs::remove_file(&filename).map_err(|err|
            RusticError::with_source(
                ErrorKind::Backend,
                "Failed to remove the file `{path}`. Was the file already removed or is it in use? Please check the file and remove it manually.",
                err
            )
            .attach_context("path", filename.to_string_lossy())
        )?;
        if let Some(command) = &self.post_delete_command
            && let Err(err) = Self::call_command(tpe, id, &filename, command)
        {
            warn!("post-delete: {}", err.display_log());
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        env, fs, process,
        time::{SystemTime, UNIX_EPOCH},
    };

    use crate::{FileType, Id, ReadBackend, WriteBackend};
    use bytes::Bytes;

    use super::LocalBackend;

    #[test]
    fn replacing_config_runs_delete_hook_before_create_hook() {
        let repo = env::temp_dir().join(format!(
            "rustic-local-backend-test-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&repo).unwrap();
        let marker = repo.join("hooks-ran");
        let options = [
            (
                "post-create-command".to_string(),
                format!("sh -c 'printf create >> {}'", marker.display()),
            ),
            (
                "post-delete-command".to_string(),
                format!("sh -c 'printf delete >> {}'", marker.display()),
            ),
        ];
        let backend = LocalBackend::new(repo.to_string_lossy(), options).unwrap();
        backend.create().unwrap();

        backend
            .write_bytes(
                FileType::Config,
                &Id::default(),
                false,
                Bytes::from_static(b"first").into(),
            )
            .unwrap();
        backend
            .write_bytes(
                FileType::Config,
                &Id::default(),
                false,
                Bytes::from_static(b"second").into(),
            )
            .unwrap();

        let hooks_ran = fs::read_to_string(marker).unwrap();
        fs::remove_dir_all(repo).unwrap();
        assert_eq!(hooks_ran, "createdeletecreate");
    }

    #[test]
    fn a_partial_read_past_the_end_of_the_file_is_refused() {
        let repo = env::temp_dir().join(format!(
            "rustic-local-backend-range-test-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&repo).unwrap();
        let backend = LocalBackend::new(repo.to_string_lossy(), []).unwrap();
        backend.create().unwrap();
        let id = Id::random();
        backend
            .write_bytes(
                FileType::Pack,
                &id,
                false,
                Bytes::from_static(b"0123456789").into(),
            )
            .unwrap();

        let exact = backend.read_partial(FileType::Pack, &id, false, 4, 6);
        // a damaged index length must not be allocated before the range is checked
        let huge = backend.read_partial(FileType::Pack, &id, false, 4, u32::MAX);
        let past = backend.read_partial(FileType::Pack, &id, false, 4, 7);
        fs::remove_dir_all(repo).unwrap();
        assert_eq!(&*exact.unwrap(), b"456789");
        assert!(huge.is_err());
        assert!(past.is_err());
    }
}
