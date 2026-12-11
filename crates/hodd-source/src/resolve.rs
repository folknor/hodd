//! Where an original path is read from (docs/design.md §2).

use std::path::{Path, PathBuf};

use hodd_vss::path::{Resolution, ShadowMap};

/// The answer of a [`Resolver`] for one original directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Read the directory from this path.
    Read(PathBuf),
    /// Must not be read (VSS mount policy, skipped volume): record it as an empty
    /// directory and do not descend. The string is the reason, for status.
    Blocked(String),
    /// Not under any source root. Cannot happen for paths under a root; treated as a bug.
    Outside,
}

/// Maps original paths (`C:\...`) to the path they are read from.
pub trait Resolver: Send + Sync + std::fmt::Debug + 'static {
    fn resolve(&self, original: &Path) -> Resolved;
}

/// An unchanged read path has no mount mapping. A redirected path comes from the
/// resolver's topology, never from the reparse point's link target.
#[cfg(any(windows, test))]
pub(crate) fn resolve_mount(resolved: Resolved, read: &Path) -> Option<Resolved> {
    match &resolved {
        Resolved::Read(mapped) if mapped == read => None,
        _ => Some(resolved),
    }
}

/// Live reads (M1, and `vss = "preferred"` fallback): the original path itself, `\\?\`
/// prefixed on Windows so long paths work.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveResolver;

impl Resolver for LiveResolver {
    fn resolve(&self, original: &Path) -> Resolved {
        match verbatim(original) {
            Some(read) => Resolved::Read(read),
            None => Resolved::Blocked("expected a local drive-absolute path".into()),
        }
    }
}

/// Gives a local drive-absolute path the verbatim prefix on Windows.
/// On other platforms, returns the original path.
#[must_use]
fn verbatim(original: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let wide: Vec<u16> = original.as_os_str().encode_wide().collect();
        let wide = hodd_vss::path::verbatim_disk_path(&wide)?;
        Some(PathBuf::from(OsString::from_wide(&wide)))
    }
    #[cfg(not(windows))]
    {
        Some(original.to_path_buf())
    }
}

/// Test and fake resolver: every original path under `from` is read from the same
/// relative path under `to`. Optionally some original directories are blocked.
#[derive(Debug, Clone)]
pub struct PrefixResolver {
    from: PathBuf,
    to: PathBuf,
    blocked: Vec<PathBuf>,
}

impl PrefixResolver {
    #[must_use]
    pub fn new(from: impl Into<PathBuf>, to: impl Into<PathBuf>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            blocked: Vec::new(),
        }
    }

    /// Blocks `original` and everything below it.
    #[must_use]
    pub fn block(mut self, original: impl Into<PathBuf>) -> Self {
        self.blocked.push(original.into());
        self
    }
}

impl Resolver for PrefixResolver {
    fn resolve(&self, original: &Path) -> Resolved {
        if self.blocked.iter().any(|b| original.starts_with(b)) {
            return Resolved::Blocked("blocked by path mapping policy".into());
        }
        match original.strip_prefix(&self.from) {
            Ok(rel) if rel.as_os_str().is_empty() => Resolved::Read(self.to.clone()),
            Ok(rel) => Resolved::Read(self.to.join(rel)),
            Err(_) => Resolved::Outside,
        }
    }
}

/// M2: reads through the VSS shadow devices (design-vss.md §6.3).
impl Resolver for ShadowMap {
    fn resolve(&self, original: &Path) -> Resolved {
        match ShadowMap::resolve(self, &to_wide(original)) {
            Ok(Resolution::Shadow(p)) => Resolved::Read(from_wide(&p)),
            Ok(Resolution::Blocked { mount, reason }) => {
                Resolved::Blocked(format!("{reason:?} at {}", from_wide(&mount).display()))
            }
            Ok(Resolution::Outside) => Resolved::Outside,
            Err(e) => Resolved::Blocked(format!("path not resolvable: {e}")),
        }
    }
}

/// UTF-16 of a path, as hodd-vss's portable path code wants it.
#[must_use]
fn to_wide(p: &Path) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().collect()
    }
    #[cfg(not(windows))]
    {
        p.to_string_lossy().encode_utf16().collect()
    }
}

/// Inverse of [`to_wide`] (lossy off Windows, where only tests use it).
#[must_use]
fn from_wide(w: &[u16]) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_wide(w))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(String::from_utf16_lossy(w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_resolver_maps_and_blocks() {
        let r = PrefixResolver::new("/orig", "/fixture").block("/orig/b");
        assert_eq!(
            r.resolve(Path::new("/orig")),
            Resolved::Read("/fixture".into())
        );
        assert_eq!(
            r.resolve(Path::new("/orig/a/x")),
            Resolved::Read("/fixture/a/x".into())
        );
        assert!(matches!(
            r.resolve(Path::new("/orig/b/c")),
            Resolved::Blocked(_)
        ));
        assert_eq!(r.resolve(Path::new("/elsewhere")), Resolved::Outside);
    }

    #[test]
    fn live_resolver_is_identity_off_windows() {
        if !cfg!(windows) {
            assert_eq!(
                LiveResolver.resolve(Path::new("/a/b")),
                Resolved::Read("/a/b".into())
            );
        }
    }

    #[test]
    fn empty_shadow_map_is_outside() {
        let m = ShadowMap::default();
        assert_eq!(Resolver::resolve(&m, Path::new(r"C:\x")), Resolved::Outside);
    }
}
