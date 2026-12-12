//! Directory-layout helpers shared by the local backend and the cache: strict listing,
//! directory syncs and removal of stale temporary files.

use std::{
    fs::{self, DirEntry},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[cfg(any(target_os = "linux", windows))]
use log::{debug, warn};

#[cfg(any(target_os = "linux", windows, test))]
use crate::backend::TEMP_INFIX;

use crate::{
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
/// is an empty list (a type nothing was written to). Any other failure to read `dir` or a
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
pub(crate) fn has_entry_named(dir: &Path, name: &std::ffi::OsStr) -> RusticResult<bool> {
    let rd = fs::read_dir(dir)
        .map_err(|err| io_err("Failed to list the directory `{path}`.", dir, err))?;
    Ok(entries(dir, rd)?.iter().any(|e| e.file_name() == name))
}

fn is_shard_name(name: &str) -> bool {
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

/// Syncs `dir` itself, so the directory entries created or renamed in it survive a crash.
///
/// On Windows this does nothing. A file's rename is made durable by the write-through
/// rename that publishes it (`durable`), but Windows documents no flush for a directory
/// handle, so a newly created directory's own entry is not made durable by anything
/// (an open limitation).
///
/// # Errors
///
/// * If the directory could not be opened or synced.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
pub(crate) fn sync_dir(dir: &Path) -> RusticResult<()> {
    #[cfg(unix)]
    {
        crate::durable::sync_dir(dir)
            .map_err(|err| io_err("Failed to sync the directory `{path}` to disk.", dir, err))?;
    }
    #[cfg(not(unix))]
    {
        _ = dir;
    }
    Ok(())
}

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
struct CleanupDir {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    handle: fs::File,
    #[cfg(windows)]
    _handle: fs::File,
}

#[cfg(target_os = "linux")]
impl CleanupDir {
    fn root(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = std::path::absolute(parent)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = Self::open(libc::AT_FDCWD, parent.as_os_str(), 0)?;
        parent.child(name)
    }

    fn child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        use std::os::fd::AsRawFd;

        Self::open(self.handle.as_raw_fd(), name, libc::RESOLVE_NO_XDEV)
    }

    // Linux resolves the entire path without links. Below the cache base it also
    // refuses mount crossings, including bind mounts on the same device. Listing
    // and unlinking use the opened directory even if its original name changes.
    #[allow(unsafe_code)]
    fn open(dir: std::os::fd::RawFd, name: &std::ffi::OsStr, resolve: u64) -> io::Result<Self> {
        use std::{ffi::CString, os::fd::FromRawFd};

        let name = CString::new(name.as_encoded_bytes())?;
        // Zero initializes mode and any fields the kernel adds to the ABI.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = u64::try_from(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .map_err(io::Error::other)?;
        how.resolve = resolve | libc::RESOLVE_NO_SYMLINKS;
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
        let handle = unsafe { fs::File::from_raw_fd(raw) };
        Ok(Self {
            path: PathBuf::from(format!("/proc/self/fd/{raw}")),
            handle,
        })
    }
}

#[cfg(windows)]
impl CleanupDir {
    fn child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        Self::open(self.path.join(name))
    }

    fn open(path: PathBuf) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };

        // Keep the handle open without write or delete sharing to pin this path component
        // while its descendants are opened, enumerated or used for removal.
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        let meta = handle.metadata()?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            path,
            _handle: handle,
        })
    }
}

/// Best-effort eviction of stale regular temporary files in cache shards.
/// A cache writer stalled beyond the cutoff can lose its temporary file. The
/// store copy is unaffected. Skip eviction when safe traversal is unavailable.
pub(crate) fn remove_stale_cache_temps(root: &Path, max_age: Duration) {
    #[cfg(target_os = "linux")]
    if let Ok(root) = CleanupDir::root(root) {
        remove_stale_in_root(&root, max_age);
    }
    #[cfg(windows)]
    {
        let Ok(root) = std::path::absolute(root) else {
            return;
        };
        #[expect(
            clippy::needless_collect,
            reason = "ancestor traversal must start at the drive root"
        )]
        let ancestors: Vec<_> = root.ancestors().collect();
        let Ok(dirs) = ancestors
            .into_iter()
            .rev()
            .filter(|p| p.has_root())
            .map(|p| CleanupDir::open(p.to_path_buf()))
            .collect::<io::Result<Vec<_>>>()
        else {
            return;
        };
        if let Some(root) = dirs.last() {
            remove_stale_in_root(root, max_age);
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = (root, max_age);
}

