//! Source roots: parsing, on-disk casing and overlap rejection.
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

/// Read each component's on-disk spelling before taking snapshots. Keep the configured
/// suffix from the first failed lookup or a spelling change beyond case (such as an
/// 8.3 alias). Sort again because case can change the walker's native path order.
/// The supervisor rechecks overlap after this because distinct spellings can collapse.
pub fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let mut roots: Vec<_> = roots
            .iter()
            .map(|root| {
                let wide: Vec<_> = root.as_os_str().encode_wide().collect();
                let Ok(parsed) = parse(&wide) else {
                    return root.clone();
                };
                let canonical = canonical_spelling(&parsed, sys::entry_name);
                PathBuf::from(std::ffi::OsString::from_wide(&canonical))
            })
            .collect();
        roots.sort();
        roots
    }
    #[cfg(not(windows))]
    roots.to_vec()
}

#[cfg(any(windows, test))]
fn canonical_spelling(
    root: &hodd_vss::path::ParsedPath,
    mut lookup: impl FnMut(&[u16]) -> Option<Vec<u16>>,
) -> Vec<u16> {
    let mut path = root.drive_root();
    let mut looking_up = true;
    for component in root.components() {
        if path.len() > 3 {
            path.push(u16::from(b'\\'));
        }
        let start = path.len();
        path.extend_from_slice(component);
        if looking_up {
            if let Some(name) = lookup(&path).filter(|name| same_ignoring_case(component, name)) {
                path.truncate(start);
                path.extend(name);
            } else {
                looking_up = false;
            }
        }
    }
    path
}

