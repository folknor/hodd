//! Where an original path is read from.

use std::path::{Path, PathBuf};

use hodd_vss::path::{Resolution, ShadowMap, walker_depth};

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

/// Live reads (including `vss = "preferred"` fallback): the original path itself, `\\?\`
/// prefixed on Windows so long paths work.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveResolver;

impl Resolver for LiveResolver {
    fn resolve(&self, original: &Path) -> Resolved {
        // Every original the walker asks about is a `Roots` root (drive-absolute on
        // Windows) or one joined with enumerated names, so a path that is not drive-absolute
        // is under no root: the walker reports `Outside` as an internal error.
        verbatim(original).map_or(Resolved::Outside, Resolved::Read)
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

/// Reads through the VSS shadow devices recorded in the snapshot map.
impl Resolver for ShadowMap {
    fn resolve(&self, original: &Path) -> Resolved {
        let wide = to_wide(original);
        match ShadowMap::resolve(self, &wide) {
            Ok(Resolution::Shadow(p)) => Resolved::Read(from_wide(&p)),
            Ok(Resolution::Blocked { mount, reason }) => Resolved::Blocked {
                reason: format!("{reason:?} at {}", from_wide(&mount).display()),
                // `mount` is the original spelled from the registered root plus the
                // consumed names, so it can differ from `original` in drive-letter case
                // only; equal depth, counted by the split `resolve` itself used, means the
                // block sits at `original` itself.
                at_entry: walker_depth(&mount).is_some()
                    && walker_depth(&mount) == walker_depth(&wide),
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
    use hodd_vss::path::SHADOW_DEVICE_NAMESPACE;

    #[cfg(not(windows))]
    #[test]
    fn live_resolver_is_identity_off_windows() {
        assert_eq!(
            LiveResolver.resolve(Path::new("/a/b")),
            Resolved::Read("/a/b".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn live_resolver_adds_verbatim_disk_prefix() {
        let original = Path::new(r"D:\Data\name. ");
        let Resolved::Read(read) = LiveResolver.resolve(original) else {
            panic!("drive-absolute path must resolve");
        };
        let plain: Vec<u16> = r"D:\Data\name. ".encode_utf16().collect();
        let verbatim = hodd_vss::path::verbatim_disk_path(&plain).expect("a disk path");
        let expected = String::from_utf16(&verbatim).expect("valid UTF-16");
        assert_eq!(read.as_os_str(), std::ffi::OsStr::new(&expected));
        assert_eq!(
            LiveResolver.resolve(Path::new(r"D:relative")),
            Resolved::Outside
        );
    }

    /// A blocked edge at `C:\Data\M` blocks `M` itself, but a path below it (reached only
    /// because `M` is an ordinary directory in the snapshot) is not blocked at its own entry.
    #[test]
    fn shadow_map_block_is_at_the_edge_only() -> anyhow::Result<()> {
        let map = map(&serde_json::json!({"Blocked": "MountChanged"}))?;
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
        // Not under the edge: read from the parent shadow, the odd name kept.
        assert_eq!(
            Resolver::resolve(&map, Path::new(r"C:\Data\odd.\J")),
            Resolved::Read(from_wide(&w(&format!(r"{}Data\odd.\J", device(1)))))
        );
        // A refused path names no edge.
        assert!(matches!(
            Resolver::resolve(&map, Path::new(r"C:\Data\..\J")),
            Resolved::Blocked {
                at_entry: false,
                ..
            }
        ));
        Ok(())
    }

    fn device(n: u32) -> String {
        format!(r"{SHADOW_DEVICE_NAMESPACE}HarddiskVolumeShadowCopy{n}\")
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// Root `C:\Data` on volume 0, with an edge at `Data\<folder>` to volume 1 in `state`.
    fn map_with(folder: &[&str], state: &serde_json::Value) -> anyhow::Result<ShadowMap> {
        let mut edge = vec![w("Data")];
        edge.extend(folder.iter().map(|c| w(c)));
        Ok(serde_json::from_value(serde_json::json!({
            "roots": [{
                "drive": u16::from(b'C'),
                "original": [w("Data")],
                "volume": 0,
                "rel": [w("Data")],
            }],
            "volumes": [
                {
                    "name": w("volume1"),
                    "device": w(&device(1)),
                    "skip_reason": "VolumeSkipped",
                    "mounts": [{
                        "folder": edge,
                        "child": 1,
                        "state": state,
                    }],
                },
                {
                    "name": w("volume2"),
                    "device": w(&device(2)),
                    "skip_reason": "VolumeSkipped",
                    "mounts": [],
                },
            ],
        }))?)
    }

    fn map(state: &serde_json::Value) -> anyhow::Result<ShadowMap> {
        map_with(&["M"], state)
    }

    /// A planned mount below a name the root grammar refuses is crossed into its volume.
    #[test]
    fn mount_below_an_odd_name_is_crossed() -> anyhow::Result<()> {
        let map = map_with(&["odd.", "M"], &serde_json::json!("Crossable"))?;
        assert_eq!(
            Resolver::resolve(&map, Path::new(r"C:\Data\odd.\M\x")),
            Resolved::Read(from_wide(&w(&format!("{}x", device(2)))))
        );
        Ok(())
    }

    #[test]
    fn empty_shadow_map_is_outside() {
        let m = ShadowMap::default();
        assert_eq!(Resolver::resolve(&m, Path::new(r"C:\x")), Resolved::Outside);
    }
}
