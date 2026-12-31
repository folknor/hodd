//! Where roots and mounted volumes are read from.

use std::path::{Path, PathBuf};

use hodd_vss::path::ShadowMap;

/// Answers the questions the walk has about read paths. Everything else is read where
/// its parent directory led.
pub trait Resolver: Send + Sync + std::fmt::Debug + 'static {
    /// The path a root (`C:\...`) is read from. `None` for a path that is not one of the
    /// resolver's roots, which the walk treats as a bug.
    fn root(&self, original: &Path) -> Option<PathBuf>;

    /// The path that the topmost directory of the original paths (`C:\`, or `/` on Unix) is
    /// read from, to read the directories above a root. They are looked up from there by
    /// their own names, never as the parents of [`Resolver::root`]'s answer: a root reached
    /// through a link is read somewhere else. `None` if the drive cannot be read.
    fn top(&self, original: &Path) -> Option<PathBuf>;

    /// The root directory to read a mounted volume from, given the target of a volume mount
    /// point the walk met (`\\?\Volume{g}\`). `None` leaves the mount a link.
    ///
    /// Every volume has one such path, and every path read on the volume starts with it:
    /// the walk uses that to notice a volume it is already reading.
    fn mounted_volume(&self, target: &Path) -> Option<PathBuf>;
}

/// Live reads (including `vss = "preferred"` fallback): the original path itself, `\\?\`
/// prefixed on Windows so long paths work. Volume mounts are not crossed.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveResolver;

impl Resolver for LiveResolver {
    fn root(&self, original: &Path) -> Option<PathBuf> {
        // `Roots` admits only drive-absolute paths on Windows.
        verbatim(original)
    }

    fn top(&self, original: &Path) -> Option<PathBuf> {
        verbatim(original)
    }

    fn mounted_volume(&self, _: &Path) -> Option<PathBuf> {
        None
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
        hodd_vss::path::verbatim_disk_path(&to_wide(original)).map(|wide| from_wide(&wide))
    }
    #[cfg(not(windows))]
    {
        Some(original.to_path_buf())
    }
}

/// Reads through the VSS shadow devices recorded in the snapshot map.
impl Resolver for ShadowMap {
    fn root(&self, original: &Path) -> Option<PathBuf> {
        ShadowMap::root(self, &to_wide(original)).map(|read| from_wide(&read))
    }

    fn top(&self, original: &Path) -> Option<PathBuf> {
        ShadowMap::drive(self, &to_wide(original)).map(|read| from_wide(&read))
    }

    fn mounted_volume(&self, target: &Path) -> Option<PathBuf> {
        ShadowMap::mounted_volume(self, &to_wide(target)).map(from_wide)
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
        assert_eq!(LiveResolver.root(Path::new("/a/b")), Some("/a/b".into()));
    }

    #[cfg(windows)]
    #[test]
    fn live_resolver_adds_verbatim_disk_prefix() {
        let original = Path::new(r"D:\Data\name. ");
        let read = LiveResolver
            .root(original)
            .expect("a drive-absolute path is read");
        let plain: Vec<u16> = r"D:\Data\name. ".encode_utf16().collect();
        let verbatim = hodd_vss::path::verbatim_disk_path(&plain).expect("a disk path");
        let expected = String::from_utf16(&verbatim).expect("valid UTF-16");
        assert_eq!(read.as_os_str(), std::ffi::OsStr::new(&expected));
        assert_eq!(LiveResolver.root(Path::new(r"D:relative")), None);
    }

    /// The target the reparse parser reports for a volume mount is what the map looks up.
    #[test]
    fn a_parsed_volume_mount_finds_its_captured_volume() -> anyhow::Result<()> {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let device = |n| format!(r"{SHADOW_DEVICE_NAMESPACE}HarddiskVolumeShadowCopy{n}\");
        let nt = |n| format!(r"\??\Volume{{{n}1111111-0000-0000-0000-00000000000a}}\");
        let volume = |n| hodd_vss::path::win32_link_target(&w(&nt(n)));
        let map: ShadowMap = serde_json::from_value(serde_json::json!({
            "roots": [{
                "drive": u16::from(b'C'),
                "original": [w("Data")],
                "volume": 0,
                "rel": [w("Data")],
            }],
            "drives": [{ "drive": u16::from(b'C'), "volume": 0, "rel": [] }],
            "volumes": [
                { "name": volume(1), "aliases": [], "device": w(&device(1)) },
                { "name": volume(2), "aliases": [], "device": w(&device(2)) },
            ],
        }))?;
        assert_eq!(
            Resolver::root(&map, Path::new(r"C:\Data")),
            Some(from_wide(&w(&format!("{}Data", device(1)))))
        );
        assert_eq!(Resolver::root(&map, Path::new(r"C:\Data\x")), None);
        assert_eq!(
            Resolver::top(&map, Path::new(r"C:\")),
            Some(from_wide(&w(&device(1))))
        );
        assert_eq!(Resolver::top(&map, Path::new(r"D:\")), None);

        for (n, expected) in [(2, Some(device(2))), (3, None)] {
            // A mount-point reparse buffer: tag, data length, reserved, then the substitute
            // name's offset and length, the print name's, and the substitute name.
            let name: Vec<u8> = w(&nt(n).to_uppercase())
                .iter()
                .flat_map(|c| c.to_le_bytes())
                .collect();
            let len = u16::try_from(name.len())?;
            let mut buf = hodd_vss::path::IO_REPARSE_TAG_MOUNT_POINT
                .to_le_bytes()
                .to_vec();
            for field in [len + 8, 0, 0, len, len, 0] {
                buf.extend_from_slice(&field.to_le_bytes());
            }
            buf.extend_from_slice(&name);
            let link = crate::reparse::parse_link(&buf).expect("a mount point");
            assert!(link.is_volume_mount);
            assert_eq!(
                Resolver::mounted_volume(&map, &from_wide(&link.target)),
                expected.map(|device| from_wide(&w(&device)))
            );
        }
        Ok(())
    }
}
