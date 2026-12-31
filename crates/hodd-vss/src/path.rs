//! Original-path parsing and translation into shadow device paths. Portable.
//!
//! Everything works on UTF-16 code units (`&[u16]`) so ill-formed names round-trip.
//!
//! This module is hodd's one Windows path grammar: the root grammar (`parse`), drive and
//! verbatim helpers (both directions, the DOS spelling of a verbatim UNC path included),
//! NT and volume-GUID names, the shadow device shape. It stays
//! in this crate rather than a separate path crate: hodd-source needs `ShadowMap` from here
//! in any case, so a split would not drop that dependency. The one other place that spells
//! a verbatim prefix is hodd-repo's write-through rename (`durable.rs`), which cannot depend
//! on this crate: it classifies the destination with std's prefix parser and only emits the
//! prefix, with no component grammar of its own. Source-root parsing refuses UNC.

pub(crate) const BACKSLASH: u16 = b'\\' as u16;
const SLASH: u16 = b'/' as u16;
const COLON: u16 = b':' as u16;
const DOT: u16 = b'.' as u16;
const SPACE: u16 = b' ' as u16;
const VERBATIM_PREFIX: &[u16] = &[BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];

#[cfg(any(windows, test))]
pub(crate) fn split_components(s: &[u16]) -> Vec<Vec<u16>> {
    s.split(|&c| c == BACKSLASH)
        .filter(|c| !c.is_empty())
        .map(<[u16]>::to_vec)
        .collect()
}

/// Why a path was rejected by [`parse`]. After `parse`, a path has one meaning to both Win32
/// and the mapper; everything ambiguous is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path is relative")]
    Relative,
    #[error("drive-relative paths (`C:x`, `C:`) are not accepted")]
    DriveRelative,
    #[error("UNC paths are not accepted (remote sources are unsupported)")]
    Unc,
    #[error("device namespace paths (`\\\\.\\`) are not accepted")]
    DeviceNamespace,
    #[error("`\\\\?\\GLOBALROOT` paths are not accepted")]
    GlobalRoot,
    #[error("volume GUID paths are not accepted as source roots in v1")]
    VolumeGuid,
    #[error("`\\\\?\\` prefix not followed by a drive-absolute path")]
    UnsupportedVerbatim,
    #[error("path contains a NUL character")]
    Nul,
    #[error("forward slashes are not accepted; use `\\`")]
    ForwardSlash,
    #[error("`:` after the drive (alternate data stream) is not accepted")]
    Stream,
    #[error("component is a reserved DOS device name")]
    ReservedName,
    #[error("`.` and `..` components are not accepted")]
    DotComponent,
    #[error("empty path component")]
    EmptyComponent,
    #[error("component ends in `.` or space (Win32 would rewrite it)")]
    TrailingDotOrSpace,
    #[error("component contains a character Win32 does not allow in names")]
    InvalidChar,
}

/// A validated drive-absolute path: `X:\c1\c2...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPath {
    /// Upper-case ASCII drive letter.
    drive: u16,
    components: Vec<Vec<u16>>,
}

impl ParsedPath {
    pub fn drive(&self) -> u16 {
        self.drive
    }

    pub fn components(&self) -> &[Vec<u16>] {
        &self.components
    }

    /// Caller spelling without a trailing separator (`C:\` for the drive root), with the
    /// drive letter upper-cased.
    pub fn original(&self) -> Vec<u16> {
        spell_original(self.drive, &self.components)
    }

    /// `\\?\` + [`ParsedPath::original`]: the spelling used for the no-follow open.
    pub fn verbatim(&self) -> Vec<u16> {
        self.verbatim_with_components(&self.components)
    }

    /// Verbatim spellings from this path up to and including its drive root.
    pub fn verbatim_ancestors(&self) -> impl Iterator<Item = Vec<u16>> + '_ {
        (0..=self.components.len())
            .rev()
            .map(|n| self.verbatim_with_components(&self.components[..n]))
    }

    fn verbatim_with_components(&self, components: &[Vec<u16>]) -> Vec<u16> {
        let mut out = prefix_verbatim(&[self.drive, COLON, BACKSLASH]);
        join_into(&mut out, components);
        out
    }

    /// The root of this path's drive.
    #[cfg(windows)]
    pub(crate) fn drive_path(&self) -> Self {
        Self {
            drive: self.drive,
            components: Vec::new(),
        }
    }

    /// `X:\`, for `GetDriveTypeW`.
    pub fn drive_root(&self) -> Vec<u16> {
        vec![self.drive, COLON, BACKSLASH]
    }
}

/// `X:\c1\c2`, `X:\` for the drive root.
fn spell_original(drive: u16, components: &[Vec<u16>]) -> Vec<u16> {
    let mut out = vec![drive, COLON, BACKSLASH];
    join_into(&mut out, components);
    out
}

fn join_into(out: &mut Vec<u16>, comps: &[Vec<u16>]) {
    for (i, c) in comps.iter().enumerate() {
        if i > 0 {
            out.push(BACKSLASH);
        }
        out.extend_from_slice(c);
    }
}

fn starts_with_ascii_ci(s: &[u16], prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.iter()
            .zip(prefix.bytes())
            .all(|(&a, b)| u8::try_from(a).is_ok_and(|a| a.eq_ignore_ascii_case(&b)))
}

#[cfg(any(windows, test))]
pub(crate) fn is_extended_unc_path(path: &[u16]) -> bool {
    path.strip_prefix(VERBATIM_PREFIX)
        .is_some_and(|rest| starts_with_ascii_ci(rest, r"UNC\"))
}

fn eq_ascii_ci(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&x, &y)| ascii_upper(x) == ascii_upper(y))
}

fn ascii_upper(c: u16) -> u16 {
    if (u16::from(b'a')..=u16::from(b'z')).contains(&c) {
        c - 32
    } else {
        c
    }
}

fn is_ascii_letter(c: u16) -> bool {
    (u16::from(b'a')..=u16::from(b'z')).contains(&c)
        || (u16::from(b'A')..=u16::from(b'Z')).contains(&c)
}

/// Checks for an ASCII drive letter followed by a colon in bytes or UTF-16 code units.
pub fn has_drive_prefix<T: Copy + Into<u16>>(path: &[T]) -> bool {
    let [letter, colon, ..] = path else {
        return false;
    };
    is_ascii_letter((*letter).into()) && (*colon).into() == COLON
}

/// Checks for an initial drive letter, colon and backslash in bytes or UTF-16 code units.
pub fn is_drive_absolute<T: Copy + Into<u16>>(path: &[T]) -> bool {
    has_drive_prefix(path) && path.get(2).is_some_and(|&c| c.into() == BACKSLASH)
}

fn prefix_verbatim(path: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(VERBATIM_PREFIX.len() + path.len());
    out.extend_from_slice(VERBATIM_PREFIX);
    out.extend_from_slice(path);
    out
}

/// Gives a local drive-absolute path the verbatim prefix, preserving its spelling.
/// This checks the root syntax only. Walker names may contain arbitrary UTF-16.
pub fn verbatim_disk_path(path: &[u16]) -> Option<Vec<u16>> {
    if let Some(rest) = path.strip_prefix(VERBATIM_PREFIX) {
        is_drive_absolute(rest).then(|| path.to_vec())
    } else {
        is_drive_absolute(path).then(|| prefix_verbatim(path))
    }
}

