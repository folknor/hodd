//! Directory-layout helpers shared by the local backend and the cache: strict listing,
//! shard directory creation and removal of stale temporary files. Directory syncs live
//! in `durable`.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, DirEntry},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

#[cfg(any(target_os = "linux", windows))]
use {log::debug, std::ffi::OsString};

#[cfg(any(target_os = "linux", windows, test))]
use crate::backend::TEMP_INFIX;

use crate::{
    RepositoryWarning,
    backend::{FileType, io_err},
    error::{ErrorKind, RusticError, RusticResult},
    id::{Id, constants::HEX_LEN},
};

/// The filesystem layouts used by the repository and its cache.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RepoLayout {
    Local,
    Cache,
}

impl RepoLayout {
    pub(crate) fn is_sharded(self, tpe: FileType) -> bool {
        matches!(self, Self::Cache) || tpe == FileType::Pack
    }

    pub(crate) fn type_dir(self, root: &Path, tpe: FileType) -> PathBuf {
        if matches!(self, Self::Local) && tpe == FileType::Config {
            root.to_path_buf()
        } else {
            root.join(tpe.dirname())
        }
    }

    pub(crate) fn shard_dir(type_dir: &Path, byte: u8) -> PathBuf {
        type_dir.join(Id::shard_from_byte(byte))
    }

    pub(crate) fn file_dir(self, root: &Path, tpe: FileType, id: &Id) -> PathBuf {
        let dir = self.type_dir(root, tpe);
        if self.is_sharded(tpe) {
            dir.join(id.shard())
        } else {
            dir
        }
    }

    pub(crate) fn filename(self, tpe: FileType, id: &Id) -> String {
        if matches!(self, Self::Local) && tpe == FileType::Config {
            FileType::CONFIG_NAME.to_owned()
        } else {
            id.to_hex().to_string()
        }
    }

    pub(crate) fn file_path(self, root: &Path, tpe: FileType, id: &Id) -> PathBuf {
        self.file_dir(root, tpe, id).join(self.filename(tpe, id))
    }

    /// Lookup inventory for readers and the cache. A missing directory counts as
    /// empty, so a destructive operation must require the directories in the very
    /// listing it acts on. A damage survey also needs its own walk to report stray
    /// names and continue past malformed entries (see `list_files`).
    pub(crate) fn list(
        self,
        root: &Path,
        tpe: FileType,
        sized: bool,
    ) -> RusticResult<Vec<(Id, u32)>> {
        list_files(&self.type_dir(root, tpe), tpe, self.is_sharded(tpe), sized)
    }
}

/// Reads a directory; `Ok(None)` if it does not exist.
fn read_dir_opt(dir: &Path) -> RusticResult<Option<fs::ReadDir>> {
    match fs::read_dir(dir) {
        Ok(rd) => Ok(Some(rd)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err("Failed to list the directory `{path}`.", dir, err)),
    }
}

fn entries(dir: &Path, rd: fs::ReadDir) -> RusticResult<Vec<DirEntry>> {
    rd.map(|e| e.map_err(|err| io_err("Failed to list the directory `{path}`.", dir, err)))
        .collect()
}

/// Lists the files of type `tpe` stored under `dir` with their sizes (if `sized`).
///
/// With `sharded`, `dir` holds two-hex-digit shard directories `<xx>/` holding the files
/// (the pack layout of a repository, and every type in the cache); otherwise `dir` holds the
/// files itself. A file is listed only under its canonical name (the lowercase hex id) and
/// only in the shard of its id, which is where it is read from.
///
/// The listing is strict: errors propagate instead of shortening the list. A missing `dir`
/// is an empty list (a type nothing was written to). It can also be an unmounted volume, so
/// whoever deletes files because a listing is empty must look for signs of that first, as
/// `hodd maintenance` does before prune. Any other failure to read `dir` or a
/// shard, a canonical id in the wrong shard, a shard name that is not a real directory or
/// is spelled in uppercase, or a file whose type or size cannot be read or whose size does
/// not fit `u32` is an error. The one exception: a file that vanishes between the directory
/// read and its query is left out (it was removed concurrently). `dir` itself may be a
/// symbolic link and is followed; links below it are not (a link as a file is ignored, as
/// a shard it is an error). Other names (temporary files, foreign files) are ignored, as
/// are entries that are not shards directly in a sharded `dir`.
///
/// # Errors
///
/// * As above.
fn list_files(
    dir: &Path,
    tpe: FileType,
    sharded: bool,
    sized: bool,
) -> RusticResult<Vec<(Id, u32)>> {
    let Some(rd) = read_dir_opt(dir)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    if !sharded {
        list_flat(dir, rd, tpe, None, sized, &mut out)?;
        return Ok(out);
    }
    for entry in entries(dir, rd)? {
        let name = entry.file_name();
        let Some(shard) = name.to_str().filter(|n| is_hex_byte(n)) else {
            continue;
        };
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|err| io_err("Failed to query the type of `{path}`.", &path, err))?;
        // An uppercase spelling is damage too: on a case-insensitive filesystem writes to
        // `ab` land in an existing `AB`, so skipping it would hide them.
        if !is_shard_name(shard) {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "Shard directory `{path}` is spelled in uppercase. The repository layout is damaged.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if !file_type.is_dir() {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "`{path}` should be a shard directory but is not a directory. The repository layout is damaged.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let rd = fs::read_dir(&path)
            .map_err(|err| io_err("Failed to list the directory `{path}`.", &path, err))?;
        list_flat(&path, rd, tpe, Some(shard), sized, &mut out)?;
    }
    Ok(out)
}

