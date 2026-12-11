//! Source roots: parsing and lexical overlap rejection (docs/design.md §2).
//!
//! Windows-shaped roots (`C:\`, `D:\Shares\Timpex`) go through hodd-vss's `path::parse`
//! (rejects relative, UNC, ADS, DOS device names; drive letter upper-cased, other
//! components exact). Off Windows, absolute Unix paths are also accepted so the walker can
//! be tested on Linux; on Windows they are rejected by `parse`.
//!
//! Overlapping roots are rejected, never coalesced: the iterator contract needs each
//! subtree exactly once. [`parse_roots`] catches lexical overlaps at config time;
//! [`check_aliases`] runs at backup time and compares the volume + file id of every root
//! with those of every other root and its ancestors, as the OS resolves them, which catches
//! aliases (junctions, mount folders, 8.3 names, symlinks on Unix) that strings can't see.

use std::path::{Component, Path, PathBuf};

use hodd_vss::path::{PathError, parse};

use crate::sys::{self, FileId};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RootError {
    #[error("no backup paths configured")]
    Empty,
    #[error("backup path `{path}`: {source}")]
    Invalid { path: String, source: PathError },
    #[error("backup path `{0}`: `.`/`..` components are not accepted")]
    Dots(String),
    #[error("backup paths `{0}` and `{1}` overlap; overlapping roots are rejected")]
    Overlap(String, String),
    #[error(
        "backup paths `{0}` and `{1}` overlap on disk (one is reached through an alias of the \
         other: junction, mount folder, link or short name); overlapping roots are rejected"
    )]
    Alias(String, String),
}

/// Pure part of [`check_aliases`]: `chains[i]` is root `i`'s own id followed by its
/// lexical and resolved ancestors' available ids (`None` if the root itself could not
/// be resolved, e.g. it is missing). Returns
/// the first pair `(i, j)` where root `i` is root `j` or one of `j`'s ancestors.
#[must_use]
pub fn find_alias(chains: &[Option<Vec<FileId>>]) -> Option<(usize, usize)> {
    for (i, a) in chains.iter().enumerate() {
        let Some(own) = a.as_ref().and_then(|c| c.first()) else {
            continue;
        };
        for (j, b) in chains.iter().enumerate() {
            if i != j && b.as_ref().is_some_and(|c| c.contains(own)) {
                return Some((i, j));
            }
        }
    }
    None
}

/// A root whose identity chain could not be checked in full.
#[derive(Debug)]
pub struct SkippedRoot {
    pub path: PathBuf,
    pub cause: std::io::Error,
}

impl std::fmt::Display for SkippedRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "root `{}`: alias check incomplete: {}",
            self.path.display(),
            self.cause
        )
    }
}

/// Run-time overlap check of parsed roots (design §2). Returns roots whose identity
/// chains could not be resolved so the caller can report the incomplete check.
pub fn check_aliases(roots: &[PathBuf]) -> Result<Vec<SkippedRoot>, RootError> {
    let mut skipped = Vec::new();
    let chains: Vec<Option<Vec<FileId>>> = roots
        .iter()
        .map(|root| {
            let mut chain = Vec::new();
            if let Err(cause) = sys::identity_chain(root, &mut chain) {
                skipped.push(SkippedRoot {
                    path: root.clone(),
                    cause,
                });
            }
            (!chain.is_empty()).then_some(chain)
        })
        .collect();
    match find_alias(&chains) {
        Some((i, j)) => Err(RootError::Alias(
            roots[i].display().to_string(),
            roots[j].display().to_string(),
        )),
        None => Ok(skipped),
    }
}

/// Comparable identity of a root: drive (0 for Unix) and exact components.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    drive: u16,
    comps: Vec<Vec<u16>>,
}

fn parse_one(s: &str) -> Result<(PathBuf, Key), RootError> {
    if cfg!(windows) || !s.starts_with('/') {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let p = parse(&wide).map_err(|source| RootError::Invalid {
            path: s.to_string(),
            source,
        })?;
        let key = Key {
            drive: p.drive(),
            comps: p.components().to_vec(),
        };
        let original = String::from_utf16_lossy(&p.original());
        return Ok((PathBuf::from(original), key));
    }
    // Unix (tests and Linux runs).
    let mut comps = Vec::new();
    let mut out = PathBuf::from("/");
    for c in Path::new(s).components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => {
                out.push(n);
                comps.push(n.to_string_lossy().encode_utf16().collect());
            }
            _ => return Err(RootError::Dots(s.to_string())),
        }
    }
    Ok((out, Key { drive: 0, comps }))
}