/// The DOS spelling of a verbatim disk path (`\\?\X:\...` to `X:\...`) or verbatim UNC path
/// (`\\?\UNC\server\share...` to `\\server\share...`), the tail kept as supplied. `None`
/// for anything else, including `\\?\X:` without its root separator and a UNC path with an
/// empty server or share. The `UNC` marker is matched in upper case only, as std's prefix
/// parser does. This is a candidate only: whether DOS parsing reads it back unchanged
/// (trailing dots and spaces, `.` components, length) is the caller's check.
#[must_use]
pub fn dos_spelling(path: &[u16]) -> Option<Vec<u16>> {
    let rest = path.strip_prefix(VERBATIM_PREFIX)?;
    if is_drive_absolute(rest) {
        return Some(rest.to_vec());
    }
    let unc = rest.strip_prefix(&[u16::from(b'U'), u16::from(b'N'), u16::from(b'C'), BACKSLASH])?;
    let mut parts = unc.splitn(3, |&c| c == BACKSLASH);
    let (server, share) = (parts.next()?, parts.next()?);
    if server.is_empty() || share.is_empty() {
        return None;
    }
    let mut out = vec![BACKSLASH, BACKSLASH];
    out.extend_from_slice(unc);
    Some(out)
}

/// Splits a drive-absolute path into its drive (`C:`) and the rest, which starts with the
/// separator and keeps any trailing one. `None` unless the path is drive-absolute.
#[must_use]
pub fn split_drive_absolute(path: &str) -> Option<(&str, &str)> {
    // The drive letter and colon are ASCII, so byte 2 is a character boundary.
    is_drive_absolute(path.as_bytes()).then(|| path.split_at(2))
}

/// Whether `path` is exactly a drive (`C:`), with nothing after the colon.
#[must_use]
pub fn is_drive<T: Copy + Into<u16>>(path: &[T]) -> bool {
    path.len() == 2 && has_drive_prefix(path)
}

/// Appends one component to a path, with a separator unless the path already ends in one
/// (a drive root `C:\`).
pub fn push_component(path: &mut Vec<u16>, component: &[u16]) {
    if !path.is_empty() && path.last() != Some(&BACKSLASH) {
        path.push(BACKSLASH);
    }
    path.extend_from_slice(component);
}

/// The NT object-manager prefix of a reparse point's substitute name.
const NT_PREFIX: &[u16] = &[BACKSLASH, b'?' as u16, b'?' as u16, BACKSLASH];

/// The Win32 spelling of a link's absolute substitute name, for programs that recreate the
/// link: `\??\C:\dir` to `C:\dir`, `\??\UNC\server\share` to `\\server\share`, anything else
/// in that namespace to its verbatim form (`\??\Volume{g}\` to `\\?\Volume{g}\`). A name
/// without the NT prefix is returned as it is.
///
/// Go's `os.Readlink`, and so stock restic, gives the same spellings, except that this one
/// stays verbatim where Win32 path parsing would turn the short spelling into another path:
/// `C:\odd.` names `C:\odd`, `C:` alone is drive-relative, `aux.c` can be a device.
#[must_use]
pub fn win32_link_target(substitute: &[u16]) -> Vec<u16> {
    let Some(rest) = substitute.strip_prefix(NT_PREFIX) else {
        return substitute.to_vec();
    };
    let verbatim = prefix_verbatim(rest);
    match dos_spelling(&verbatim) {
        Some(dos) if dos_parsing_keeps(&dos) => dos,
        _ => verbatim,
    }
}

/// Whether Win32 parsing reads a spelling from [`dos_spelling`] as the same components.
/// Conservative: a refused name may still be harmless. Length does not count.
fn dos_parsing_keeps(dos: &[u16]) -> bool {
    // `X:\`, or the two separators before a UNC server.
    let tail = &dos[if is_drive_absolute(dos) { 3 } else { 2 }..];
    let components = tail.strip_suffix(&[BACKSLASH]).unwrap_or(tail);
    tail.is_empty()
        || components.split(|&c| c == BACKSLASH).all(|c| {
            !c.is_empty()
                && !c.contains(&SLASH)
                && check_component(c).is_ok()
                && !is_rare_device_name(c)
        })
}

/// The length of `prefix` + `Volume{GUID}` at the start of `p` (the GUID in its 36-character
/// hyphenated form, hex digits in either case), or `None`. Works on UTF-16 units, so an
/// unpaired surrogate anywhere is simply not a GUID name.
fn volume_name_len(p: &[u16], prefix: &[u16]) -> Option<usize> {
    const GUID_LEN: usize = 36;
    let rest = p.strip_prefix(prefix)?;
    if !starts_with_ascii_ci(rest, "Volume{") {
        return None;
    }
    let open = prefix.len() + "Volume{".len();
    let guid = p.get(open..open + GUID_LEN)?;
    let valid_guid = guid.iter().enumerate().all(|(i, &c)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            c == u16::from(b'-')
        } else {
            u8::try_from(c).is_ok_and(|c| c.is_ascii_hexdigit())
        }
    });
    (valid_guid && p.get(open + GUID_LEN) == Some(&u16::from(b'}'))).then_some(open + GUID_LEN + 1)
}

/// `prefix` + `Volume{GUID}` when `p` is that with zero or one final separator, which is left
/// off.
fn volume_root<'a>(p: &'a [u16], prefix: &[u16]) -> Option<&'a [u16]> {
    let (name, rest) = p.split_at(volume_name_len(p, prefix)?);
    (rest.is_empty() || rest == [BACKSLASH]).then_some(name)
}

/// Whether a mount point's substitute name is a volume root in the NT namespace
/// (`\??\Volume{GUID}` with zero or one final separator), the target of a volume mount
/// folder rather than of a directory junction.
#[must_use]
pub fn is_nt_volume_root(name: &[u16]) -> bool {
    volume_root(name, NT_PREFIX).is_some()
}

const GLOBALROOT_DEVICE: &str = r"GLOBALROOT\Device\";

/// The namespace every shadow device base ([`is_shadow_device`]) starts with; the device
/// name and one separator follow.
pub const SHADOW_DEVICE_NAMESPACE: &str = r"\\?\GLOBALROOT\Device\";

/// A component the shadow map may store: non-empty, not `.` or `..`, and free of
/// separators, colons and NUL, so the stored component is the one the OS opens.
fn is_map_component(c: &[u16]) -> bool {
    !c.is_empty()
        && c != [DOT]
        && c != [DOT, DOT]
        && !c
            .iter()
            .any(|&ch| ch == 0 || ch == BACKSLASH || ch == SLASH || ch == COLON)
}

/// Whether `device` is a shadow device base as the map stores it: the verbatim
/// `GLOBALROOT\Device\` namespace, one device name, one trailing separator. The device
/// name is the provider's; no basename is assumed.
#[must_use]
pub fn is_shadow_device(device: &[u16]) -> bool {
    device.last() == Some(&BACKSLASH)
        && matches!(classify_shadow_path(device), ShadowPath::Shadow { device_len } if device_len == device.len())
}

/// How [`classify_shadow_path`] sees a read path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowPath {
    /// Not in the `GLOBALROOT` namespace: a live read.
    Live,
    /// A shadow device path; the first `device_len` units are the device base, including
    /// its trailing separator when the path has one.
    Shadow { device_len: usize },
    /// In the `GLOBALROOT` namespace but not a well-formed device path. Never a live read.
    Malformed,
}

/// Classifies a read path the way the resolver produces them: a shadow read is
/// [`is_shadow_device`]'s base followed by components, anything outside `GLOBALROOT` is
/// live, and a `GLOBALROOT` path of any other shape is malformed, never live.
#[must_use]
pub fn classify_shadow_path(path: &[u16]) -> ShadowPath {
    let Some(rest) = path.strip_prefix(VERBATIM_PREFIX) else {
        return ShadowPath::Live;
    };
    if !starts_with_ascii_ci(rest, "GLOBALROOT") {
        return ShadowPath::Live;
    }
    if !starts_with_ascii_ci(rest, GLOBALROOT_DEVICE) {
        return ShadowPath::Malformed;
    }
    let name_start = VERBATIM_PREFIX.len() + GLOBALROOT_DEVICE.len();
    let tail = &path[name_start..];
    let name_len = tail
        .iter()
        .position(|&c| c == BACKSLASH)
        .unwrap_or(tail.len());
    if !is_map_component(&tail[..name_len]) {
        return ShadowPath::Malformed;
    }
    let device_len = (name_start + name_len + 1).min(path.len());
    let suffix = &path[device_len..];
    if !suffix.is_empty() && !suffix.split(|&c| c == BACKSLASH).all(is_map_component) {
        return ShadowPath::Malformed;
    }
    ShadowPath::Shadow { device_len }
}