/// The file directories one backend value (with its clones) has prepared for writing, so
/// the work of preparing is done once per directory and not on every write.
///
/// A directory counts as prepared until it is seen missing or replaced by something else.
/// Someone who respells or recreates it between two writes of a running process goes
/// unnoticed here; no restic, rest-server or hodd operation does either, and the next
/// strict listing refuses a respelled shard.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparedDirs(Arc<Mutex<HashSet<PathBuf>>>);

impl PreparedDirs {
    /// Runs `prepare` unless it has succeeded for `dir` before and `dir` is still a
    /// directory. With `follow` a link to a directory counts as one.
    ///
    /// The lock is held throughout: a directory being repaired is not taken for prepared,
    /// and a failed repair leaves it unprepared for every clone.
    ///
    /// # Errors
    ///
    /// * If `prepare` fails.
    pub(crate) fn ensure(
        &self,
        dir: &Path,
        follow: bool,
        prepare: impl FnOnce() -> RusticResult<()>,
    ) -> RusticResult<()> {
        let mut prepared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if prepared.contains(dir) {
            let meta = if follow {
                fs::metadata(dir)
            } else {
                fs::symlink_metadata(dir)
            };
            if meta.is_ok_and(|meta| meta.is_dir()) {
                return Ok(());
            }
            _ = prepared.remove(dir);
        }
        prepare()?;
        _ = prepared.insert(dir.to_path_buf());
        drop(prepared);
        Ok(())
    }
}

/// Creates the shard directory `dir` if missing (its parent must exist) and checks that
/// it is a real directory, not a link or file, so a write lands only where the listing
/// looks.
///
/// # Errors
///
/// * If it could not be created, queried, or is not a directory.
pub(crate) fn ensure_shard_dir(dir: &Path) -> RusticResult<()> {
    match fs::create_dir(dir) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(io_err(
                "Failed to create the directory `{path}`. Does the repository exist?",
                dir,
                err,
            ));
        }
    }
    let meta =
        fs::symlink_metadata(dir).map_err(|err| io_err("Failed to query `{path}`.", dir, err))?;
    if !meta.is_dir() {
        return Err(RusticError::new(
            ErrorKind::Backend,
            "`{path}` should be a shard directory but is not a directory. The repository layout is damaged.",
        )
        .attach_context("path", dir.display().to_string()));
    }
    // On a case-insensitive filesystem `ab` also finds an existing `AB`, which the listing
    // refuses; accept the directory only under its own spelling.
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Ok(());
    };
    if has_entry_named(parent, name)? {
        Ok(())
    } else {
        Err(RusticError::new(
            ErrorKind::Backend,
            "Shard directory `{path}` exists only under another spelling. The repository layout is damaged.",
        )
        .attach_context("path", dir.display().to_string()))
    }
}

/// Whether `dir` has an entry spelled exactly `name`. On a case-insensitive filesystem a
/// path lookup also finds other spellings, which the listing does not accept.
///
/// # Errors
///
/// * If `dir` could not be listed.
pub(crate) fn has_entry_named(dir: &Path, name: &OsStr) -> RusticResult<bool> {
    let rd = fs::read_dir(dir)
        .map_err(|err| io_err("Failed to list the directory `{path}`.", dir, err))?;
    Ok(entries(dir, rd)?.iter().any(|e| e.file_name() == name))
}

