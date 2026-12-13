//! Source roots: parsing, on-disk casing and overlap rejection.
//!
//! Windows-shaped roots (`C:\`, `D:\Shares\Timpex`) go through hodd-vss's `path::parse`
//! (rejects relative, UNC, ADS, DOS device names; drive letter upper-cased, other
//! components exact) on Windows. Off Windows only absolute Unix paths are accepted, so the
//! walker can be tested on Linux; a Windows-shaped root there would be a relative file
//! name and is refused. The Windows rules are still tested on Linux through the grammar
//! parameter.
//!
//! Overlapping roots are rejected, never coalesced: the iterator contract needs each
//! subtree exactly once. [`Roots`] carries the lexical rule; it catches overlaps at config time;
//! [`check_aliases`] runs at backup time and compares the volume + file id of every root
//! with those of every other root and its ancestors, as the OS resolves them, which catches
//! aliases (junctions, mount folders, 8.3 names, symlinks on Unix) that strings can't see.

use std::path::{Component, Path, PathBuf};

use hodd_vss::path::{PathError, parse};

use crate::sys::{self, FileId};

/// Read each component's on-disk spelling before taking snapshots. Keep the configured
/// suffix from the first failed lookup or a spelling change beyond case (such as an
/// 8.3 alias). Sort again because case can change the walker's native path order.
/// The respelled list goes through the same rule as configured roots ([`Roots`]), so two
/// roots that collapse into one spelling are refused here as an overlap; [`check_aliases`]
/// then compares identities.
pub fn canonical_roots(roots: &Roots) -> Result<Roots, RootError> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;

        let respelled: Vec<String> = roots
            .0
            .iter()
            .map(|root| {
                // A root in `Roots` parses by construction.
                let wide: Vec<u16> = root.to_string_lossy().encode_utf16().collect();
                let parsed = parse(&wide).map_err(|source| RootError::Invalid {
                    path: root.display().to_string(),
                    source,
                })?;
                let canonical = canonical_spelling(&parsed, sys::entry_name);
                std::ffi::OsString::from_wide(&canonical)
                    .into_string()
                    .map_err(|_| RootError::NotUnicode(root.display().to_string()))
            })
            .collect::<Result<_, _>>()?;
        Roots::parse(&respelled)
    }
    #[cfg(not(windows))]
    Ok(roots.clone())
}