/// Parses a caller-supplied source root.
pub fn parse(p: &[u16]) -> Result<ParsedPath, PathError> {
    if p.is_empty() {
        return Err(PathError::Empty);
    }
    if p.contains(&0) {
        return Err(PathError::Nul);
    }
    if p.contains(&SLASH) {
        return Err(PathError::ForwardSlash);
    }
    let mut rest = p;
    if rest.starts_with(&[BACKSLASH, BACKSLASH]) {
        if let Some(after) = rest.strip_prefix(VERBATIM_PREFIX) {
            if starts_with_ascii_ci(after, r"UNC\") {
                return Err(PathError::Unc);
            }
            if starts_with_ascii_ci(after, r"GLOBALROOT") {
                return Err(PathError::GlobalRoot);
            }
            if starts_with_ascii_ci(after, "Volume{") {
                return Err(PathError::VolumeGuid);
            }
            if is_drive_absolute(after) {
                rest = after;
            } else {
                return Err(PathError::UnsupportedVerbatim);
            }
        } else if starts_with_ascii_ci(rest, r"\\.\") {
            return Err(PathError::DeviceNamespace);
        } else {
            return Err(PathError::Unc);
        }
    }
    if !has_drive_prefix(rest) {
        return Err(PathError::Relative);
    }
    if !is_drive_absolute(rest) {
        return Err(PathError::DriveRelative);
    }
    let drive = ascii_upper(rest[0]);
    let tail = &rest[3..];
    let mut components = Vec::new();
    if !tail.is_empty() {
        let parts: Vec<&[u16]> = tail.split(|&c| c == BACKSLASH).collect();
        let last = parts.len() - 1;
        for (i, part) in parts.into_iter().enumerate() {
            if part.is_empty() {
                if i == last && i > 0 {
                    break; // one trailing separator
                }
                return Err(PathError::EmptyComponent);
            }
            check_component(part)?;
            components.push(part.to_vec());
        }
    }
    Ok(ParsedPath { drive, components })
}

// Win32 also recognizes CONIN$/CONOUT$ and superscript COM/LPT digits as DOS devices. We do
// not reject them: source opens use `\\?\` and shadow results use `\\?\GLOBALROOT`, which
// bypass Win32's DOS-device path parsing. The same holds for the names in this list, which
// is why only configured paths are refused for them: names the walker enumerates are never
// parsed.
const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL"];

fn check_component(c: &[u16]) -> Result<(), PathError> {
    if c == [DOT] || c == [DOT, DOT] {
        return Err(PathError::DotComponent);
    }
    if c.contains(&COLON) {
        return Err(PathError::Stream);
    }
    if c.iter()
        .any(|&ch| ch < 0x20 || "<>\"|?*".encode_utf16().any(|x| x == ch))
    {
        return Err(PathError::InvalidChar);
    }
    if matches!(c.last(), Some(&DOT) | Some(&SPACE)) {
        return Err(PathError::TrailingDotOrSpace);
    }
    if is_reserved_name(c) {
        return Err(PathError::ReservedName);
    }
    Ok(())
}

/// Whether a name is one of the common DOS device spellings (`CON`, `aux.c`, `COM1.log`,
/// ...), compared ignoring ASCII case on the stem before the first dot, trailing spaces
/// trimmed. Root opens use verbatim paths and shadow paths use GLOBALROOT, so this need not
/// emulate all DOS parsing.
#[must_use]
pub fn is_reserved_name(c: &[u16]) -> bool {
    let stem_trimmed = device_stem(c);
    let reserved_plain = RESERVED.iter().any(|r| {
        let r: Vec<u16> = r.encode_utf16().collect();
        eq_ascii_ci(stem_trimmed, &r)
    });
    let reserved_numbered = stem_trimmed.len() == 4
        && (starts_with_ascii_ci(stem_trimmed, "COM") || starts_with_ascii_ci(stem_trimmed, "LPT"))
        && (u16::from(b'0')..=u16::from(b'9')).contains(&stem_trimmed[3]);
    reserved_plain || reserved_numbered
}

/// The part of a name DOS device matching looks at: before the first dot, without trailing
/// spaces.
fn device_stem(c: &[u16]) -> &[u16] {
    let end = c.iter().position(|&ch| ch == DOT).unwrap_or(c.len());
    let mut stem = &c[..end];
    while let Some((&SPACE, head)) = stem.split_last() {
        stem = head;
    }
    stem
}

/// The device names [`is_reserved_name`] leaves out: `CONIN$`, `CONOUT$`, and `COM` or `LPT`
/// with a superscript 1, 2 or 3. They matter only for a name that goes through DOS parsing.
fn is_rare_device_name(c: &[u16]) -> bool {
    let stem = device_stem(c);
    let is = |name: &str| stem.len() == name.len() && starts_with_ascii_ci(stem, name);
    is("CONIN$")
        || is("CONOUT$")
        || (stem.len() == 4
            && (starts_with_ascii_ci(stem, "COM") || starts_with_ascii_ci(stem, "LPT"))
            && matches!(stem[3], 0xB9 | 0xB2 | 0xB3))
}

// On the wire (hodd's worker job): every field written and required, unknown fields
// refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct RootEntry {
    drive: u16,
    original: Vec<Vec<u16>>,
    volume: usize,
    rel: Vec<Vec<u16>>,
}

/// The directory a drive letter named at discovery. `rel` is empty for an ordinary drive and
/// the substituted directory for a `subst` drive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct DriveEntry {
    drive: u16,
    volume: usize,
    rel: Vec<Vec<u16>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct VolumeEntry {
    /// `\\?\Volume{g}\`.
    name: Vec<u16>,
    /// Its other names, in the same form, that planning found stored in mounts.
    aliases: Vec<Vec<u16>>,
    /// Device path with one trailing `\`.
    device: Vec<u16>,
}

impl VolumeEntry {
    fn names(&self) -> impl Iterator<Item = &[u16]> {
        std::iter::once(&self.name)
            .chain(&self.aliases)
            .map(Vec::as_slice)
    }
}

/// Where the source roots and the captured volumes are read from.
///
/// It holds no mount folders. Planning finds them on the live volumes, but only to decide
/// which volumes to capture: a rename before the snapshot can move a folder, so its planned
/// location says nothing certain about the shadow. The walker meets each mount point in the
/// shadow with its target in hand and looks the volume up by that
/// ([`ShadowMap::mounted_volume`]). Relocating planned folders by file id would not do: a
/// folder renamed away and then recreated is in two places, and an id finds one of them.
///
/// A volume can have several GUID names, and a mount keeps the one it was made with. Planning
/// asks Windows which volume each stored name belongs to and lists the name with that volume. A
/// name first met in the shadow, on a mount that appeared or moved after planning, is not
/// known here, and the walker reports the mount as not read.
///
/// Every volume listed may be crossed into from any mount point that names it, whether or
/// not a root lies on it. [`ShadowMap::validate`] checks structure only. That the devices
/// belong to one verified snapshot set is the word of the requester that built the map.
///
/// Drives are listed apart from the roots, for the directories above a root. A root reached
/// through a junction is read somewhere else entirely, so the parents of its read path are not
/// the parents of its name. [`ShadowMap::drive`] says where to look those up instead.
///
/// With the `serde` feature the map can be serialised and handed to another process.
/// Deserialisation runs [`ShadowMap::validate`] and refuses an inconsistent map, since
/// [`ShadowMap::root`] indexes its tables and would panic on one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "UncheckedShadowMap"))]
pub struct ShadowMap {
    roots: Vec<RootEntry>,
    drives: Vec<DriveEntry>,
    volumes: Vec<VolumeEntry>,
}