#[cfg(any(windows, test))]
fn same_ignoring_case(a: &[u16], b: &[u16]) -> bool {
    let mut a = char::decode_utf16(a.iter().copied());
    let mut b = char::decode_utf16(b.iter().copied());
    // Compare corresponding characters so a case expansion cannot turn an alias
    // with a different number of characters into a match.
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(Ok(a)), Some(Ok(b)))
                if a.to_uppercase().eq(b.to_uppercase())
                    || a.to_lowercase().eq(b.to_lowercase()) => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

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
fn find_alias(chains: &[Option<Vec<FileId>>]) -> Option<(usize, usize)> {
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

/// Run-time overlap check of roots after casing correction. Returns roots
/// whose identity chains could not be resolved so the caller can report the incomplete check.
pub fn check_aliases(roots: &[PathBuf]) -> Result<Vec<SkippedRoot>, RootError> {
    for (i, a) in roots.iter().enumerate() {
        for b in &roots[i + 1..] {
            if a.starts_with(b) || b.starts_with(a) {
                return Err(RootError::Overlap(
                    a.display().to_string(),
                    b.display().to_string(),
                ));
            }
        }
    }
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

/// Which root spellings a host accepts. Chosen once, at [`HOST_GRAMMAR`], so tests on
/// Linux can run the Windows rules on the same inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootGrammar {
    /// Drive-absolute Windows paths only.
    Windows,
    /// Windows paths, and absolute Unix paths for tests and Linux runs. The Unix branch
    /// builds native `PathBuf`s, so it is only meaningful on a Unix host.
    WindowsOrUnix,
}

const HOST_GRAMMAR: RootGrammar = if cfg!(windows) {
    RootGrammar::Windows
} else {
    RootGrammar::WindowsOrUnix
};

fn parse_one(s: &str, grammar: RootGrammar) -> Result<(PathBuf, Key), RootError> {
    if grammar == RootGrammar::Windows || !s.starts_with('/') {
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
    // Unix (tests and Linux runs). `Path::components` drops interior `.` segments, so
    // dot segments are rejected on the raw spelling first.
    if s.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(RootError::Dots(s.to_string()));
    }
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
    parse_roots_in(paths, HOST_GRAMMAR)
}

fn parse_roots_in<S: AsRef<str>>(
    paths: &[S],
    grammar: RootGrammar,
) -> Result<Vec<PathBuf>, RootError> {
    if paths.is_empty() {
        return Err(RootError::Empty);
    }
    let parsed = paths
        .iter()
        .map(|p| parse_one(p.as_ref(), grammar).map(|(pb, k)| (p.as_ref().to_string(), pb, k)))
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
    use crate::sys::IdScheme;

    #[test]
    fn windows_roots_parse_and_sort() -> anyhow::Result<()> {
        let r = parse_roots(&[r"d:\Shares\Timpex", r"C:\"])?;
        assert_eq!(
            r.iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![r"C:\".to_string(), r"D:\Shares\Timpex".to_string()]
        );
        Ok(())
    }

    #[test]
    fn root_casing_uses_each_entry_name_in_its_configured_path() -> anyhow::Result<()> {
        let root = parse(&r"C:\shares\junction\økt".encode_utf16().collect::<Vec<_>>())?;
        let mut lookups = [
            (r"C:\shares", "Shares"),
            (r"C:\Shares\junction", "Junction"),
            (r"C:\Shares\Junction\økt", "Økt"),
        ]
        .into_iter();
        let path = canonical_spelling(&root, |path| {
            let (expected, entry_name) = lookups.next()?;
            assert_eq!(String::from_utf16(path).ok()?, expected);
            Some(entry_name.encode_utf16().collect())
        });
        assert_eq!(String::from_utf16(&path)?, r"C:\Shares\Junction\Økt");
        assert!(lookups.next().is_none());
        Ok(())
    }

    #[test]
    fn root_casing_keeps_the_suffix_after_a_miss_or_non_case_match() -> anyhow::Result<()> {
        let root = parse(
            &r"C:\shares\PROGRA~1\leaf"
                .encode_utf16()
                .collect::<Vec<_>>(),
        )?;
        for entry_name in [None, Some("Program Files")] {
            let mut lookups = [Some("Shares"), entry_name].into_iter();
            let path = canonical_spelling(&root, |_| {
                lookups.next()?.map(|name| name.encode_utf16().collect())
            });
            assert_eq!(String::from_utf16(&path)?, r"C:\Shares\PROGRA~1\leaf");
            assert!(lookups.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn root_casing_skips_drive_roots_and_keeps_exact_sibling_spellings() -> anyhow::Result<()> {
        let drive = parse(&r"C:\".encode_utf16().collect::<Vec<_>>())?;
        assert_eq!(
            canonical_spelling(&drive, |_| unreachable!()),
            drive.original()
        );
        for path in [r"C:\data", r"C:\Data"] {
            let parsed = parse(&path.encode_utf16().collect::<Vec<_>>())?;
            let canonical = canonical_spelling(&parsed, |_| Some(parsed.components()[0].clone()));
            assert_eq!(canonical, parsed.original());
        }
        Ok(())
    }

    #[test]
    fn identical_roots_after_casing_correction_are_rejected_before_identity_lookup() {
        let root = PathBuf::from(r"C:\Shares\missing");
        assert!(matches!(
            check_aliases(&[root.clone(), root]),
            Err(RootError::Overlap(..))
        ));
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

    fn id(i: u128) -> FileId {
        FileId {
            volume: 1,
            index: i,
            scheme: IdScheme::Full,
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
            scheme: IdScheme::Full,
        }]);
        assert_eq!(find_alias(&[a.clone(), c, other_volume]), None);
        // Unresolvable roots are skipped.
        assert_eq!(find_alias(&[None, b, None]), None);
    }

    #[cfg(unix)]
    #[test]
    fn alias_through_symlink_is_rejected_at_run_time() -> anyhow::Result<()> {
        fn utf8(path: &Path) -> anyhow::Result<&str> {
            path.to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path"))
        }

        let d = hodd_test_fixture::TestDir::new()?;
        let data = d.path().join("data");
        std::fs::create_dir_all(data.join("sub"))?;
        std::os::unix::fs::symlink(&data, d.path().join("alias"))?;
        let roots = parse_roots(&[utf8(&data)?, utf8(&d.path().join("alias/sub"))?])?;
        assert!(matches!(check_aliases(&roots), Err(RootError::Alias(..))));
        // The configured parents of `direct` contain no reference to `data`.
        let direct = d.path().join("direct");
        std::os::unix::fs::symlink(data.join("sub"), &direct)?;
        assert!(matches!(
            check_aliases(&[data.clone(), direct.clone()]),
            Err(RootError::Alias(..))
        ));
        let sibling = data.join("sibling");
        std::fs::create_dir(&sibling)?;
        assert!(check_aliases(&[direct, sibling])?.is_empty());
        let ok = parse_roots(&[utf8(&data.join("sub"))?, utf8(&d.path().join("missing"))?])?;
        let skipped = check_aliases(&ok)?;
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, d.path().join("missing"));
        assert_eq!(skipped[0].cause.kind(), std::io::ErrorKind::NotFound);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_roots() -> anyhow::Result<()> {
        let r = parse_roots(&["/b/", "/a/x"])?;
        assert_eq!(r, vec![PathBuf::from("/a/x"), PathBuf::from("/b")]);
        assert!(matches!(
            parse_roots(&["/a", "/a/b"]),
            Err(RootError::Overlap(..))
        ));
        assert!(parse_roots(&["/a/../b"]).is_err());
        assert!(parse_roots(&["relative"]).is_err());
        assert_eq!(
            parse_roots(&["/a/./b"]),
            Err(RootError::Dots("/a/./b".into()))
        );
        assert_eq!(parse_roots(&["/a//b/"])?, vec![PathBuf::from("/a/b")]);
        assert!(parse_roots(&["/a/.git", "/a..b"]).is_ok());
        Ok(())
    }

    #[test]
    fn windows_rules_reject_unix_roots() -> anyhow::Result<()> {
        assert!(matches!(
            parse_roots_in(&["/data"], RootGrammar::Windows),
            Err(RootError::Invalid { .. })
        ));
        assert_eq!(
            parse_roots_in(&[r"d:\x"], RootGrammar::Windows)?,
            vec![PathBuf::from(r"D:\x")]
        );
        Ok(())
    }
}