/// Parses, validates and sorts the configured roots. The result is in `Path` order, the
/// order the walker emits them in.
pub fn parse_roots<S: AsRef<str>>(paths: &[S]) -> Result<Vec<PathBuf>, RootError> {
    if paths.is_empty() {
        return Err(RootError::Empty);
    }
    let parsed = paths
        .iter()
        .map(|p| parse_one(p.as_ref()).map(|(pb, k)| (p.as_ref().to_string(), pb, k)))
        .collect::<Result<Vec<_>, _>>()?;
    for (i, (sa, _, a)) in parsed.iter().enumerate() {
        for (sb, _, b) in &parsed[i + 1..] {
            if a.drive == b.drive
                && (a.comps.starts_with(&b.comps) || b.comps.starts_with(&a.comps))
            {
                return Err(RootError::Overlap(sa.clone(), sb.clone()));
            }
        }
    }
    let mut roots: Vec<PathBuf> = parsed.into_iter().map(|(_, p, _)| p).collect();
    roots.sort();
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_roots_parse_and_sort() {
        let r = parse_roots(&[r"d:\Shares\Timpex", r"C:\"]).unwrap();
        assert_eq!(
            r.iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![r"C:\".to_string(), r"D:\Shares\Timpex".to_string()]
        );
    }

    #[test]
    fn overlaps_rejected() {
        assert!(matches!(
            parse_roots(&[r"C:\", r"C:\Users"]),
            Err(RootError::Overlap(..))
        ));
        assert!(matches!(
            parse_roots(&[r"D:\a\b", r"d:\a"]),
            Err(RootError::Overlap(..))
        ));
        assert!(matches!(
            parse_roots(&[r"D:\a", r"D:\a\"]),
            Err(RootError::Overlap(..))
        ));
        // Components compare exactly (case-sensitive dirs stay distinct).
        assert!(parse_roots(&[r"D:\a", r"D:\A"]).is_ok());
        assert!(parse_roots(&[r"D:\ab", r"D:\a"]).is_ok());
        assert!(parse_roots(&[r"C:\a", r"D:\a"]).is_ok());
    }

    #[test]
    fn invalid_rejected() {
        for bad in [
            r"\\server\share",
            r"C:relative",
            r"C:\a\..\b",
            r"C:\a:stream",
            r"C:\CON",
        ] {
            assert!(parse_roots(&[bad]).is_err(), "{bad}");
        }
        assert_eq!(parse_roots::<&str>(&[]), Err(RootError::Empty));
    }

    fn id(i: u64) -> FileId {
        FileId {
            volume: 1,
            index: i,
        }
    }

    #[test]
    fn alias_detection_is_by_id() {
        // C:\Data = 10 under C:\ = 1; D:\Alias\x = 11 whose parent resolves to 10.
        let a = Some(vec![id(10), id(1)]);
        let b = Some(vec![id(11), id(10), id(2)]);
        assert_eq!(find_alias(&[a.clone(), b.clone()]), Some((0, 1)));
        // Same root twice through different spellings.
        assert_eq!(
            find_alias(&[Some(vec![id(5), id(1)]), Some(vec![id(5), id(2)])]),
            Some((0, 1))
        );
        // Siblings share ancestors only: fine. Same index on another volume: fine.
        let c = Some(vec![id(12), id(1)]);
        let other_volume = Some(vec![FileId {
            volume: 2,
            index: 10,
        }]);
        assert_eq!(find_alias(&[a.clone(), c, other_volume]), None);
        // Unresolvable roots are skipped.
        assert_eq!(find_alias(&[None, b, None]), None);
    }

    #[cfg(unix)]
    #[test]
    fn alias_through_symlink_is_rejected_at_run_time() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path().join("data");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::os::unix::fs::symlink(&data, d.path().join("alias")).unwrap();
        let roots = parse_roots(&[
            data.to_str().unwrap(),
            d.path().join("alias/sub").to_str().unwrap(),
        ])
        .unwrap();
        assert!(matches!(check_aliases(&roots), Err(RootError::Alias(..))));
        // The configured parents of `direct` contain no reference to `data`.
        let direct = d.path().join("direct");
        std::os::unix::fs::symlink(data.join("sub"), &direct).unwrap();
        assert!(matches!(
            check_aliases(&[data.clone(), direct.clone()]),
            Err(RootError::Alias(..))
        ));
        let sibling = data.join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        assert!(check_aliases(&[direct, sibling]).unwrap().is_empty());
        let ok = parse_roots(&[
            data.join("sub").to_str().unwrap(),
            d.path().join("missing").to_str().unwrap(),
        ])
        .unwrap();
        let skipped = check_aliases(&ok).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, d.path().join("missing"));
        assert_eq!(skipped[0].cause.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_roots() {
        let r = parse_roots(&["/b/", "/a/x"]).unwrap();
        assert_eq!(r, vec![PathBuf::from("/a/x"), PathBuf::from("/b")]);
        assert!(matches!(
            parse_roots(&["/a", "/a/b"]),
            Err(RootError::Overlap(..))
        ));
        assert!(parse_roots(&["/a/../b"]).is_err());
        assert!(parse_roots(&["relative"]).is_err());
    }
}