/// The wire form of [`ShadowMap`] before validation.
#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedShadowMap {
    roots: Vec<RootEntry>,
    drives: Vec<DriveEntry>,
    volumes: Vec<VolumeEntry>,
}

#[cfg(feature = "serde")]
impl TryFrom<UncheckedShadowMap> for ShadowMap {
    type Error = String;

    fn try_from(raw: UncheckedShadowMap) -> Result<Self, String> {
        let map = ShadowMap {
            roots: raw.roots,
            drives: raw.drives,
            volumes: raw.volumes,
        };
        map.validate()?;
        Ok(map)
    }
}

impl ShadowMap {
    /// Builds the map from a plan; `device(i)` gives the shadow device of planned volume `i`
    /// (with one trailing `\`). `drives` are discovered drive roots. One whose volume was
    /// not captured is left out.
    #[cfg(any(windows, test))]
    pub(crate) fn from_plan(
        plan: &crate::plan::Plan,
        drives: &[crate::plan::SourceRoot],
        mut device: impl FnMut(usize) -> Vec<u16>,
    ) -> Self {
        let volumes = plan
            .volumes
            .iter()
            .enumerate()
            .map(|(i, v)| VolumeEntry {
                name: v.name.clone(),
                aliases: v.aliases.clone(),
                device: device(i),
            })
            .collect();
        let roots = plan
            .roots
            .iter()
            .map(|r| RootEntry {
                drive: r.original.drive(),
                original: r.original.components().to_vec(),
                volume: r.volume,
                rel: r.rel.clone(),
            })
            .collect();
        let drives = drives
            .iter()
            .filter_map(|d| {
                Some(DriveEntry {
                    drive: d.original.drive(),
                    volume: plan.captured(&d.volume)?,
                    rel: d.rel.clone(),
                })
            })
            .collect();
        ShadowMap {
            roots,
            drives,
            volumes,
        }
    }

    /// Checks the internal consistency a map built by this crate always has: every volume
    /// index in range, drive letters upper-case ASCII, volume names `\\?\Volume{GUID}\`,
    /// devices ending in one `\`, and no root, volume or device listed twice. A device
    /// identifies its volume to the walker, and a name listed twice would make
    /// [`ShadowMap::mounted_volume`] ambiguous. Deserialisation runs it.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.volumes.len();
        for (i, r) in self.roots.iter().enumerate() {
            if r.volume >= n {
                return Err(format!("root {i}: volume index {} out of range", r.volume));
            }
            if !(u16::from(b'A')..=u16::from(b'Z')).contains(&r.drive) {
                return Err(format!("root {i}: drive is not an upper-case letter"));
            }
            if !r.original.iter().chain(&r.rel).all(|c| is_map_component(c)) {
                return Err(format!("root {i}: invalid path component"));
            }
            if self.roots[..i]
                .iter()
                .any(|o| o.drive == r.drive && o.original == r.original)
            {
                return Err(format!("root {i}: listed twice"));
            }
        }
        for (i, d) in self.drives.iter().enumerate() {
            if d.volume >= n {
                return Err(format!("drive {i}: volume index {} out of range", d.volume));
            }
            if !(u16::from(b'A')..=u16::from(b'Z')).contains(&d.drive) {
                return Err(format!("drive {i}: not an upper-case letter"));
            }
            if !d.rel.iter().all(|c| is_map_component(c)) {
                return Err(format!("drive {i}: invalid path component"));
            }
            if self.drives[..i].iter().any(|o| o.drive == d.drive) {
                return Err(format!("drive {i}: listed twice"));
            }
        }
        for (i, v) in self.volumes.iter().enumerate() {
            if !v
                .names()
                .all(|n| volume_root(n, VERBATIM_PREFIX).is_some() && n.ends_with(&[BACKSLASH]))
            {
                return Err(format!(
                    "volume {i}: name must be a volume GUID path with one trailing `\\`"
                ));
            }
            if !is_shadow_device(&v.device) {
                return Err(format!(
                    "volume {i}: device must be a GLOBALROOT device with one trailing `\\`"
                ));
            }
            let earlier = &self.volumes[..i];
            if v.names().enumerate().any(|(n, name)| {
                earlier
                    .iter()
                    .flat_map(VolumeEntry::names)
                    .chain(v.names().take(n))
                    .any(|other| eq_ascii_ci(other, name))
            }) || earlier.iter().any(|o| eq_ascii_ci(&o.device, &v.device))
            {
                return Err(format!("volume {i}: name or device listed twice"));
            }
        }
        Ok(())
    }

    /// Every registered root as the caller spelled it ([`ParsedPath::original`]), in
    /// request order. A holder of the map compares these with its own roots.
    pub fn root_originals(&self) -> Vec<Vec<u16>> {
        self.roots
            .iter()
            .map(|r| spell_original(r.drive, &r.original))
            .collect()
    }

    /// Original root, volume name and shadow device for each registered root, for display.
    pub fn mappings(&self) -> impl Iterator<Item = (String, String, String)> + '_ {
        self.roots.iter().map(|root| {
            let volume = &self.volumes[root.volume];
            (
                String::from_utf16_lossy(&spell_original(root.drive, &root.original)),
                String::from_utf16_lossy(&volume.name),
                String::from_utf16_lossy(&volume.device),
            )
        })
    }

    /// The shadow path of a registered root, or `None` for any other path. Components match
    /// exactly. Valid only while the snapshot set lives: the device disappears when the set
    /// is completed or aborted.
    ///
    /// The path is the volume-relative location read from the root's handle at discovery.
    /// Before handing out the map, the requester opened that same path in the shadow, checked
    /// that no component has a reparse tag other than a cloud one and compared the file id, so
    /// it cannot lead through a mount folder.
    #[must_use]
    pub fn root(&self, original: &[u16]) -> Option<Vec<u16>> {
        let path = parse(original).ok()?;
        let root = self
            .roots
            .iter()
            .find(|r| r.drive == path.drive && r.original == path.components)?;
        let mut out = self.volumes[root.volume].device.clone();
        join_into(&mut out, &root.rel);
        Some(out)
    }

    /// The shadow path of the directory that the drive of `path` names, to look up the
    /// directories above a root by their own names. `None` if that volume was not captured or
    /// the drive could not be tied to it.
    ///
    /// The drive letter was resolved at discovery, as the roots were, and what is read there
    /// is the state of the snapshot. This relies on the drive mapping being stable during
    /// discovery: a letter that changes and changes back between two lookups goes unseen. A
    /// letter that changes afterwards makes no difference, since the roots' own data comes
    /// from the volume found at discovery too.
    #[must_use]
    pub fn drive(&self, path: &[u16]) -> Option<Vec<u16>> {
        let path = parse(path).ok()?;
        let drive = self.drives.iter().find(|d| d.drive == path.drive)?;
        let mut out = self.volumes[drive.volume].device.clone();
        join_into(&mut out, &drive.rel);
        Some(out)
    }

    /// The shadow device (with its trailing `\`) of the captured volume that a mount point's
    /// target names: `\\?\Volume{GUID}` with or without a final separator, ASCII case
    /// ignored. `None` when the volume was not captured or the target is something else.
    #[must_use]
    pub fn mounted_volume(&self, target: &[u16]) -> Option<&[u16]> {
        let target = volume_root(target, VERBATIM_PREFIX)?;
        self.volumes
            .iter()
            .find(|v| {
                v.names()
                    .filter_map(|n| volume_root(n, VERBATIM_PREFIX))
                    .any(|name| eq_ascii_ci(name, target))
            })
            .map(|v| v.device.as_slice())
    }
}

