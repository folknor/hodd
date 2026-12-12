//! Where an original path is read from (docs/design.md §2).

use std::path::{Path, PathBuf};

use hodd_vss::path::{Resolution, ShadowMap};

/// The answer of a [`Resolver`] for one original directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Read the directory from this path.
    Read(PathBuf),
    /// Must not be read (VSS mount policy, skipped volume): record it as an empty
    /// directory and do not descend. `reason` is for status. `at_entry` says the block sits
    /// at the queried path itself rather than at an ancestor: a mount point the walker
    /// reached below a blocked ancestor got there because that ancestor is an ordinary
    /// directory in the snapshot, so the ancestor's block does not apply to it.
    Blocked { reason: String, at_entry: bool },
    /// Not under any source root. Cannot happen for paths under a root; treated as a bug.
    Outside,
}

/// Maps original paths (`C:\...`) to the path they are read from.
pub trait Resolver: Send + Sync + std::fmt::Debug + 'static {
    fn resolve(&self, original: &Path) -> Resolved;
}

/// An unchanged read path has no mount mapping, and neither does a mount point under an
/// ancestor whose block does not reach it (see [`Resolved::Blocked`]). A redirected path
/// comes from the resolver's topology, never from the reparse point's link target.
#[cfg(any(windows, test))]
pub(crate) fn resolve_mount(resolved: Resolved, read: &Path) -> Option<Resolved> {
    match &resolved {
        Resolved::Read(mapped) if mapped == read => None,
        Resolved::Blocked {
            at_entry: false, ..
        } => None,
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
            None => Resolved::Blocked {
                reason: "expected a local drive-absolute path".into(),
                // Names no mount: a mount point falls back to a link, a root fails.
                at_entry: false,
            },
        }
    }
}

/// Gives a local drive-absolute path the verbatim prefix on Windows.
/// On other platforms, returns the original path.
///
/// The `cfg` here stays: the prefixing rule itself is `hodd_vss::path::verbatim_disk_path`,
/// a pure UTF-16 function tested on Linux; this function is only the native `OsStr`
/// conversion around it, and off Windows live reads use the path unchanged.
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

    /// Blocks `original` and everything below it. The walker consults the resolver only
    /// for roots and mount points, so a block on an ordinary directory has no effect there.
    #[must_use]
    pub fn block(mut self, original: impl Into<PathBuf>) -> Self {
        self.blocked.push(original.into());
        self
    }
}

impl Resolver for PrefixResolver {
    fn resolve(&self, original: &Path) -> Resolved {
        if self.blocked.iter().any(|b| original.starts_with(b)) {
            return Resolved::Blocked {
                reason: "blocked by path mapping policy".into(),
                at_entry: self.blocked.iter().any(|b| original == b),
            };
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
        let wide = to_wide(original);
        match ShadowMap::resolve(self, &wide) {
            Ok(Resolution::Shadow(p)) => Resolved::Read(from_wide(&p)),
            Ok(Resolution::Blocked { mount, reason }) => Resolved::Blocked {
                reason: format!("{reason:?} at {}", from_wide(&mount).display()),
                // `mount` is the original spelled from the registered root plus the
                // consumed names, so it can differ from `original` in drive-letter case
                // only; equal depth means the block sits at `original` itself.
                at_entry: depth(&mount) == depth(&wide),
            },
            Ok(Resolution::Outside) => Resolved::Outside,
            // A path the map cannot parse names no edge, so it is no evidence of a block at
            // a mount point: it falls back to a link there, and a root still fails on it.
            Err(e) => Resolved::Blocked {
                reason: format!("path not resolvable: {e}"),
                at_entry: false,
            },
        }
    }
}

/// Number of names in a drive-absolute Windows path (`C:\` is 1, `C:\a\b` is 3), on every
/// host: hodd-vss's paths are Windows-spelled even where tests run on Unix. The `?` of a
/// verbatim prefix, which `ShadowMap::resolve` accepts and drops, is not a name.
fn depth(w: &[u16]) -> usize {
    w.split(|&c| c == u16::from(b'\\'))
        .filter(|s| !s.is_empty() && *s != [u16::from(b'?')])
        .count()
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
            r.resolve(Path::new("/orig/b")),
            Resolved::Blocked { at_entry: true, .. }
        ));
        assert!(matches!(
            r.resolve(Path::new("/orig/b/c")),
            Resolved::Blocked {
                at_entry: false,
                ..
            }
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

    /// A blocked edge at `C:\Data\M` blocks `M` itself, but a path below it (reached only
    /// because `M` is an ordinary directory in the snapshot) is not blocked at its own entry.
    #[test]
    fn shadow_map_block_is_at_the_edge_only() -> anyhow::Result<()> {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let map: ShadowMap = serde_json::from_value(serde_json::json!({
            "roots": [{
                "drive": u16::from(b'C'),
                "original": [w("Data")],
                "volume": 0,
                "rel": [w("Data")],
            }],
            "volumes": [
                {
                    "name": w("volume1"),
                    "device": w(r"shadow1\"),
                    "skip_reason": "VolumeSkipped",
                    "mounts": [{
                        "folder": [w("Data"), w("M")],
                        "child": 1,
                        "state": {"Blocked": "MountChanged"},
                    }],
                },
                {
                    "name": w("volume2"),
                    "device": w(r"shadow2\"),
                    "skip_reason": "VolumeSkipped",
                    "mounts": [],
                },
            ],
        }))?;
        assert!(matches!(
            Resolver::resolve(&map, Path::new(r"c:\Data\M")),
            Resolved::Blocked { at_entry: true, .. }
        ));
        assert!(matches!(
            Resolver::resolve(&map, Path::new(r"C:\Data\M\J")),
            Resolved::Blocked {
                at_entry: false,
                ..
            }
        ));
        assert!(matches!(
            Resolver::resolve(&map, Path::new(r"C:\Data\odd.\J")),
            Resolved::Blocked {
                at_entry: false,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn empty_shadow_map_is_outside() {
        let m = ShadowMap::default();
        assert_eq!(Resolver::resolve(&m, Path::new(r"C:\x")), Resolved::Outside);
    }
}
