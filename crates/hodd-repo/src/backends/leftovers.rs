//! Finds the temporary files that killed uploads left in a local repository.
//!
//! Three programs write them beside their target: hodd and restic with direct access to
//! the directory, and rest-server. An upload that ends in any other way removes its own.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    FileType,
    backend::{
        DIRECTORY_FILE_TYPES, LOCKS_DIRNAME, TEMP_INFIX,
        layout::{RepoLayout, is_shard_name},
    },
    durable::is_temp_name,
    id::constants::HEX_LEN,
};

/// What rest-server puts between the id and the random number.
const REST_SERVER_INFIX: &str = ".rest-server-temp";
/// Decimal digits of the largest random number restic or rest-server appends (an `i64`).
const MAX_DECIMAL_SUFFIX: usize = 19;

/// One temporary file of a killed upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// Where it is.
    pub path: PathBuf,
    /// Its length in bytes.
    pub size: u64,
}

/// What [`LocalBackend::leftover_uploads`](super::LocalBackend::leftover_uploads) found.
#[derive(Clone, Debug, Default)]
pub struct Leftovers {
    /// The temporary files.
    pub files: Vec<Leftover>,
    /// What could not be examined, so `files` may be incomplete if this is not empty.
    pub errors: Vec<String>,
}

impl Leftovers {
    fn error(&mut self, path: &Path, err: &io::Error) {
        if err.kind() != io::ErrorKind::NotFound {
            self.errors.push(format!("{}: {err}", path.display()));
        }
    }

    fn entries(&mut self, dir: &Path) -> Vec<fs::DirEntry> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                self.error(dir, &err);
                return Vec::new();
            }
        };
        entries
            .filter_map(|entry| entry.map_err(|err| self.error(dir, &err)).ok())
            .collect()
    }

    fn scan_dir(&mut self, dir: &Path, shard: Option<&str>, now: SystemTime, min_age: Duration) {
        for entry in self.entries(dir) {
            if !is_upload_temp(&entry.file_name(), shard) {
                continue;
            }
            let path = entry.path();
            // `DirEntry` queries do not follow symbolic links.
            let found = entry.metadata().and_then(|meta| {
                let old = now.duration_since(meta.modified()?).unwrap_or_default() >= min_age;
                Ok((meta.is_file() && old).then_some(meta.len()))
            });
            match found {
                Ok(Some(size)) => self.files.push(Leftover { path, size }),
                Ok(None) => {}
                Err(err) => self.error(&path, &err),
            }
        }
    }
}

/// Whether `name` is `<id>-tmp-<random>` as hodd or restic writes it, or
/// `<id>.rest-server-temp<random>`, with an id that belongs in `shard`. Other suffixes are
/// not accepted: `<id>-tmp-backup` is somebody's own copy.
fn is_upload_temp(name: &OsStr, shard: Option<&str>) -> bool {
    let Some((id, rest)) = name
        .to_str()
        .and_then(|name| name.split_at_checked(HEX_LEN))
    else {
        return false;
    };
    let is_number = |suffix: &str| {
        (1..=MAX_DECIMAL_SUFFIX).contains(&suffix.len())
            && suffix.bytes().all(|b| b.is_ascii_digit())
    };
    id.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && shard.is_none_or(|shard| id.starts_with(shard))
        && (is_temp_name(rest, TEMP_INFIX)
            || rest.strip_prefix(TEMP_INFIX).is_some_and(is_number)
            || rest.strip_prefix(REST_SERVER_INFIX).is_some_and(is_number))
}