/// The mount-point reparse tag used by Windows.
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// The symbolic-link reparse tag used by Windows.
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// `IO_REPARSE_TAG_CLOUD` .. `IO_REPARSE_TAG_CLOUD_F`: `0x9000_x01A`.
const CLOUD_MASK: u32 = 0xFFFF_0FFF;
const CLOUD_BASE: u32 = 0x9000_001A;

/// Whether `tag` is a Cloud Files tag. Such a tag says that a provider manages the entry. It
/// redirects no names: what lies below a directory with this tag is on the same volume, in
/// that directory. Whether the entry's data or children are local is told by its recall
/// attributes, not by the tag.
#[must_use]
pub const fn is_cloud_tag(tag: u32) -> bool {
    tag & CLOUD_MASK == CLOUD_BASE
}

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// What a directory above a source root in a shadow copy means for reaching the root by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ancestor {
    /// Names below it can be opened.
    Passable,
    /// A cloud directory with a recall attribute: some of its entries exist only at the
    /// provider. Looking a name up in it can make the provider fetch entries, so the walker
    /// does not, and a root below it is an entry error.
    PartlyPresent,
    /// A link, which would lead out of the shadow, another tag hodd does not read through, or
    /// no directory.
    Refused,
}

/// The one rule for ancestors, for the walker and for the requester's root verification,
/// given the attributes and the reparse tag of the ancestor's handle.
///
/// An untagged directory passes even with a recall attribute: Windows can hide the cloud tag
/// from a process, and refusing there would lose roots that can be read. On a handle
/// `0x40000` is `FILE_ATTRIBUTE_EA`, so an enumeration-only `FILE_ATTRIBUTE_RECALL_ON_OPEN`
/// is not seen here.
#[must_use]
pub const fn classify_ancestor(attributes: u32, tag: u32) -> Ancestor {
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        Ancestor::Refused
    } else if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        Ancestor::Passable
    } else if !is_cloud_tag(tag) {
        Ancestor::Refused
    } else if attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0 {
        Ancestor::PartlyPresent
    } else {
        Ancestor::Passable
    }
}

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Storage::FileSystem as fs;
    use windows_sys::Win32::System::SystemServices as ss;
    assert!(FILE_ATTRIBUTE_DIRECTORY == fs::FILE_ATTRIBUTE_DIRECTORY);
    assert!(FILE_ATTRIBUTE_REPARSE_POINT == fs::FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
    assert!(IO_REPARSE_TAG_MOUNT_POINT == ss::IO_REPARSE_TAG_MOUNT_POINT);
    assert!(IO_REPARSE_TAG_SYMLINK == ss::IO_REPARSE_TAG_SYMLINK);
    assert!(CLOUD_MASK == !ss::IO_REPARSE_TAG_CLOUD_MASK);
    assert!(CLOUD_BASE == ss::IO_REPARSE_TAG_CLOUD);
};

/// Raw names from a mount-point or symbolic-link reparse buffer.
#[derive(Debug, PartialEq, Eq)]
pub struct ReparseLink {
    pub substitute_name: Vec<u16>,
    pub print_name: Vec<u16>,
    /// Raw symbolic-link flags, or `None` for a mount point.
    pub symlink_flags: Option<u32>,
}

/// Decodes both name ranges within the declared `ReparseDataLength`.
/// The names are UTF-16 code units and retain their original spelling.
#[must_use]
pub fn parse_reparse_link(buf: &[u8]) -> Option<ReparseLink> {
    let (header, data) = buf.split_at_checked(8)?;
    let tag = u32::from_le_bytes(header[..4].try_into().ok()?);
    let len = usize::from(u16::from_le_bytes(header[4..6].try_into().ok()?));
    let data = data.get(..len)?;
    let (names, rest) = data.split_at_checked(8)?;
    let (symlink_flags, path) = match tag {
        IO_REPARSE_TAG_MOUNT_POINT => (None, rest),
        IO_REPARSE_TAG_SYMLINK => {
            let (flags, path) = rest.split_at_checked(4)?;
            (Some(u32::from_le_bytes(flags.try_into().ok()?)), path)
        }
        _ => return None,
    };

    let read_name = |offset: [u8; 2], len: [u8; 2]| {
        let offset = usize::from(u16::from_le_bytes(offset));
        let len = usize::from(u16::from_le_bytes(len));
        if offset % 2 != 0 || len % 2 != 0 {
            return None;
        }
        let bytes = path.get(offset..offset + len)?;
        let (pairs, _) = bytes.as_chunks::<2>();
        Some(pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect())
    };
    Some(ReparseLink {
        substitute_name: read_name(names[..2].try_into().ok()?, names[2..4].try_into().ok()?)?,
        print_name: read_name(names[4..6].try_into().ok()?, names[6..8].try_into().ok()?)?,
        symlink_flags,
    })
}

#[cfg(any(windows, test))]
pub(crate) fn wide_eq_ascii_ci(a: &[u16], b: &[u16]) -> bool {
    eq_ascii_ci(a, b)
}

/// `\\?\Volume{g}\a\b` → (`\\?\Volume{g}\`, [a, b]).
#[cfg(any(windows, test))]
pub(crate) fn split_volume_path(p: &[u16]) -> Option<(Vec<u16>, Vec<Vec<u16>>)> {
    let end = volume_name_len(p, VERBATIM_PREFIX)?;
    let rest = &p[end..];
    if !rest.is_empty() && !rest.starts_with(&[BACKSLASH]) {
        return None;
    }
    let mut volume = p[..end].to_vec();
    volume.push(BACKSLASH);
    Some((volume, split_components(rest)))
}

