//! Directory-layout helpers shared by the local backend and the cache: strict listing,
//! directory syncs and removal of stale temporary files.

use std::{
    fs::{self, DirEntry},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use log::{debug, warn};

use crate::{
    backend::{FileType, TEMP_INFIX, io_err},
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
fn is_cache_temp_name(name: &str) -> bool {
    name.len() > HEX_LEN + TEMP_INFIX.len()
        && name.as_bytes()[..HEX_LEN]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        && name.as_bytes()[HEX_LEN..].starts_with(TEMP_INFIX.as_bytes())
}

/// Best-effort eviction of stale temporary files in a cache laid out as
/// `<root>/<type>/<xx>/`: removes regular files named like a cache temporary file whose
/// modification time is older than `max_age`, in the two-hex-digit shard folders of each
/// type folder only.
///
/// Writers are not coordinated with: a writer that has not touched its temporary file for
/// `max_age` loses it, and its rename (the cache fill) fails. A forward wall-clock step
/// can trigger that early. The store copy is unaffected, so eviction remains best-effort.
/// Type and shard folders that are symbolic links are skipped and links are never removed;
/// `root` itself is taken as given, and a folder swapped for a link between the check and
/// the descent is not guarded against. Errors other than a vanished entry only warn.
pub(crate) fn remove_stale_cache_temps(root: &Path, max_age: Duration) {
    let warn_err = |what: &str, path: &Path, err: &io::Error| {
        if err.kind() != io::ErrorKind::NotFound {
            warn!("cache: cannot {what} {}: {err}", path.display());
        }
    };
    let real_dir = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir(),
        Err(err) => {
            warn_err("query", path, &err);
            false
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
        let tdir = RepoLayout::Cache.type_dir(root, tpe);
        if !real_dir(&tdir) {
            continue;
        }
        for shard in read(&tdir) {
            let shard = shard.path();
            if !shard
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_shard_name)
                || !real_dir(&shard)
            {
                continue;
            }
            for entry in read(&shard) {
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
                if !meta.is_file() {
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