/// See [`LocalBackend::leftover_uploads`](super::LocalBackend::leftover_uploads).
pub(super) fn scan(root: &Path, min_age: Duration) -> Leftovers {
    #[expect(
        clippy::disallowed_methods,
        reason = "temp age is file mtime against the wall clock, the only clock mtimes share"
    )]
    let now = SystemTime::now();
    let mut found = Leftovers::default();
    for tpe in DIRECTORY_FILE_TYPES {
        let dir = RepoLayout::Local.type_dir(root, tpe);
        if tpe != FileType::Pack {
            found.scan_dir(&dir, None, now, min_age);
            continue;
        }
        for entry in found.entries(&dir) {
            let name = entry.file_name();
            let Some(shard) = name.to_str().filter(|name| is_shard_name(name)) else {
                continue;
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(tpe) if tpe.is_dir() => found.scan_dir(&path, Some(shard), now, min_age),
                Ok(_) => found.error(&path, &io::ErrorKind::NotADirectory.into()),
                Err(err) => found.error(&path, &err),
            }
        }
    }
    found.scan_dir(&root.join(LOCKS_DIRNAME), None, now, min_age);
    found
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs::File};

    use super::*;
    use crate::backends::LocalBackend;

    #[test]
    fn only_old_upload_temporaries_in_their_place_are_found() -> anyhow::Result<()> {
        const DAY: Duration = Duration::from_hours(24);

        let tmp = hodd_test_fixture::TestDir::new()?;
        let root = tmp.path();
        let shard = RepoLayout::shard_dir(&RepoLayout::Local.type_dir(root, FileType::Pack), 0xaa);
        let index = RepoLayout::Local.type_dir(root, FileType::Index);
        let locks = root.join(LOCKS_DIRNAME);
        for dir in [&shard, &index, &locks] {
            fs::create_dir_all(dir)?;
        }
        #[expect(clippy::disallowed_methods, reason = "file times are wall clock times")]
        let old = SystemTime::now() - 2 * DAY;
        let write = |path: &Path, time: SystemTime| -> anyhow::Result<()> {
            let file = File::create_new(path)?;
            file.set_len(3)?;
            file.set_modified(time)?;
            Ok(())
        };

        let a = "a".repeat(HEX_LEN);
        let b = "b".repeat(HEX_LEN);
        let hodd = "0123456789abcdef".repeat(2);
        let leftovers = [
            shard.join(format!("{a}-tmp-{hodd}")),
            shard.join(format!("{a}-tmp-4294967295")),
            shard.join(format!("{a}.rest-server-temp9223372036854775807")),
            index.join(format!("{b}-tmp-1")),
            locks.join(format!("{b}.rest-server-temp1")),
        ];
        for path in &leftovers {
            write(path, old)?;
        }
        for path in [
            shard.join(&a),
            shard.join(format!("{b}-tmp-1")),
            shard.join(format!("{a}-tmp-")),
            shard.join(format!("{a}-tmp-backup")),
            shard.join(format!("{a}-tmp-{hodd}0")),
            shard.join(format!("{a}.rest-server-temp{hodd}")),
            index.join(format!("{}-tmp-1", "a".repeat(HEX_LEN - 1))),
            root.join(format!("{}-tmp-1", FileType::CONFIG_NAME)),
            root.join(format!("{a}-tmp-1")),
        ] {
            write(&path, old)?;
        }
        let young = index.join(format!("{a}-tmp-2"));
        write(&young, old + 2 * DAY)?;
        fs::create_dir(index.join(format!("{a}-tmp-3")))?;

        let found = LocalBackend::new(root).leftover_uploads(DAY);
        assert_eq!(found.errors, Vec::<String>::new());
        assert!(found.files.iter().all(|file| file.size == 3));
        let paths: BTreeSet<_> = found.files.into_iter().map(|file| file.path).collect();
        assert_eq!(paths, BTreeSet::from(leftovers));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_type_folder_is_searched_and_a_linked_shard_reported() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let tmp = hodd_test_fixture::TestDir::new()?;
        let root = tmp.path().join("repo");
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&root)?;
        fs::create_dir(&elsewhere)?;
        let name = format!("{}-tmp-1", "a".repeat(HEX_LEN));
        fs::write(elsewhere.join(&name), b"1")?;
        let index = RepoLayout::Local.type_dir(&root, FileType::Index);
        symlink(&elsewhere, &index)?;
        let data = RepoLayout::Local.type_dir(&root, FileType::Pack);
        fs::create_dir(&data)?;
        symlink(&elsewhere, RepoLayout::shard_dir(&data, 0xaa))?;

        let found = LocalBackend::new(&root).leftover_uploads(Duration::ZERO);
        let paths: Vec<_> = found.files.into_iter().map(|file| file.path).collect();
        assert_eq!(paths, [index.join(name)]);
        assert_eq!(found.errors.len(), 1, "{:?}", found.errors);
        Ok(())
    }
}