pub(crate) fn is_shard_name(name: &str) -> bool {
    is_hex_byte(name) && !name.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_hex_byte(name: &str) -> bool {
    name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn list_flat(
    dir: &Path,
    rd: fs::ReadDir,
    tpe: FileType,
    shard: Option<&str>,
    sized: bool,
    out: &mut Vec<(Id, u32)>,
) -> RusticResult<()> {
    for entry in entries(dir, rd)? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(id) = Id::parse_some(name, tpe) else {
            continue;
        };
        let hex = id.to_hex();
        if hex.as_str() != name {
            debug!("ignoring {name}, not a canonical id, while listing {tpe}");
            continue;
        }
        let path = entry.path();
        // `DirEntry` queries do not follow symbolic links.
        match entry.file_type() {
            Ok(t) if t.is_file() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_err("Failed to query the type of `{path}`.", &path, err)),
        }
        if let Some(shard) = shard
            && id.shard() != shard
        {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "`{path}` is in the wrong shard directory. The repository layout is damaged.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let size = if sized {
            let len = match entry.metadata() {
                Ok(meta) => meta.len(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(io_err("Failed to query the size of `{path}`.", &path, err));
                }
            };
            len.try_into().map_err(|_| {
                RusticError::new(
                    ErrorKind::Backend,
                    "`{path}` has length {length}, more than a repository file can have.",
                )
                .attach_context("path", path.display().to_string())
                .attach_context("length", len.to_string())
            })?
        } else {
            0
        };
        out.push((id, size));
    }
    Ok(())
}

pub(crate) const CACHEDIR_TAG_TEMP_PREFIX: &str = ".CACHEDIR.TAG.tmp-";

/// Age after which a temporary file in the cache is taken to be left by a killed writer.
pub(crate) const STALE_TEMP_AGE: Duration = Duration::from_hours(24);

/// Whether `name` is a temporary file name `write_atomically` gives a cache file:
/// `<64 lowercase hex>-tmp-<suffix>`.
#[cfg(any(target_os = "linux", windows, test))]
fn is_cache_temp_name(name: &str) -> bool {
    name.len() > HEX_LEN + TEMP_INFIX.len()
        && name.as_bytes()[..HEX_LEN]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        && name.as_bytes()[HEX_LEN..].starts_with(TEMP_INFIX.as_bytes())
}

/// Includes Windows junctions and volume mount points.
pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

#[cfg(any(target_os = "linux", windows))]
struct CleanupDir<'a> {
    path: PathBuf,
    report: &'a dyn Fn(RepositoryWarning),
    handle: fs::File,
}

