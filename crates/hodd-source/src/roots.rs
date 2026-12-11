//! Source roots: parsing and lexical overlap rejection (docs/design.md §2).
//!
//! Windows-shaped roots (`C:\`, `D:\Shares\Timpex`) go through hodd-vss's `path::parse`
//! (rejects relative, UNC, ADS, DOS device names; drive letter upper-cased, other
//! components exact). Off Windows, absolute Unix paths are also accepted so the walker can
//! be tested on Linux; on Windows they are rejected by `parse`.
//!
//! Overlapping roots are rejected, never coalesced: the iterator contract needs each
//! subtree exactly once. The run-time alias check (volume + file id of roots and their
//! ancestors) is Windows-only and not part of M1.

use std::path::{Component, Path, PathBuf};

use hodd_vss::path::{PathError, parse};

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
}

/// Comparable identity of a root: drive (0 for Unix) and exact components.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    drive: u16,
    comps: Vec<Vec<u16>>,
}

fn is_windows_shaped(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('\\') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

fn parse_one(s: &str) -> Result<(PathBuf, Key), RootError> {
    if cfg!(windows) || is_windows_shaped(s) || !s.starts_with('/') {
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