#[cfg(any(windows, test))]
fn canonical_spelling(
    root: &hodd_vss::path::ParsedPath,
    mut lookup: impl FnMut(&[u16]) -> Option<Vec<u16>>,
) -> Vec<u16> {
    let mut path = root.drive_root();
    let mut looking_up = true;
    for component in root.components() {
        hodd_vss::path::push_component(&mut path, component);
        let start = path.len() - component.len();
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
    // Only tells a case change from an 8.3 alias in a name the volume already matched;
    // it is not a matching rule. Compare corresponding characters so a case expansion
    // cannot turn an alias with a different number of characters into a match.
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
    #[error("backup path `{0}` is not valid Unicode")]
    NotUnicode(String),
    #[error("backup path `{0}` is not in the form root parsing gives it")]
    NotCanonical(String),
    #[error("backup paths are not in walk order")]
    Unsorted,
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
/// Lexical overlap is already excluded by [`Roots`].
pub fn check_aliases(roots: &Roots) -> Result<Vec<SkippedRoot>, RootError> {
    let roots = roots.as_paths();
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

/// Why a hook manifest's artifact path has no key in the archive.
#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("{0}")]
    Invalid(PathError),
    #[error("`.`/`..` components are not accepted")]
    Dots,
    #[error("outside every configured root")]
    Outside,
    #[error("names both `{0}` and `{1}` through links; which root archives it is ambiguous")]
    Ambiguous(String, String),
    #[error("could not tell which root holds it: `{path}`: {cause}")]
    Lookup { path: String, cause: std::io::Error },
    #[error("its on-disk spelling is not valid Unicode")]
    NotUnicode,
    /// A `Roots` label failed to parse again. `Roots` admits only labels the root grammar
    /// emitted, so this is a broken invariant, never a manifest fault; it is reported rather
    /// than skipped so a root can never silently drop out of the match.
    #[error("configured root `{root}` is not a valid root: {source}")]
    InvalidRoot { root: String, source: PathError },
}

/// The path under which a hook manifest's artifact is archived, for the exact lookup in
/// the committed snapshot tree. `roots` are the canonical roots the walker starts from,
/// and the key always begins with one of them, spelled as it is there.
///
/// No case rule is guessed here, because NTFS case-insensitivity is a per-volume upcase
/// table and a per-directory flag, not a portable fold. On Windows the filesystem decides:
/// a root matches when the artifact's leading components equal it exactly (no I/O), or
/// otherwise when that prefix opens to the root's volume and file id (a case variant, a
/// short name, a link). Each component below the root is then respelled with the entry
/// name the directory returns; from the first miss on, the manifest's spelling is kept, so
/// a missing artifact still reaches the snapshot check and is reported there. This is live
/// spelling at manifest read: a later rename before the shadow is taken, or a link below
/// the root that the walker records instead of crossing, makes the snapshot check fail
/// loudly rather than pass. Off Windows (the test seam), components compare exactly.
pub fn artifact_key(path: &str, roots: &Roots) -> Result<String, ArtifactError> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let wide: Vec<u16> = path.encode_utf16().collect();
        // Every root is parsed before any matching (a `Roots` label parses by
        // construction), so no root is ever silently skipped.
        let roots = roots
            .as_paths()
            .iter()
            .map(|root| {
                let label: Vec<u16> = root.as_os_str().encode_wide().collect();
                parse(&label).map_err(|source| ArtifactError::InvalidRoot {
                    root: root.display().to_string(),
                    source,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let key = windows_artifact_key(&wide, &roots, sys::path_identity, sys::entry_name)?;
        String::from_utf16(&key).map_err(|_| ArtifactError::NotUnicode)
    }
    #[cfg(not(windows))]
    {
        let path = Path::new(path);
        if path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
            || path
                .to_str()
                .is_some_and(|s| s.split('/').any(|s| s == "."))
        {
            return Err(ArtifactError::Dots);
        }
        let comps: Vec<_> = path.components().collect();
        if roots.as_paths().iter().any(|root| {
            let root: Vec<_> = root.components().collect();
            comps.starts_with(&root)
        }) {
            Ok(path.to_string_lossy().into_owned())
        } else {
            Err(ArtifactError::Outside)
        }
    }
}

/// The Windows rule of [`artifact_key`] with the file system calls passed in: `identity`
/// opens a drive-absolute path and returns its volume and file id, `lookup` returns the
/// directory entry name of a drive-absolute path's last component.
#[cfg(any(windows, test))]
fn windows_artifact_key(
    path: &[u16],
    roots: &[hodd_vss::path::ParsedPath],
    mut identity: impl FnMut(&[u16]) -> std::io::Result<FileId>,
    mut lookup: impl FnMut(&[u16]) -> Option<Vec<u16>>,
) -> Result<Vec<u16>, ArtifactError> {
    let path = parse(path).map_err(|e| match e {
        PathError::DotComponent => ArtifactError::Dots,
        e => ArtifactError::Invalid(e),
    })?;
    let within =
        |root: &hodd_vss::path::ParsedPath| path.components().len() >= root.components().len();
    let exact = roots.iter().find(|root| {
        within(root)
            && root.drive() == path.drive()
            && path.components().starts_with(root.components())
    });
    let root = if let Some(root) = exact {
        root
    } else {
        let mut matched = None;
        let mut inconclusive = None;
        for root in roots.iter().filter(|root| within(root)) {
            let mut prefix = path.drive_root();
            join_components(&mut prefix, &path.components()[..root.components().len()]);
            let prefix_id = match identity(&prefix) {
                Ok(id) => id,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(cause) => {
                    inconclusive.get_or_insert((prefix, cause));
                    continue;
                }
            };
            match identity(&root.original()) {
                Ok(id) if id == prefix_id => {
                    if let Some(other) = matched.replace(root) {
                        return Err(ArtifactError::Ambiguous(
                            String::from_utf16_lossy(&other.original()),
                            String::from_utf16_lossy(&root.original()),
                        ));
                    }
                }
                Ok(_) => {}
                Err(cause) => {
                    inconclusive.get_or_insert((root.original(), cause));
                }
            }
        }
        if let Some((path, cause)) = inconclusive {
            // One match does not prove it is the only one.
            return Err(ArtifactError::Lookup {
                path: String::from_utf16_lossy(&path),
                cause,
            });
        }
        matched.ok_or(ArtifactError::Outside)?
    };
    let mut key = root.original();
    let mut respelling = true;
    for component in &path.components()[root.components().len()..] {
        hodd_vss::path::push_component(&mut key, component);
        let start = key.len() - component.len();
        if respelling {
            match lookup(&key).filter(|name| String::from_utf16(name).is_ok()) {
                Some(name) => {
                    key.truncate(start);
                    key.extend(name);
                }
                None => respelling = false,
            }
        }
    }
    Ok(key)
}

#[cfg(any(windows, test))]
fn join_components(out: &mut Vec<u16>, components: &[Vec<u16>]) {
    for component in components {
        hodd_vss::path::push_component(out, component);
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
    /// Absolute Unix paths, for tests and Linux runs. A Windows-shaped root is refused
    /// here: on a Unix host `C:\data` is a relative file name, not a drive path.
    Unix,
}

const HOST_GRAMMAR: RootGrammar = if cfg!(windows) {
    RootGrammar::Windows
} else {
    RootGrammar::Unix
};

fn parse_one(s: &str, grammar: RootGrammar) -> Result<(PathBuf, Key), RootError> {
    if grammar == RootGrammar::Windows {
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
    let invalid = |source| RootError::Invalid {
        path: s.to_string(),
        source,
    };
    if !s.starts_with('/') {
        return Err(invalid(PathError::Relative));
    }
    if s.contains('\0') {
        return Err(invalid(PathError::Nul));
    }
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

/// Backup roots: non-empty, each in the host's root grammar and in the spelling parsing
/// gives it, sorted in `Path` order (the order the walker emits them in), no root equal to
/// or below another. The only constructors are [`Roots::parse`] (configured strings,
/// normalised) and [`Roots::from_labels`] (labels another process already parsed, accepted
/// only unchanged), so every holder of a `Roots` walks, snapshots and hands on the same
/// list. Lexical only: aliases on disk are [`check_aliases`]'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots(Vec<PathBuf>);

impl Roots {
    /// Parses, validates and sorts configured roots.
    pub fn parse<S: AsRef<str>>(paths: &[S]) -> Result<Self, RootError> {
        parse_roots_in(paths, HOST_GRAMMAR)
    }

    /// Accepts root labels exactly as [`Roots::parse`] emitted them (the worker job's):
    /// valid Unicode, each one unchanged by parsing, already in order, no overlap. Nothing
    /// is repaired, so a label never silently differs from the one VSS and hooks were given.
    pub fn from_labels(labels: &[PathBuf]) -> Result<Self, RootError> {
        from_labels_in(labels, HOST_GRAMMAR)
    }

    /// No roots, for walker unit tests that visit entries directly.
    #[cfg(all(test, unix))]
    pub(crate) fn none() -> Self {
        Self(Vec::new())
    }

    #[must_use]
    pub fn as_paths(&self) -> &[PathBuf] {
        &self.0
    }

    #[must_use]
    pub fn into_paths(self) -> Vec<PathBuf> {
        self.0
    }
}

/// A sequence of labels.
impl serde::Serialize for Roots {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Through [`Roots::from_labels`]: labels decoded from another process are accepted only
/// exactly as [`Roots::parse`] emitted them, never repaired.
impl<'de> serde::Deserialize<'de> for Roots {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let labels = Vec::<PathBuf>::deserialize(deserializer)?;
        Self::from_labels(&labels).map_err(serde::de::Error::custom)
    }
}

/// [`Roots::parse`].
pub fn parse_roots<S: AsRef<str>>(paths: &[S]) -> Result<Roots, RootError> {
    Roots::parse(paths)
}

fn from_labels_in(labels: &[PathBuf], grammar: RootGrammar) -> Result<Roots, RootError> {
    let strings = labels
        .iter()
        .map(|label| {
            label
                .to_str()
                .ok_or_else(|| RootError::NotUnicode(label.display().to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let parsed = parse_roots_in(&strings, grammar)?;
    for (label, s) in labels.iter().zip(&strings) {
        // Raw spelling: `Path` equality would treat `/a/` and `/a` as one.
        if !parsed.0.iter().any(|p| p.as_os_str() == label.as_os_str()) {
            return Err(RootError::NotCanonical((*s).to_string()));
        }
    }
    if parsed.0 != labels {
        return Err(RootError::Unsorted);
    }
    Ok(parsed)
}

fn parse_roots_in<S: AsRef<str>>(paths: &[S], grammar: RootGrammar) -> Result<Roots, RootError> {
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
    Ok(Roots(roots))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::IdScheme;

    #[test]
    fn windows_grammar_normalizes_drive_letter() -> anyhow::Result<()> {
        let roots = win(&[r"d:\Shares\Timpex"])?;
        assert_eq!(roots.as_paths(), [PathBuf::from(r"D:\Shares\Timpex")]);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_roots_sort_by_native_path_components() -> anyhow::Result<()> {
        let roots = Roots::parse(&[r"d:\a-z", r"d:\a\leaf", r"C:\"])?;
        // In raw string order '-' comes before '\'. Native Path order compares
        // the components 'a' and 'a-z' before considering the rest of either path.
        assert_eq!(
            roots.as_paths(),
            [
                PathBuf::from(r"C:\"),
                PathBuf::from(r"D:\a\leaf"),
                PathBuf::from(r"D:\a-z"),
            ]
        );
        Ok(())
    }

    /// The Windows root rules, on every host.
    fn win(paths: &[&str]) -> Result<Roots, RootError> {
        parse_roots_in(paths, RootGrammar::Windows)
    }

    #[test]
    fn labels_are_accepted_only_as_parsing_emits_them() -> anyhow::Result<()> {
        let labels = |s: &[&str]| s.iter().map(PathBuf::from).collect::<Vec<_>>();
        let ok = from_labels_in(&labels(&[r"C:\", r"D:\Shares"]), RootGrammar::Windows)?;
        assert_eq!(ok.into_paths(), labels(&[r"C:\", r"D:\Shares"]));
        let verbatim = hodd_vss::path::verbatim_disk_path(&wide(r"D:\Shares"))
            .map(|v| String::from_utf16_lossy(&v))
            .unwrap_or_default();
        for (bad, why) in [
            (labels(&[r"d:\Shares"]), "drive case"),
            (labels(&[r"D:\Shares\"]), "trailing separator"),
            (labels(&[verbatim.as_str()]), "verbatim prefix"),
            (labels(&[r"D:\Shares", r"C:\"]), "order"),
            (labels(&[r"C:\", r"C:\Users"]), "overlap"),
            (labels(&["/data"]), "Unix root under Windows rules"),
        ] {
            assert!(from_labels_in(&bad, RootGrammar::Windows).is_err(), "{why}");
        }
        assert!(from_labels_in(&labels(&["/a/"]), RootGrammar::Unix).is_err());
        assert!(from_labels_in(&labels(&["/a"]), RootGrammar::Unix).is_ok());
        assert!(from_labels_in(&labels(&["/a\0b"]), RootGrammar::Unix).is_err());
        Ok(())
    }

    /// Decoding goes through `from_labels`: a list parsing emitted round-trips, any
    /// other spelling or order is refused rather than repaired.
    #[cfg(unix)]
    #[test]
    fn roots_decode_only_as_parsing_emits_them() -> anyhow::Result<()> {
        let roots = Roots::parse(&["/b", "/a"])?;
        let text = serde_json::to_string(&roots)?;
        assert_eq!(text, r#"["/a","/b"]"#);
        assert_eq!(serde_json::from_str::<Roots>(&text)?, roots);
        for bad in [r#"["/b","/a"]"#, r#"["/a/"]"#, "[]", r#"["a"]"#] {
            assert!(serde_json::from_str::<Roots>(bad).is_err(), "{bad}");
        }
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

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// Fake volume: case-insensitive names, `D:\Data\Jump` is a link to `E:\Ex\Ports`.
    fn fake_identity(path: &[u16]) -> std::io::Result<FileId> {
        let path = String::from_utf16_lossy(path).to_ascii_lowercase();
        let index = match path.as_str() {
            r"d:\data" => 1,
            r"d:\data\stage" => 2,
            r"e:\ex\ports" | r"d:\data\jump" => 3,
            r"d:\locked" => {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            _ => return Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
        Ok(id(index))
    }

    fn fake_lookup(path: &[u16]) -> Option<Vec<u16>> {
        let path = String::from_utf16_lossy(path);
        let name = path.rsplit('\\').next()?;
        match name.to_ascii_lowercase().as_str() {
            "sql" => Some(wide("Sql")),
            "x.bak" => Some(wide("X.bak")),
            _ => None,
        }
    }

    /// Roots come in as `Roots` labels, which the Windows grammar parses by construction
    /// (a root outside it is refused by `Roots`, see `invalid_rejected`).
    fn key(path: &str, roots: &[&str]) -> Result<String, ArtifactError> {
        let roots = roots
            .iter()
            .map(|r| parse(&wide(r)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(ArtifactError::Invalid)?;
        windows_artifact_key(&wide(path), &roots, fake_identity, fake_lookup)
            .map(|k| String::from_utf16_lossy(&k))
    }

    #[test]
    fn artifact_key_takes_the_root_label_and_the_on_disk_spelling() -> anyhow::Result<()> {
        // Exact prefix: no identity lookup, suffix respelled until the first miss.
        assert_eq!(
            key(r"D:\Data\Stage\sql\x.bak", &[r"D:\Data\Stage"])?,
            r"D:\Data\Stage\Sql\X.bak"
        );
        assert_eq!(
            key(r"D:\Data\Stage\nope\x.bak", &[r"D:\Data\Stage"])?,
            r"D:\Data\Stage\nope\x.bak"
        );
        // A case variant of the root is the root by identity and gets the root's label.
        assert_eq!(
            key(r"d:\DATA\stage\sql\x.bak", &[r"D:\Data\Stage"])?,
            r"D:\Data\Stage\Sql\X.bak"
        );
        // An artifact that is a root itself.
        assert_eq!(
            key(r"d:\data\stage", &[r"D:\Data\Stage"])?,
            r"D:\Data\Stage"
        );
        Ok(())
    }

    #[test]
    fn artifact_key_refusals() {
        assert!(matches!(
            key(r"D:\Other\x.bak", &[r"D:\Data\Stage"]),
            Err(ArtifactError::Outside)
        ));
        assert!(matches!(
            key(r"D:\Data\Stage\..\x", &[r"D:\Data\Stage"]),
            Err(ArtifactError::Dots)
        ));
        assert!(matches!(
            key(r"D:\Data\x:ads", &[r"D:\Data"]),
            Err(ArtifactError::Invalid(_))
        ));
        // A link under one root to another root: an exact prefix wins.
        assert_eq!(
            key(r"D:\Data\Jump\x.bak", &[r"D:\Data", r"E:\Ex\Ports"]).ok(),
            Some(r"D:\Data\Jump\x.bak".to_string())
        );
        // Without one, two identity matches are ambiguous.
        assert!(matches!(
            key(r"d:\DATA\jump\x.bak", &[r"D:\Data", r"E:\Ex\Ports"]),
            Err(ArtifactError::Ambiguous(..))
        ));
        // An unreadable prefix leaves the match inconclusive.
        assert!(matches!(
            key(r"D:\Locked\x.bak", &[r"D:\Data"]),
            Err(ArtifactError::Lookup { .. })
        ));
    }

    #[cfg(windows)]
    #[test]
    fn case_variants_of_one_directory_are_rejected_on_disk() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let created = fixture.path().join("Data");
        let variant = fixture.path().join("dATA");
        std::fs::create_dir(&created)?;
        anyhow::ensure!(
            variant.is_dir(),
            "test scratch must support case-insensitive lookup: {}",
            fixture.path().display()
        );
        let created = created
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-Unicode fixture path"))?;
        let variant = variant
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-Unicode fixture path"))?;
        let roots = Roots::parse(&[created, variant])?;
        assert!(matches!(
            canonical_roots(&roots),
            Err(RootError::Overlap(..))
        ));
        assert!(matches!(check_aliases(&roots), Err(RootError::Alias(..))));
        Ok(())
    }

    #[test]
    fn overlaps_rejected() {
        assert!(matches!(
            win(&[r"C:\", r"C:\Users"]),
            Err(RootError::Overlap(..))
        ));
        assert!(matches!(
            win(&[r"D:\a\b", r"d:\a"]),
            Err(RootError::Overlap(..))
        ));
        assert!(matches!(
            win(&[r"D:\a", r"D:\a\"]),
            Err(RootError::Overlap(..))
        ));
        assert!(win(&[r"D:\ab", r"D:\a"]).is_ok());
        assert!(win(&[r"C:\a", r"D:\a"]).is_ok());
    }

    #[test]
    fn lexical_root_parsing_preserves_component_case() -> anyhow::Result<()> {
        // The parser preserves both spellings. Casing correction and the file-id
        // check establish whether they refer to the same entry at backup time.
        let roots = win(&[r"D:\a", r"D:\A"])?;
        assert_eq!(roots.as_paths().len(), 2);
        for spelling in [r"D:\a", r"D:\A"] {
            assert!(
                roots
                    .as_paths()
                    .iter()
                    .any(|path| path.as_os_str() == std::ffi::OsStr::new(spelling))
            );
        }
        Ok(())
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
            assert!(win(&[bad]).is_err(), "{bad}");
        }
        assert_eq!(parse_roots::<&str>(&[]), Err(RootError::Empty));
    }

    /// A Windows-shaped root on a Unix host would be walked as a relative file name.
    #[cfg(not(windows))]
    #[test]
    fn unix_hosts_refuse_windows_shaped_roots() {
        for windows in [r"C:\", r"C:\data", r"D:\Shares\Timpex"] {
            assert!(
                matches!(
                    parse_roots(&[windows]),
                    Err(RootError::Invalid {
                        source: PathError::Relative,
                        ..
                    })
                ),
                "{windows}"
            );
        }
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
            check_aliases(&parse_roots(&[utf8(&data)?, utf8(&direct)?])?),
            Err(RootError::Alias(..))
        ));
        let sibling = data.join("sibling");
        std::fs::create_dir(&sibling)?;
        assert!(check_aliases(&parse_roots(&[utf8(&direct)?, utf8(&sibling)?])?)?.is_empty());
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
        let r = parse_roots(&["/b/", "/a/x"])?.into_paths();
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
        assert_eq!(
            parse_roots(&["/a//b/"])?.into_paths(),
            vec![PathBuf::from("/a/b")]
        );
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
            parse_roots_in(&[r"d:\x"], RootGrammar::Windows)?.into_paths(),
            vec![PathBuf::from(r"D:\x")]
        );
        Ok(())
    }
}