#[cfg(any(target_os = "linux", windows))]
fn remove_stale_in_root(root: &CleanupDir, max_age: Duration) {
    // A local repository has a flat config file. This also covers an alias
    // established above the cache base or a cache path that names the store directly.
    if !matches!(
        fs::symlink_metadata(root.path.join(FileType::CONFIG_NAME)),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ) {
        return;
    }
    let warn_err = |what: &str, path: &Path, err: &io::Error| {
        if err.kind() != io::ErrorKind::NotFound {
            warn!("cache: cannot {what} {}: {err}", path.display());
        }
    };
    let read = |path: &Path| match fs::read_dir(path) {
        Ok(rd) => rd
            .filter_map(|e| e.inspect_err(|err| warn_err("list", path, err)).ok())
            .collect(),
        Err(err) => {
            warn_err("list", path, &err);
            Vec::new()
        }
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "temp age is file mtime against the wall clock, the only clock mtimes share"
    )]
    let now = SystemTime::now();
    for tpe in crate::ALL_FILE_TYPES {
        let Ok(tdir) = root.child(tpe.dirname().as_ref()) else {
            continue;
        };
        for shard in read(&tdir.path) {
            let name = shard.file_name();
            if !name.to_str().is_some_and(is_shard_name) {
                continue;
            }
            let Ok(shard) = tdir.child(&name) else {
                continue;
            };
            for entry in read(&shard.path) {
                if !entry.file_name().to_str().is_some_and(is_cache_temp_name) {
                    continue;
                }
                let path = entry.path();
                // Does not follow a link: a link is not a file here.
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(err) => {
                        warn_err("query", &path, &err);
                        continue;
                    }
                };
                if !meta.is_file() || is_link(&meta) {
                    continue;
                }
                let age = match meta.modified() {
                    Ok(mtime) => now.duration_since(mtime).unwrap_or_default(),
                    Err(err) => {
                        warn_err("query", &path, &err);
                        continue;
                    }
                };
                if age < max_age {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => debug!("cache: removed stale {}", path.display()),
                    Err(err) => warn_err("remove", &path, &err),
                }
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
        let shard = tmp.path().join("index").join("aa");
        fs::create_dir_all(&shard).unwrap();
        let file = shard.join(hex('a'));
        let leftover = shard.join(format!("{}-tmp-xyz", hex('a')));
        let other = shard.join("other-tmp-xyz");
        for p in [&file, &leftover, &other] {
            fs::write(p, b"1").unwrap();
        }
        remove_stale_cache_temps(tmp.path(), STALE_TEMP_AGE);
        assert!(
            leftover.exists(),
            "a fresh temporary file may belong to a live writer"
        );
        remove_stale_cache_temps(tmp.path(), Duration::ZERO);
        assert!(!leftover.exists());
        assert!(file.exists());
        assert!(other.exists());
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
        remove_stale_cache_temps(&alias, Duration::ZERO);
        assert!(temp.exists());

        let cache = dir.path().join("cache");
        fs::create_dir(&cache)?;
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
        remove_stale_cache_temps(&cache, Duration::ZERO);
        assert_eq!(fs::read(&temp)?, b"writer");
        assert!(fs::symlink_metadata(&file_link)?.file_type().is_symlink());

        fs::write(store.join(FileType::CONFIG_NAME), b"repository")?;
        remove_stale_cache_temps(&store, Duration::ZERO);
        assert!(temp.exists());
        Ok(())
    }

    #[test]
    fn cache_temp_name_matches_atomic_file_writer() -> anyhow::Result<()> {
        let tmp = hodd_test_fixture::TestDir::new()?;
        let file = super::super::AtomicFile::new(tmp.path(), &hex('a'))?;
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