#[cfg(target_os = "linux")]
impl<'a> CleanupDir<'a> {
    fn root(path: &Path, report: &'a dyn Fn(RepositoryWarning)) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;

        let handle = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            report,
            handle,
        })
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        use std::os::fd::AsRawFd;

        let handle = Self::open(self.handle.as_raw_fd(), name)?;
        Ok(Self {
            path: self.path.join(name),
            report: self.report,
            handle,
        })
    }

    // Below the cache base neither links nor mount crossings are followed, including
    // bind mounts on the same device. Plain openat with O_NOFOLLOW cannot enforce the
    // mount boundary. Listing and unlinking use the opened directory even if its
    // original name changes.
    #[allow(unsafe_code)]
    fn open(dir: std::os::fd::RawFd, name: &OsStr) -> io::Result<fs::File> {
        use std::{ffi::CString, os::fd::FromRawFd};

        let name = CString::new(name.as_encoded_bytes())?;
        // Zero initializes mode and any fields the kernel adds to the ABI.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = u64::try_from(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .map_err(io::Error::other)?;
        how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: Both pointers remain valid for the syscall and the size matches how.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir,
                name.as_ptr(),
                &raw const how,
                size_of_val(&how),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = i32::try_from(fd).map_err(io::Error::other)?;
        // SAFETY: A successful openat2 returns a new owned file descriptor.
        Ok(unsafe { fs::File::from_raw_fd(raw) })
    }

    #[allow(unsafe_code)]
    fn names(&self) -> io::Result<Vec<OsString>> {
        use std::{
            ffi::CStr,
            os::{fd::AsRawFd, unix::ffi::OsStringExt},
        };

        // SAFETY: The directory descriptor is live and "." is a valid C string.
        let fd = unsafe {
            libc::openat(
                self.handle.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a newly opened directory descriptor. On success the
        // stream takes ownership. On failure we still own the descriptor.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: fdopendir failed, leaving fd open and owned here.
            _ = unsafe { libc::close(fd) };
            return Err(err);
        }
        let mut names = Vec::new();
        let result = loop {
            // SAFETY: The stream is live and local. Clear this thread's errno
            // so a null result can distinguish end of stream from a read error.
            let entry = unsafe {
                *libc::__errno_location() = 0;
                #[cfg(target_env = "gnu")]
                let entry = libc::readdir64(stream);
                #[cfg(not(target_env = "gnu"))]
                let entry = libc::readdir(stream);
                entry
            };
            if entry.is_null() {
                let err = io::Error::last_os_error();
                break if err.raw_os_error() == Some(0) {
                    Ok(names)
                } else {
                    Err(err)
                };
            }
            // SAFETY: A successful readdir returns a NUL-terminated name valid
            // until the next call on this stream. Copy it before advancing.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        };
        // SAFETY: The stream is still owned here. closedir also closes its fd.
        let closed = unsafe { libc::closedir(stream) };
        if closed < 0 && result.is_ok() {
            return Err(io::Error::last_os_error());
        }
        result
    }

    #[allow(unsafe_code)]
    fn metadata(&self, name: &OsStr) -> io::Result<fs::Metadata> {
        use std::{
            ffi::CString,
            os::fd::{AsRawFd, FromRawFd},
        };

        let name = CString::new(name.as_encoded_bytes())?;
        // SAFETY: The descriptor is live and name is a single C string component.
        let fd = unsafe {
            libc::openat(
                self.handle.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: A successful openat returns a new owned descriptor.
        unsafe { fs::File::from_raw_fd(fd) }.metadata()
    }

    /// There is no unlink by descriptor, so `_stale` cannot be asked again here.
    #[allow(unsafe_code)]
    fn remove_file(
        &self,
        name: &OsStr,
        _stale: impl Fn(&fs::Metadata) -> io::Result<bool>,
    ) -> io::Result<bool> {
        use std::{ffi::CString, os::fd::AsRawFd};

        let name = CString::new(name.as_encoded_bytes())?;
        // SAFETY: The descriptor is live and name is a single C string component.
        // A replaced entry can only be unlinked inside this same directory.
        if unsafe { libc::unlinkat(self.handle.as_raw_fd(), name.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }
}

// Children are opened, checked and deleted relative to the directory's handle, so a renamed
// or redirected path component cannot lead the cleanup elsewhere. No path component is held
// against other processes: denying write sharing on a directory makes their renames into it
// fail, and the base's ancestors include the drive root.
#[cfg(windows)]
impl<'a> CleanupDir<'a> {
    fn root(path: &Path, report: &'a dyn Fn(RepositoryWarning)) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

        // The standard library shares reading, writing and deletion.
        let handle = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        Self::checked(path.to_path_buf(), report, handle)
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES};

        let handle = self.open(name, FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)?;
        Self::checked(self.path.join(name), self.report, handle)
    }

    fn checked(
        path: PathBuf,
        report: &'a dyn Fn(RepositoryWarning),
        handle: fs::File,
    ) -> io::Result<Self> {
        let meta = handle.metadata()?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            path,
            report,
            handle,
        })
    }

    /// Opens an entry of this directory, a link as itself.
    fn open(&self, name: &OsStr, access: u32) -> io::Result<fs::File> {
        use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;

        crate::relative::open(&self.handle, name, access, 0, OBJ_CASE_INSENSITIVE)
    }

    /// Lists by path. The names are only candidates: if the path leads elsewhere by now, they
    /// are still opened relative to the handle, where they are missing or name a file that is
    /// checked like any other.
    fn names(&self) -> io::Result<Vec<OsString>> {
        Ok(fs::read_dir(&self.path)?
            .filter_map(|entry| match entry {
                Ok(entry) => Some(entry.file_name()),
                Err(err) => {
                    self.report_error("list", &self.path, &err);
                    None
                }
            })
            .collect())
    }

    fn metadata(&self, name: &OsStr) -> io::Result<fs::Metadata> {
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

        self.open(name, FILE_READ_ATTRIBUTES)?.metadata()
    }

    /// Asks `stale` again on the handle that deletes, since the name may have been given to
    /// another file. Returns whether the file was removed.
    #[allow(unsafe_code)]
    fn remove_file(
        &self,
        name: &OsStr,
        stale: impl Fn(&fs::Metadata) -> io::Result<bool>,
    ) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FileDispositionInfo,
            SetFileInformationByHandle,
        };

        let file = self.open(name, FILE_READ_ATTRIBUTES | DELETE)?;
        if !stale(&file.metadata()?)? {
            return Ok(false);
        }
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        let size = u32::try_from(size_of_val(&info)).map_err(io::Error::other)?;
        // SAFETY: the handle is live and `info` is a FILE_DISPOSITION_INFO of `size` bytes.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }
}

#[cfg(any(target_os = "linux", windows))]
impl CleanupDir<'_> {
    fn is_not_repository(&self) -> bool {
        let name = OsStr::new(FileType::CONFIG_NAME);
        match self.metadata(name) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => true,
            Err(err) => {
                self.report_error("query", &self.path.join(name), &err);
                false
            }
            Ok(_) => false,
        }
    }

    fn listed_names(&self) -> Vec<OsString> {
        self.names().unwrap_or_else(|err| {
            (self.report)(RepositoryWarning::CacheMaintenanceFailed {
                message: format!("cache: cannot list {}: {err}", self.path.display()),
            });
            Vec::new()
        })
    }

    fn report_error(&self, what: &str, path: &Path, err: &io::Error) {
        if err.kind() != io::ErrorKind::NotFound {
            (self.report)(RepositoryWarning::CacheMaintenanceFailed {
                message: format!("cache: cannot {what} {}: {err}", path.display()),
            });
        }
    }

    fn remove_stale_files(
        &self,
        now: SystemTime,
        max_age: Duration,
        matches_name: impl Fn(&str) -> bool,
    ) {
        let stale = |meta: &fs::Metadata| -> io::Result<bool> {
            Ok(meta.is_file()
                && !is_link(meta)
                && now.duration_since(meta.modified()?).unwrap_or_default() >= max_age)
        };
        for name in self.listed_names() {
            if !name.to_str().is_some_and(&matches_name) {
                continue;
            }
            let path = self.path.join(&name);
            match self.metadata(&name).and_then(|meta| stale(&meta)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    self.report_error("query", &path, &err);
                    continue;
                }
            }
            match self.remove_file(&name, stale) {
                Ok(true) => debug!("cache: removed stale {}", path.display()),
                Ok(false) => {}
                Err(err) => self.report_error("remove", &path, &err),
            }
        }
    }
}