/// The volume name (`\\?\Volume{g}\`) stored in the reparse buffer of a volume mount folder.
/// `None` for a junction or any other reparse point.
#[cfg(any(windows, test))]
pub(crate) fn stored_mount_target(buf: &[u8]) -> Option<Vec<u16>> {
    let link = parse_reparse_link(buf)?;
    if link.symlink_flags.is_some() || !is_nt_volume_root(&link.substitute_name) {
        return None;
    }
    let mut name = win32_link_target(&link.substitute_name);
    if name.last() != Some(&BACKSLASH) {
        name.push(BACKSLASH);
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{FakeTopo, plan_for, source_root};

    pub(crate) fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn detects_extended_unc_in_handle_paths() {
        assert!(is_extended_unc_path(&w(r"\\?\uNc\server\share\dir")));
        assert!(!is_extended_unc_path(&w(r"\\?\UNC-other\dir")));
        assert!(!is_extended_unc_path(&w(r"\\?\C:\UNC\dir")));
        assert!(!is_extended_unc_path(&w(r"\\?\Volume{abc}\UNC\dir")));
    }

    fn ok(s: &str) -> ParsedPath {
        parse(&w(s)).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn err(s: &str) -> PathError {
        parse(&w(s)).expect_err(s)
    }

    #[test]
    fn splits_volume_path() {
        let (v, r) = split_volume_path(&w(&format!(r"{V1}a\b"))).expect("a volume path");
        assert_eq!(v, w(V1));
        assert_eq!(r, vec![w("a"), w("b")]);
        let (_, r) = split_volume_path(&w(&V1.to_ascii_lowercase())).expect("a volume path");
        assert!(r.is_empty());
    }

    #[test]
    fn rejects_malformed_volume_paths() {
        for invalid in [
            r"\\?\C:\folder}\a",
            r"\\?\Volume{}\a",
            r"\\?\Volume{abc}\a",
            r"\\?\Volume{z1111111-0000-0000-0000-000000000000}\a",
            r"\\?\Volume{11111111_0000-0000-0000-000000000000}\a",
            r"\\?\Volume{11111111-0000-0000-0000-000000000000}a\b",
        ] {
            assert_eq!(split_volume_path(&w(invalid)), None, "{invalid}");
        }
    }

    #[test]
    fn accepted_forms() {
        assert_eq!(ok(r"C:\").original(), w(r"C:\"));
        assert_eq!(ok(r"c:\Data\x").original(), w(r"C:\Data\x"));
        assert_eq!(ok(r"\\?\C:\Data").original(), w(r"C:\Data"));
        assert_eq!(ok(r"C:\Data\").original(), w(r"C:\Data"));
        assert_eq!(ok(r"C:\Data\").verbatim(), w(r"\\?\C:\Data"));
        assert_eq!(ok(r"C:\Data").verbatim(), w(r"\\?\C:\Data"));
        assert_eq!(ok(r"C:\").verbatim(), w(r"\\?\C:\"));
        assert_eq!(
            ok(r"C:\a.b\cone.d\COM\LPTX\Comfort.txt").components().len(),
            5
        );
        // ill-formed UTF-16 round-trips
        let mut lone = w(r"C:\x");
        lone.push(0xD800);
        assert_eq!(
            parse(&lone).expect("lone surrogate parses").original(),
            lone
        );
    }

    #[test]
    fn verbatim_ancestors_include_the_drive_root() {
        assert_eq!(
            ok(r"c:\Data\Nested")
                .verbatim_ancestors()
                .collect::<Vec<_>>(),
            vec![w(r"\\?\C:\Data\Nested"), w(r"\\?\C:\Data"), w(r"\\?\C:\")],
        );
    }

    #[test]
    fn verbatim_disk_spelling_preserves_walker_names() {
        let mut path = w(r"c:\dir\");
        path.push(0xD800);
        let mut expected = w(r"\\?\");
        expected.extend_from_slice(&path);
        assert_eq!(verbatim_disk_path(&path), Some(expected.clone()));
        assert_eq!(verbatim_disk_path(&expected), Some(expected));

        for path in [
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\C:\dir",
            r"\\?\GLOBALROOT\Device\volume",
            r"\\?\C:dir",
            r"C:dir",
            r"C:/dir",
        ] {
            assert_eq!(verbatim_disk_path(&w(path)), None, "{path}");
        }
    }

    #[test]
    fn dos_spelling_strips_only_well_formed_verbatim_prefixes() {
        assert_eq!(
            dos_spelling(&w(r"\\?\c:\dir\odd.")),
            Some(w(r"c:\dir\odd."))
        );
        assert_eq!(dos_spelling(&w(r"\\?\C:\")), Some(w(r"C:\")));
        assert_eq!(
            dos_spelling(&w(r"\\?\UNC\server\share\dir")),
            Some(w(r"\\server\share\dir"))
        );
        assert_eq!(
            dos_spelling(&w(r"\\?\UNC\server\share")),
            Some(w(r"\\server\share"))
        );
        for path in [
            r"C:\dir",
            r"\\server\share",
            r"\\?\C:",
            r"\\?\C:dir",
            r"\\?\UNC\server",
            r"\\?\UNC\\share",
            r"\\?\UNC\server\",
            r"\\?\unc\server\share",
            r"\\?\GLOBALROOT\Device\X",
            r"\\.\C:\dir",
        ] {
            assert_eq!(dos_spelling(&w(path)), None, "{path}");
        }
    }

    #[test]
    fn rejected_forms() {
        use PathError::*;
        let cases: &[(&str, PathError)] = &[
            ("", Empty),
            (r"Data\x", Relative),
            (r"\Data", Relative),
            ("C:", DriveRelative),
            ("C:x", DriveRelative),
            (r"\\server\share\x", Unc),
            (r"\\?\UNC\server\share", Unc),
            (r"\\.\C:\x", DeviceNamespace),
            (r"\\?\GLOBALROOT\Device\X", GlobalRoot),
            (
                r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\x",
                VolumeGuid,
            ),
            (r"\\?\C:", UnsupportedVerbatim),
            ("C:/Data", ForwardSlash),
            (r"C:\Data/x", ForwardSlash),
            (r"C:\file.txt:stream", Stream),
            (r"C:\a:b\c", Stream),
            (r"C:\CON", ReservedName),
            (r"C:\x\con.txt", ReservedName),
            (r"C:\nul", ReservedName),
            (r"C:\Aux.tar.gz", ReservedName),
            (r"C:\com1", ReservedName),
            (r"C:\LPT9.log", ReservedName),
            (r"C:\COM0", ReservedName),
            (r"C:\a\.\b", DotComponent),
            (r"C:\a\..\b", DotComponent),
            (r"C:\a\\b", EmptyComponent),
            (r"C:\\", EmptyComponent),
            (r"C:\a\\", EmptyComponent),
            (r"C:\a.", TrailingDotOrSpace),
            (r"C:\a \b", TrailingDotOrSpace),
            (r"C:\a?b", InvalidChar),
            (r"C:\a*", InvalidChar),
        ];
        for (s, e) in cases {
            assert_eq!(&err(s), e, "{s}");
        }
        assert_eq!(
            parse(&[u16::from(b'C'), COLON, BACKSLASH, u16::from(b'a'), 0]),
            Err(Nul)
        );
    }

    fn mount_point_buffer(name: &[u16]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&0xA000_0003u32.to_le_bytes());
        let data_len = u16::try_from(8 + name.len() * 2 + 2).expect("fits u16");
        let name_bytes = u16::try_from(name.len() * 2).expect("fits u16");
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // sub offset
        buf.extend_from_slice(&name_bytes.to_le_bytes());
        buf.extend_from_slice(&(name_bytes + 2).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        for c in name {
            buf.extend_from_slice(&c.to_le_bytes());
        }
        buf.extend_from_slice(&[0, 0]);
        buf
    }

    #[test]
    fn stored_mount_targets_are_volume_names() {
        let nt = V1.replace(r"\\?\", r"\??\");
        for stored in [nt.as_str(), nt.trim_end_matches('\\')] {
            let buf = mount_point_buffer(&w(stored));
            assert_eq!(stored_mount_target(&buf), Some(w(V1)), "{stored}");
        }
        for junction in [r"\??\C:\dir", &format!("{nt}dir")] {
            let buf = mount_point_buffer(&w(junction));
            assert_eq!(stored_mount_target(&buf), None, "{junction}");
        }
    }

    #[test]
    fn reparse_buffer_parsing() {
        let name = w(r"\??\Volume{abc}\");
        let mut buf = mount_point_buffer(&name);
        let link = parse_reparse_link(&buf).expect("mount point link parses");
        assert_eq!(link.substitute_name, name);
        assert!(link.print_name.is_empty());
        assert_eq!(link.symlink_flags, None);
        assert_eq!(parse_reparse_link(&buf[..20]), None);

        // The physical buffer still contains both names, beyond the declared payload.
        buf[4..6].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(parse_reparse_link(&buf), None);
    }

    const V1: &str = r"\\?\Volume{11111111-0000-0000-0000-000000000000}\";
    const V2: &str = r"\\?\Volume{22222222-0000-0000-0000-000000000000}\";
    const V3: &str = r"\\?\Volume{33333333-0000-0000-0000-000000000000}\";

    fn dev(i: usize) -> Vec<u16> {
        w(&format!(
            r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy{}\",
            i + 1
        ))
    }

    fn map(topo: &mut FakeTopo, roots: &[(&str, &str, &str)]) -> ShadowMap {
        map_with_drives(topo, roots, &[])
    }

    fn map_with_drives(
        topo: &mut FakeTopo,
        roots: &[(&str, &str, &str)],
        drives: &[(&str, &str, &str)],
    ) -> ShadowMap {
        let plan = plan_for(topo, roots).expect("plan");
        let drives: Vec<_> = drives
            .iter()
            .map(|(original, volume, rel)| source_root(original, volume, rel))
            .collect();
        ShadowMap::from_plan(&plan, &drives, dev)
    }

    #[test]
    fn drives_lead_to_the_directory_they_named_at_discovery() {
        let m = map_with_drives(
            &mut FakeTopo::default(),
            // `C:\p\jump` is a junction to the volume of D.
            &[(r"C:\p\jump\job", V2, r"other\job"), (r"D:\x", V2, "x")],
            &[
                (r"C:\", V1, ""),
                (r"D:\", &V2.to_ascii_uppercase(), ""),
                (r"W:\", V2, r"Sub\Dir"),
            ],
        );
        assert_eq!(m.validate(), Ok(()));
        let drive = |p: &str| m.drive(&w(p)).map(|p| String::from_utf16_lossy(&p));
        let device = String::from_utf16_lossy(&dev(0));
        // The volume of C was not captured: the root's data is elsewhere.
        assert_eq!(drive(r"C:\"), None);
        assert_eq!(drive(r"D:\"), Some(device.clone()));
        assert_eq!(drive(r"d:\x"), Some(device.clone()));
        assert_eq!(drive(r"W:\"), Some(format!(r"{device}Sub\Dir")));
        assert_eq!(drive(r"E:\"), None);

        let rejects = |why: &str, damage: &dyn Fn(&mut ShadowMap)| {
            let mut bad = m.clone();
            damage(&mut bad);
            assert!(bad.validate().is_err(), "{why}");
        };
        rejects("volume index", &|m| m.drives[0].volume = 99);
        rejects("drive case", &|m| m.drives[0].drive = u16::from(b'd'));
        rejects("component", &|m| m.drives[1].rel.push(w("..")));
        rejects("listed twice", &|m| m.drives.push(m.drives[0].clone()));
    }

    #[test]
    fn built_maps_validate_and_broken_ones_do_not() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let good = map(&mut topo, &[(r"C:\Data", V1, "Data")]);
        assert_eq!(good.validate(), Ok(()));
        assert_eq!(ShadowMap::default().validate(), Ok(()));
        let rejects = |why: &str, damage: &dyn Fn(&mut ShadowMap)| {
            let mut bad = good.clone();
            damage(&mut bad);
            assert!(bad.validate().is_err(), "{why}");
        };
        rejects("volume index", &|m| m.roots[0].volume = 99);
        rejects("drive case", &|m| m.roots[0].drive = u16::from(b'c'));
        rejects("root listed twice", &|m| m.roots.push(m.roots[0].clone()));
        rejects("volume listed twice", &|m| {
            m.volumes[1].name = w(&V1.to_ascii_lowercase());
        });
        rejects("alias of another volume", &|m| {
            m.volumes[1].aliases.push(w(&V1.to_ascii_lowercase()));
        });
        rejects("name of an earlier volume's alias", &|m| {
            m.volumes[0].aliases = vec![w(V2)];
        });
        rejects("alias listed twice", &|m| {
            m.volumes[0].aliases = vec![w(V3), w(V3)];
        });
        rejects("alias form", &|m| m.volumes[0].aliases.push(w("V")));
        rejects("device listed twice", &|m| {
            m.volumes[1].device = w(&String::from_utf16_lossy(&dev(0)).to_ascii_uppercase());
        });
        for name in [
            "V",
            r"\\?\Volume{1}\",
            r"\\?\Volume{11111111-0000-0000-0000-000000000000}",
            r"\\?\Volume{11111111-0000-0000-0000-000000000000}\x\",
            r"\??\Volume{11111111-0000-0000-0000-000000000000}\",
        ] {
            rejects(name, &|m| m.volumes[0].name = w(name));
        }
        // Devices outside the GLOBALROOT device namespace, or with a second level.
        for device in [
            r"shadow1\",
            r"\\?\GLOBALROOT\Device\X",
            r"\\?\GLOBALROOT\Device\",
            r"\\?\GLOBALROOT\Device\X\Y\",
            r"\\?\GLOBALROOT\X\",
            r"\\?\C:\X\",
        ] {
            rejects(device, &|m| m.volumes[0].device = w(device));
        }
        // Components that would split or escape differently when opened.
        for component in ["a:b", r"a\b", "..", "a/b"] {
            rejects(component, &|m| m.roots[0].rel.push(w(component)));
        }
    }

    #[test]
    fn shadow_paths_are_classified_by_the_device_shape() {
        let device = r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy7\";
        assert!(is_shadow_device(&w(device)));
        assert!(is_shadow_device(&w(r"\\?\globalroot\device\AnyProvider9\")));
        assert_eq!(
            classify_shadow_path(&w(&format!(r"{device}Data\x"))),
            ShadowPath::Shadow {
                device_len: device.len()
            }
        );
        // A crossed mount's target resolves to the bare device base.
        assert_eq!(
            classify_shadow_path(&w(device)),
            ShadowPath::Shadow {
                device_len: device.len()
            }
        );
        for live in [r"C:\Data", r"\\?\C:\Data", r"\\?\UNC\s\x"] {
            assert_eq!(classify_shadow_path(&w(live)), ShadowPath::Live, "{live}");
        }
        for malformed in [
            r"\\?\GLOBALROOT\Other\X\a",
            r"\\?\GLOBALROOT\Device\\a",
            r"\\?\GLOBALROOT\Device\X\..\a",
            r"\\?\GLOBALROOT\Device\X\a:b",
        ] {
            assert_eq!(
                classify_shadow_path(&w(malformed)),
                ShadowPath::Malformed,
                "{malformed}"
            );
        }
    }

    #[test]
    fn grammar_helpers() {
        assert_eq!(split_drive_absolute(r"D:\Win\"), Some(("D:", r"\Win\")));
        assert_eq!(split_drive_absolute("D:Win"), None);
        assert!(is_drive(b"c:".as_slice()));
        assert!(!is_drive(br"c:\".as_slice()));
        let mut p = w(r"C:\");
        push_component(&mut p, &w("a"));
        push_component(&mut p, &w("b"));
        assert_eq!(p, w(r"C:\a\b"));
        assert!(is_reserved_name(&w("aux.c")));
        assert!(!is_reserved_name(&w("auxc")));
        let root = r"\??\Volume{11111111-0000-0000-0000-00000000000a}";
        assert!(is_nt_volume_root(&w(root)));
        assert!(is_nt_volume_root(&w(&format!(r"{root}\"))));
        assert!(!is_nt_volume_root(&w(&format!(r"{root}\x"))));
        assert!(!is_nt_volume_root(&w(&root.replace("??", "?\\"))));
    }

    #[test]
    fn link_targets_stay_absolute_and_name_the_same_object() {
        for (substitute, target) in [
            (r"\??\C:\x", r"C:\x"),
            (r"\??\C:\", r"C:\"),
            (r"\??\c:\a b\x.y\", r"c:\a b\x.y\"),
            (r"\??\UNC\server\share", r"\\server\share"),
            (r"\??\UNC\server\c$\dir\", r"\\server\c$\dir\"),
            (
                r"\??\Volume{11111111-0000-0000-0000-000000000000}\",
                r"\\?\Volume{11111111-0000-0000-0000-000000000000}\",
            ),
            (r"\??\GLOBALROOT\Device\X\a", r"\\?\GLOBALROOT\Device\X\a"),
            // The short spelling would be relative or name something else.
            (r"\??\C:", r"\\?\C:"),
            (r"\??\C:x", r"\\?\C:x"),
            (r"\??\UNC\server", r"\\?\UNC\server"),
            (r"\??\C:\odd.", r"\\?\C:\odd."),
            (r"\??\C:\odd.\x", r"\\?\C:\odd.\x"),
            (r"\??\C:\trail ", r"\\?\C:\trail "),
            (r"\??\C:\a\..\b", r"\\?\C:\a\..\b"),
            (r"\??\C:\a\\b", r"\\?\C:\a\\b"),
            (r"\??\C:\\", r"\\?\C:\\"),
            (r"\??\C:\a/b", r"\\?\C:\a/b"),
            (r"\??\C:\aux.c", r"\\?\C:\aux.c"),
            (r"\??\C:\conin$", r"\\?\C:\conin$"),
            ("\\??\\C:\\com\u{b2}.log", "\\\\?\\C:\\com\u{b2}.log"),
            (r"\??\UNC\server\share\odd.", r"\\?\UNC\server\share\odd."),
            // No NT prefix: as stored.
            (r"C:\odd.", r"C:\odd."),
            (r"..\x", r"..\x"),
        ] {
            assert_eq!(
                String::from_utf16_lossy(&win32_link_target(&w(substitute))),
                target,
                "{substitute}"
            );
        }
        let long = "d".repeat(300);
        assert_eq!(
            win32_link_target(&w(&format!(r"\??\C:\{long}"))),
            w(&format!(r"C:\{long}"))
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_roundtrip_keeps_the_map_and_validates() -> Result<(), serde_json::Error> {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let mut m = map(&mut topo, &[(r"C:\Data", V1, "Data")]);
        let text = serde_json::to_string(&m)?;
        assert_eq!(serde_json::from_str::<ShadowMap>(&text)?, m);
        m.volumes[1].aliases.push(w(V3));
        let text = serde_json::to_string(&m)?;
        assert_eq!(serde_json::from_str::<ShadowMap>(&text)?, m);
        m.roots[0].volume = 99;
        let text = serde_json::to_string(&m)?;
        assert!(serde_json::from_str::<ShadowMap>(&text).is_err());
        Ok(())
    }

    /// Every level of the map refuses an unknown field and a missing one, `device`
    /// included.
    #[cfg(feature = "serde")]
    #[test]
    fn serde_is_strict_at_every_level() -> Result<(), serde_json::Error> {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let m = map_with_drives(&mut topo, &[(r"C:\Data", V1, "Data")], &[(r"C:\", V1, "")]);
        let value = serde_json::to_value(&m)?;
        assert_eq!(serde_json::from_value::<ShadowMap>(value.clone())?, m);
        for at in ["", "/roots/0", "/drives/0", "/volumes/0"] {
            let mut extra = value.clone();
            if let Some(object) = extra.pointer_mut(at).and_then(|v| v.as_object_mut()) {
                object.insert("unknown".into(), serde_json::Value::Bool(true));
            }
            assert!(serde_json::from_value::<ShadowMap>(extra).is_err(), "{at}");
        }
        let mut null_device = value.clone();
        null_device["volumes"][0]["device"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<ShadowMap>(null_device).is_err());

        let mut missing = value;
        if let Some(object) = missing
            .pointer_mut("/volumes/0")
            .and_then(|v| v.as_object_mut())
        {
            object.remove("device");
        }
        assert!(serde_json::from_value::<ShadowMap>(missing).is_err());
        Ok(())
    }

    #[test]
    fn roots_match_exactly_and_read_from_their_discovered_location() {
        let mut topo = FakeTopo::default();
        // The second root is an alias: its handle was at `Real\x` on another volume.
        let m = map(
            &mut topo,
            &[
                (r"C:\DATA", V1, "Data"),
                (r"D:\", V1, ""),
                (r"C:\Deep", V2, r"Real\x"),
            ],
        );
        let read = |p: &str| m.root(&w(p)).map(|p| String::from_utf16_lossy(&p));
        let device = |i| String::from_utf16_lossy(&dev(i));
        for (original, expected) in [
            (r"C:\DATA", format!("{}Data", device(0))),
            (r"c:\DATA\", format!("{}Data", device(0))),
            (r"D:\", device(0)),
            (r"C:\Deep", format!(r"{}Real\x", device(1))),
        ] {
            assert_eq!(read(original), Some(expected), "{original}");
        }
        for other in [r"C:\Data", r"C:\DATA\x", r"C:\", r"E:\", "C:/DATA", "DATA"] {
            assert_eq!(read(other), None, "{other}");
        }
    }

    #[test]
    fn captured_volumes_are_found_by_mount_target() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let m = map(&mut topo, &[(r"C:\Data", V1, "Data")]);
        let bare = V2.trim_end_matches('\\');
        for target in [V2, bare, &V2.to_ascii_uppercase()] {
            assert_eq!(m.mounted_volume(&w(target)), Some(&dev(1)[..]), "{target}");
        }
        // The volume of a root is a captured volume like any other.
        assert_eq!(m.mounted_volume(&w(V1)), Some(&dev(0)[..]));
        // A mount made under another name of a captured volume.
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V3);
        topo.alias(V3, V2);
        let aliased = map(&mut topo, &[(r"C:\Data", V1, "Data")]);
        assert_eq!(aliased.validate(), Ok(()));
        for target in [V2, V3, V3.trim_end_matches('\\')] {
            assert_eq!(
                aliased.mounted_volume(&w(target)),
                Some(&dev(1)[..]),
                "{target}"
            );
        }
        for other in [V3, &format!("{V2}x"), &format!(r"{V2}\"), r"C:\Data", ""] {
            assert_eq!(m.mounted_volume(&w(other)), None, "{other}");
        }
    }

    #[test]
    fn only_the_cloud_family_is_a_cloud_tag() {
        for variant in 0..=0xF {
            assert!(is_cloud_tag(CLOUD_BASE | variant << 12), "{variant:#x}");
        }
        // Links, then WCI, WCI_1, ProjFS, HSM, the old OneDrive tag, and none.
        for tag in [
            IO_REPARSE_TAG_MOUNT_POINT,
            IO_REPARSE_TAG_SYMLINK,
            0x8000_0018,
            0x9000_1018,
            0x9000_001C,
            0xC000_0004,
            0x8000_0021,
            0,
        ] {
            assert!(!is_cloud_tag(tag), "{tag:#x}");
        }
    }

    #[test]
    fn shadow_ancestors_pass_unless_they_redirect_or_are_partly_present() {
        const R: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        const D: u32 = FILE_ATTRIBUTE_DIRECTORY;
        const ROD: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        const PINNED: u32 = 0x0008_0000;
        /// `FILE_ATTRIBUTE_EA` on a handle.
        const EA: u32 = 0x0004_0000;
        const CLOUD: u32 = 0x9000_601A;
        for (attributes, tag, expected) in [
            (D, 0, Ancestor::Passable),
            (D | ROD, 0, Ancestor::Passable),
            (0x20, 0, Ancestor::Refused),
            (R | D, CLOUD, Ancestor::Passable),
            (R | D | PINNED, CLOUD, Ancestor::Passable),
            (R | D | EA, CLOUD, Ancestor::Passable),
            (R | D | ROD, CLOUD, Ancestor::PartlyPresent),
            (R | D | ROD | PINNED, CLOUD, Ancestor::PartlyPresent),
            (R | ROD, CLOUD, Ancestor::Refused),
            (R | D, IO_REPARSE_TAG_MOUNT_POINT, Ancestor::Refused),
            (R | D | ROD, IO_REPARSE_TAG_SYMLINK, Ancestor::Refused),
            (R | D, 0x9000_001C, Ancestor::Refused),
            (R | D, 0, Ancestor::Refused),
        ] {
            assert_eq!(
                classify_ancestor(attributes, tag),
                expected,
                "{attributes:#x} {tag:#x}"
            );
        }
    }
}