/// Best-effort eviction of stale tag temporaries at the cache base and stale
/// file temporaries in this repository's cache shards. A writer stalled beyond
/// the cutoff can lose its temporary. The store copy is unaffected.
///
/// The base is opened once, following links as every other use of the cache does, so the
/// directory a configured link leads to now is the one cleaned. Everything below is reached
/// from that handle without following links, and a directory with a repository config is
/// left alone, so no alias leads to the files of a local repository.
///
/// Linux needs `openat2` for that, since `openat` cannot refuse a bind mount. Where the
/// kernel or a sandbox lacks it, cleanup is skipped with a warning and temporaries of
/// killed writers stay. That is accepted: they cost space only. Other platforms than Linux
/// and Windows skip it too.
pub(crate) fn remove_stale_cache_temps(
    root: &Path,
    max_age: Duration,
    report: &dyn Fn(RepositoryWarning),
) {
    #[cfg(any(target_os = "linux", windows))]
    {
        let Some(base) = root.parent() else {
            report(RepositoryWarning::CacheMaintenanceFailed {
                message: format!(
                    "cache: skipping stale temporary cleanup for {}: missing cache base",
                    root.display()
                ),
            });
            return;
        };
        let base = match CleanupDir::root(base, report) {
            Ok(base) => base,
            Err(err) => {
                report(RepositoryWarning::CacheMaintenanceFailed {
                    message: format!(
                        "cache: skipping stale temporary cleanup at {}: {err}",
                        base.display()
                    ),
                });
                return;
            }
        };
        if let Some(name) = root.file_name() {
            remove_stale_in_root(&base, name, max_age);
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = max_age;
        report(RepositoryWarning::CacheMaintenanceFailed {
            message: format!(
                "cache: skipping stale temporary cleanup for {}: unsupported platform",
                root.display()
            ),
        });
    }
}

#[cfg(any(target_os = "linux", windows))]
fn remove_stale_in_root(base: &CleanupDir<'_>, name: &OsStr, max_age: Duration) {
    // A local repository has a flat config file. Refuse to sweep such a
    // directory whether it is configured as the base or as a repository cache.
    if !base.is_not_repository() {
        return;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "temp age is file mtime against the wall clock, the only clock mtimes share"
    )]
    let now = SystemTime::now();
    let root = match base.child(name) {
        Ok(root) => root,
        Err(err) => {
            (base.report)(RepositoryWarning::CacheMaintenanceFailed {
                message: format!(
                    "cache: skipping stale shard cleanup at {}: {err}",
                    base.path.join(name).display()
                ),
            });
            return;
        }
    };
    if !root.is_not_repository() {
        return;
    }
    base.remove_stale_files(now, max_age, |name| {
        crate::durable::is_temp_name(name, CACHEDIR_TAG_TEMP_PREFIX)
    });
    for tpe in crate::backend::DIRECTORY_FILE_TYPES {
        let dirname = tpe.dirname();
        let tdir = match root.child(dirname.as_ref()) {
            Ok(tdir) => tdir,
            Err(err) => {
                root.report_error("open", &root.path.join(dirname), &err);
                continue;
            }
        };
        for shard in tdir.listed_names() {
            if !shard.to_str().is_some_and(is_shard_name) {
                continue;
            }
            match tdir.child(&shard) {
                Ok(shard) => shard.remove_stale_files(now, max_age, is_cache_temp_name),
                Err(err) => tdir.report_error("open", &tdir.path.join(&shard), &err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn hex(c: char) -> String {
        std::iter::repeat_n(c, HEX_LEN).collect()
    }

    #[test]
    fn a_directory_is_prepared_again_after_a_failure_or_once_gone() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let dir = tmp.path().join("aa");
        let prepared = PreparedDirs::default();
        let shared = prepared.clone();
        let runs = std::cell::Cell::new(0);
        let prepare = || {
            runs.set(runs.get() + 1);
            ensure_shard_dir(&dir)
        };

        fs::write(&dir, b"file")?;
        assert!(prepared.ensure(&dir, false, prepare).is_err());
        fs::remove_file(&dir)?;
        prepared.ensure(&dir, false, prepare)?;
        shared.ensure(&dir, false, prepare)?;
        assert_eq!(runs.get(), 2);

        fs::remove_dir(&dir)?;
        fs::write(&dir, b"file")?;
        assert!(prepared.ensure(&dir, false, prepare).is_err());
        fs::remove_file(&dir)?;
        fs::create_dir(&dir)?;
        // The directory is back, but the failed attempt had already unmarked it.
        prepared.ensure(&dir, false, prepare)?;
        assert_eq!(runs.get(), 4);
        Ok(())
    }

    #[test]
    fn missing_dir_lists_empty() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let list = list_files(&tmp.path().join("nope"), FileType::Index, false, true).unwrap();
        assert_eq!(list, Vec::new());
        Ok(())
    }

    #[test]
    fn only_canonical_names_in_their_shard_are_listed() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let shard = tmp.path().join("aa");
        fs::create_dir(&shard).unwrap();
        fs::write(shard.join(hex('a')), b"123").unwrap();
        fs::write(shard.join(format!("{}-tmp-x", hex('a'))), b"1").unwrap();
        fs::write(shard.join(hex('B')), b"1").unwrap();
        fs::write(tmp.path().join(hex('b')), b"1").unwrap();
        let list = list_files(tmp.path(), FileType::Pack, true, true).unwrap();
        assert_eq!(list, vec![(hex('a').parse().unwrap(), 3)]);
        Ok(())
    }

    #[test]
    fn a_file_in_the_wrong_shard_is_an_error() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let shard = tmp.path().join("bb");
        fs::create_dir(&shard).unwrap();
        fs::write(shard.join(hex('a')), b"1").unwrap();
        assert!(list_files(tmp.path(), FileType::Pack, true, false).is_err());
        Ok(())
    }

    #[test]
    fn a_shard_that_is_not_a_directory_is_an_error() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        fs::write(tmp.path().join("aa"), b"1").unwrap();
        assert!(list_files(tmp.path(), FileType::Pack, true, false).is_err());
        Ok(())
    }

    #[test]
    fn a_type_path_that_is_a_file_is_an_error() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let path = tmp.path().join("index");
        fs::write(&path, b"1").unwrap();
        assert!(list_files(&path, FileType::Index, false, false).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_dir_is_an_error() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = hodd_test_fixture::TestDir::new()?;
        let dir = tmp.path().join("index");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(hex('a')), b"1").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads anything; the test proves nothing there.
        let readable = fs::read_dir(&dir).is_ok();
        let result = list_files(&dir, FileType::Index, false, true);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert!(result.is_err());
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn only_stale_cache_temps_are_removed() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let root = tmp.path().join("repo");
        let shard = root.join("index").join("aa");
        fs::create_dir_all(&shard)?;
        let file = shard.join(hex('a'));
        let leftover = shard.join(format!("{}-tmp-xyz", hex('a')));
        let other = shard.join("other-tmp-xyz");
        let tag_name = format!("{CACHEDIR_TAG_TEMP_PREFIX}{}", "a".repeat(32));
        let tag_leftover = tmp.path().join(&tag_name);
        let misplaced_tag_temp = shard.join(&tag_name);
        let tag = tmp.path().join("CACHEDIR.TAG");
        let wrong_case = tmp
            .path()
            .join(format!("{CACHEDIR_TAG_TEMP_PREFIX}{}", "C".repeat(32)));
        let wrong_suffix = tmp.path().join(format!("{tag_name}0"));
        let tag_dir = tmp
            .path()
            .join(format!("{CACHEDIR_TAG_TEMP_PREFIX}{}", "b".repeat(32)));
        fs::create_dir(&tag_dir)?;
        let kept = [
            file,
            other,
            misplaced_tag_temp,
            tag,
            wrong_case,
            wrong_suffix,
        ];
        for p in kept.iter().chain([&leftover, &tag_leftover]) {
            fs::write(p, b"1")?;
        }
        remove_stale_cache_temps(&root, STALE_TEMP_AGE, &crate::repository::log_read_warning);
        assert!(leftover.exists());
        assert!(tag_leftover.exists());
        remove_stale_cache_temps(&root, Duration::ZERO, &crate::repository::log_read_warning);
        assert!(!leftover.exists());
        assert!(!tag_leftover.exists());
        assert!(tag_dir.is_dir());
        for p in kept {
            assert!(p.exists(), "removed {}", p.display());
        }

        fs::write(tmp.path().join(FileType::CONFIG_NAME), b"repository")?;
        fs::write(&tag_leftover, b"1")?;
        remove_stale_cache_temps(&root, Duration::ZERO, &crate::repository::log_read_warning);
        assert!(tag_leftover.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_cache_cleanup_uses_the_pinned_base_after_rename() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let base = dir.path().join("cache");
        let moved = dir.path().join("moved");
        let repo = Path::new("repo");
        let name = repo.as_os_str();
        let tag_temp = format!("{CACHEDIR_TAG_TEMP_PREFIX}{}", "a".repeat(32));
        let shard = repo.join("index").join("aa");
        let file_temp = shard.join(format!("{}-tmp-xyz", hex('a')));

        fs::create_dir_all(base.join(&shard))?;
        fs::write(base.join(&tag_temp), b"killed writer")?;
        fs::write(base.join(&file_temp), b"killed writer")?;
        let pinned = CleanupDir::root(&base, &crate::repository::log_read_warning)?;
        fs::rename(&base, &moved)?;
        fs::create_dir_all(base.join(&shard))?;
        fs::write(base.join(&tag_temp), b"replacement")?;
        fs::write(base.join(&file_temp), b"replacement")?;

        remove_stale_in_root(&pinned, name, Duration::ZERO);

        assert!(!moved.join(&tag_temp).exists());
        assert!(!moved.join(&file_temp).exists());
        assert_eq!(fs::read(base.join(&tag_temp))?, b"replacement");
        assert_eq!(fs::read(base.join(&file_temp))?, b"replacement");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_cache_cleanup_skips_links_at_every_level() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = hodd_test_fixture::TestDir::new()?;
        let store = dir.path().join("store");
        let data = RepoLayout::Local.type_dir(&store, FileType::Pack);
        let shard = data.join("aa");
        fs::create_dir_all(&shard)?;
        let temp = shard.join(format!("{}-tmp-live", hex('a')));
        fs::write(&temp, b"writer")?;

        let alias = dir.path().join("alias");
        symlink(&store, &alias)?;
        remove_stale_cache_temps(&alias, Duration::ZERO, &crate::repository::log_read_warning);
        assert!(temp.exists());

        let base = dir.path().join("cache");
        let cache = base.join("repo");
        fs::create_dir_all(&cache)?;
        let tag_link = base.join(format!("{CACHEDIR_TAG_TEMP_PREFIX}{}", "a".repeat(32)));
        symlink(&temp, &tag_link)?;
        symlink(&data, RepoLayout::Cache.type_dir(&cache, FileType::Pack))?;
        let index = RepoLayout::Cache.type_dir(&cache, FileType::Index);
        fs::create_dir(&index)?;
        symlink(&shard, index.join("aa"))?;
        let snapshots = RepoLayout::Cache
            .type_dir(&cache, FileType::Snapshot)
            .join("aa");
        fs::create_dir_all(&snapshots)?;
        let file_link = snapshots.join(format!("{}-tmp-link", hex('a')));
        symlink(&temp, &file_link)?;
        remove_stale_cache_temps(&cache, Duration::ZERO, &crate::repository::log_read_warning);
        assert_eq!(fs::read(&temp)?, b"writer");
        assert!(fs::symlink_metadata(&file_link)?.file_type().is_symlink());
        assert!(fs::symlink_metadata(&tag_link)?.file_type().is_symlink());

        fs::write(store.join(FileType::CONFIG_NAME), b"repository")?;
        remove_stale_cache_temps(&store, Duration::ZERO, &crate::repository::log_read_warning);
        assert!(temp.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_cache_cleanup_follows_a_link_above_the_cache() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let real = dir.path().join("real");
        let shard = RepoLayout::Cache
            .type_dir(&real.join("cache").join("repo"), FileType::Index)
            .join("aa");
        fs::create_dir_all(&shard)?;
        let temp = shard.join(format!("{}-tmp-xyz", hex('a')));
        fs::write(&temp, b"killed writer")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link)?;

        let warnings = std::cell::RefCell::new(Vec::new());
        let root = link.join("cache").join("repo");
        remove_stale_cache_temps(&root, Duration::ZERO, &|w| warnings.borrow_mut().push(w));
        assert!(!temp.exists());
        // The type directories this cache does not have are no reason to warn.
        assert_eq!(warnings.into_inner(), []);
        Ok(())
    }

    /// Other processes must be able to rename files into the directories, and the directories
    /// themselves, while the cleanup has them open. It then stays in the ones it opened.
    #[cfg(windows)]
    #[test]
    fn stale_cache_cleanup_holds_nothing_against_other_processes() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let base = dir.path().join("cache");
        let shard = RepoLayout::Cache
            .type_dir(Path::new("repo"), FileType::Index)
            .join("aa");
        let name = format!("{}-tmp-xyz", hex('a'));
        fs::create_dir_all(base.join(&shard))?;
        fs::write(base.join(&shard).join(&name), b"killed writer")?;
        let report = &crate::repository::log_read_warning;
        let opened = CleanupDir::root(&base, report)?
            .child("repo".as_ref())?
            .child(FileType::Index.dirname().as_ref())?
            .child("aa".as_ref())?;

        let outside = dir.path().join("outside");
        fs::write(&outside, b"new")?;
        fs::rename(&outside, base.join(&shard).join(hex('a')))?;
        let moved = dir.path().join("moved");
        fs::create_dir(&moved)?;
        fs::rename(base.join(&shard), moved.join("aa"))?;
        fs::create_dir(base.join(&shard))?;
        fs::write(base.join(&shard).join(&name), b"replacement")?;

        opened.remove_stale_files(SystemTime::UNIX_EPOCH, Duration::ZERO, is_cache_temp_name);
        assert!(!moved.join("aa").join(&name).exists());
        assert_eq!(fs::read(base.join(&shard).join(&name))?, b"replacement");
        Ok(())
    }

    #[test]
    fn cache_temp_name_matches_atomic_file_writer() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let file = super::super::AtomicFile::new(tmp.path(), &hex('a'), None)?;
        let name = fs::read_dir(tmp.path())?
            .next()
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("missing temporary file"))?
            .file_name();
        assert!(name.to_str().is_some_and(is_cache_temp_name));
        drop(file);
        assert!(fs::read_dir(tmp.path())?.next().is_none());
        Ok(())
    }
}
