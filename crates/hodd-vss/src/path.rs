//! Original-path parsing and translation into shadow device paths. Portable.
//!
//! Everything works on UTF-16 code units (`&[u16]`) so ill-formed names round-trip.
//!
//! This module is hodd's one Windows path grammar: the root grammar (`parse`), the lenient
//! walker split, drive and verbatim helpers (both directions, the DOS spelling of a
//! verbatim UNC path included), NT and volume-GUID names, the shadow device shape. It stays
//! in this crate rather than a separate path crate: hodd-source needs `ShadowMap` from here
//! in any case, so a split would not drop that dependency. The one other place that spells
//! a verbatim prefix is hodd-repo's write-through rename (`durable.rs`), which cannot depend
//! on this crate: it classifies the destination with std's prefix parser and only emits the
//! prefix, with no component grammar of its own. Source-root parsing refuses UNC.

use std::fmt;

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

/// The substitute name without its NT object-manager prefix, if it has one.
#[must_use]
pub fn strip_nt_prefix(name: &[u16]) -> Option<&[u16]> {
    name.strip_prefix(NT_PREFIX)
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

/// Whether a mount point's substitute name is a volume root in the NT namespace
/// (`\??\Volume{GUID}` with zero or one final separator), the target of a volume mount
/// folder rather than of a directory junction.
#[must_use]
pub fn is_nt_volume_root(name: &[u16]) -> bool {
    volume_name_len(name, NT_PREFIX).is_some_and(|end| match &name[end..] {
        [] => true,
        [c] => *c == BACKSLASH,
        _ => false,
    })
}

const GLOBALROOT_DEVICE: &str = r"GLOBALROOT\Device\";

/// The namespace every shadow device base ([`is_shadow_device`]) starts with; the device
/// name and one separator follow.
pub const SHADOW_DEVICE_NAMESPACE: &str = r"\\?\GLOBALROOT\Device\";

/// A component the shadow map may store or compare: non-empty, not `.` or `..`, and free
/// of separators, colons and NUL, so the component the mapper compares is the one the OS
/// opens.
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

/// The lenient split [`ShadowMap::resolve`] applies to walker paths: drive-absolute (or
/// verbatim drive-absolute), separator-split, components kept literal. Names the walker
/// enumerated may be anything NTFS stores (`aux.c`, `odd.`, a trailing space), since a
/// shadow read goes through `GLOBALROOT` and never through Win32 name parsing; only what
/// would change the component boundaries is refused. One trailing separator is accepted.
fn split_walker_path(p: &[u16]) -> Result<(u16, Vec<Vec<u16>>), PathError> {
    let rest = p.strip_prefix(VERBATIM_PREFIX).unwrap_or(p);
    if !is_drive_absolute(rest) {
        // The strict grammar names why.
        return parse(p).and(Err(PathError::Relative));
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
                    break;
                }
                return Err(PathError::EmptyComponent);
            }
            if part == [DOT] || part == [DOT, DOT] {
                return Err(PathError::DotComponent);
            }
            if part.contains(&0) {
                return Err(PathError::Nul);
            }
            if part.contains(&SLASH) {
                return Err(PathError::ForwardSlash);
            }
            if part.contains(&COLON) {
                return Err(PathError::Stream);
            }
            components.push(part.to_vec());
        }
    }
    Ok((drive, components))
}

/// The number of components below the drive root of a walker path as
/// [`ShadowMap::resolve`] splits it (`C:\` is 0), or `None` where it refuses the path.
#[must_use]
pub fn walker_depth(p: &[u16]) -> Option<usize> {
    split_walker_path(p)
        .ok()
        .map(|(_, components)| components.len())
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
// is why only configured paths are refused for them: walker paths reach the shadow map
// through `split_walker_path`, which keeps them.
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
    let stem_end = c.iter().position(|&ch| ch == DOT).unwrap_or(c.len());
    let stem = &c[..stem_end];
    let stem_trimmed = {
        let mut s = stem;
        while let Some((&SPACE, head)) = s.split_last() {
            s = head;
        }
        s
    };
    let reserved_plain = RESERVED.iter().any(|r| {
        let r: Vec<u16> = r.encode_utf16().collect();
        eq_ascii_ci(stem_trimmed, &r)
    });
    let reserved_numbered = stem_trimmed.len() == 4
        && (starts_with_ascii_ci(stem_trimmed, "COM") || starts_with_ascii_ci(stem_trimmed, "LPT"))
        && (u16::from(b'0')..=u16::from(b'9')).contains(&stem_trimmed[3]);
    reserved_plain || reserved_numbered
}

/// Why a subtree may not be read through the shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BlockReason {
    /// `MountPolicy::Block`.
    MountPolicy,
    /// The source root's own volume was skipped (`UnsupportedVolume::Skip`).
    VolumeSkipped,
    /// A mounted child volume is unsupported by VSS and was skipped.
    VolumeUnsupported,
    /// The mount point in the parent shadow did not match the live topology.
    MountChanged,
}

impl fmt::Display for BlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MountPolicy => "MountPolicy",
            Self::VolumeSkipped => "VolumeSkipped",
            Self::VolumeUnsupported => "VolumeUnsupported",
            Self::MountChanged => "MountChanged",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EdgeState {
    Crossable,
    Blocked(BlockReason),
}

/// The result of [`ShadowMap::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\...`. Valid only while the
    /// snapshot set lives: the device disappears when the set is completed or aborted.
    Shadow(Vec<u16>),
    /// The path is at or below a mount (or a skipped root) that must not be read: the
    /// caller must not descend, and must not fall back to the live path.
    Blocked {
        mount: Vec<u16>,
        reason: BlockReason,
    },
    /// Under no source root.
    Outside,
}

// On the wire (hodd's worker job): every field written and required, unknown fields
// refused, an `Option` as `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct RootEntry {
    drive: u16,
    original: Vec<Vec<u16>>,
    volume: usize,
    rel: Vec<Vec<u16>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct VolumeEntry {
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    name: Vec<u16>,
    /// Device path with one trailing `\`; `None` = not snapshotted.
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "serde::Deserialize::deserialize")
    )]
    device: Option<Vec<u16>>,
    skip_reason: BlockReason,
    mounts: Vec<MountEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct MountEdge {
    folder: Vec<Vec<u16>>,
    child: usize,
    state: EdgeState,
}

/// Maps original paths under the source roots to shadow device paths.
///
/// With the `serde` feature the map can be serialised and handed to another process.
/// Deserialisation runs [`ShadowMap::validate`] and refuses an inconsistent map, since
/// [`ShadowMap::resolve`] indexes its tables and would panic on one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "UncheckedShadowMap"))]
pub struct ShadowMap {
    roots: Vec<RootEntry>,
    volumes: Vec<VolumeEntry>,
}

/// The wire form of [`ShadowMap`] before validation.
#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedShadowMap {
    roots: Vec<RootEntry>,
    volumes: Vec<VolumeEntry>,
}

#[cfg(feature = "serde")]
impl TryFrom<UncheckedShadowMap> for ShadowMap {
    type Error = String;

    fn try_from(raw: UncheckedShadowMap) -> Result<Self, String> {
        let map = ShadowMap {
            roots: raw.roots,
            volumes: raw.volumes,
        };
        map.validate()?;
        Ok(map)
    }
}

/// A crossable mount edge to be verified in the parent shadow.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(windows, test))]
pub(crate) struct EdgeCheck {
    pub volume: usize,
    pub edge: usize,
    /// Parent device + folder, without a trailing separator.
    pub shadow_folder: Vec<u16>,
    /// Expected child volume name, `\\?\Volume{g}\`.
    pub child: Vec<u16>,
    /// The mount folder as the operator spells it (`C:\Data\m1`), reached from a source
    /// root; `None` when no root leads to it.
    pub operator: Option<Vec<u16>>,
}

#[cfg(any(windows, test))]
impl ShadowMap {
    /// Builds the map from a plan; `device(i)` gives the shadow device of planned volume `i`
    /// (with one trailing `\`), or `None` when it was not snapshotted.
    pub(crate) fn from_plan(
        plan: &crate::plan::Plan,
        mut device: impl FnMut(usize) -> Option<Vec<u16>>,
    ) -> Self {
        let volumes = plan
            .volumes
            .iter()
            .enumerate()
            .map(|(i, v)| VolumeEntry {
                name: v.name.clone(),
                device: if v.snapshot { device(i) } else { None },
                skip_reason: v.skip_reason.unwrap_or(BlockReason::VolumeSkipped),
                mounts: v
                    .edges
                    .iter()
                    .map(|e| MountEdge {
                        folder: e.folder.clone(),
                        child: e.child,
                        state: e.state,
                    })
                    .collect(),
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
        ShadowMap { roots, volumes }
    }

    pub(crate) fn crossable_edges(&self) -> Vec<EdgeCheck> {
        let operator = self.edge_spellings();
        let mut out = Vec::new();
        for (vi, v) in self.volumes.iter().enumerate() {
            let Some(device) = &v.device else { continue };
            for (ei, e) in v.mounts.iter().enumerate() {
                if e.state != EdgeState::Crossable {
                    continue;
                }
                let mut shadow_folder = device.clone();
                join_into(&mut shadow_folder, &e.folder);
                out.push(EdgeCheck {
                    volume: vi,
                    edge: ei,
                    shadow_folder,
                    child: self.volumes[e.child].name.clone(),
                    operator: operator.get(&(vi, ei)).cloned(),
                });
            }
        }
        out
    }

    /// The original-path spelling of every mount edge reachable from a source root, by
    /// (volume, edge) index. Follows the same root selection and folder-prefix walk as
    /// [`ShadowMap::resolve`], so a spelling is only ever credited to the root that reads it.
    fn edge_spellings(&self) -> std::collections::BTreeMap<(usize, usize), Vec<u16>> {
        struct Visit {
            volume: usize,
            /// Original components so far.
            original: Vec<Vec<u16>>,
            /// Their position within `volume`.
            rel: Vec<Vec<u16>>,
            drive: u16,
            depth: usize,
            /// Index of the originating root.
            root: usize,
        }
        let mut out = std::collections::BTreeMap::new();
        let mut stack: Vec<Visit> = self
            .roots
            .iter()
            .enumerate()
            .map(|(i, r)| Visit {
                volume: r.volume,
                original: r.original.clone(),
                rel: r.rel.clone(),
                drive: r.drive,
                depth: 0,
                root: i,
            })
            .collect();
        while let Some(Visit {
            volume: vol,
            original,
            rel,
            drive,
            depth,
            root,
        }) = stack.pop()
        {
            // Mounts form a tree; the bound only guards against a malformed map.
            if depth > self.volumes.len() {
                continue;
            }
            for (ei, e) in self.volumes[vol].mounts.iter().enumerate() {
                // Only edges strictly below `rel`: `resolve` fails a root with an edge at or
                // above its `rel` rather than crossing it.
                if e.folder.len() <= rel.len() || !e.folder.starts_with(&rel) {
                    continue;
                }
                let mut comps = original.clone();
                comps.extend_from_slice(&e.folder[rel.len()..]);
                // A spelling that `resolve` reads through another root is that root's to
                // reach, not this one's.
                if self.select_root(drive, &comps) != Some(root) {
                    continue;
                }
                let mut spelling = vec![drive, COLON, BACKSLASH];
                join_into(&mut spelling, &comps);
                _ = out.entry((vol, ei)).or_insert(spelling);
                stack.push(Visit {
                    volume: e.child,
                    original: comps,
                    rel: Vec::new(),
                    drive,
                    depth: depth + 1,
                    root,
                });
            }
        }
        out
    }

    pub(crate) fn block_edge(&mut self, volume: usize, edge: usize, reason: BlockReason) {
        self.volumes[volume].mounts[edge].state = EdgeState::Blocked(reason);
    }
}

impl ShadowMap {
    /// Checks the internal consistency a map built by this crate always has: every volume
    /// index in range, drive letters upper-case ASCII, devices ending in one `\`, mount
    /// folders non-empty and, per volume, prefix-free (no folder equal to or an ancestor of
    /// another, so [`ShadowMap::resolve`] has at most one edge to take per hop). Deserialisation
    /// runs it.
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
        }
        for (i, v) in self.volumes.iter().enumerate() {
            if let Some(d) = &v.device
                && !is_shadow_device(d)
            {
                return Err(format!(
                    "volume {i}: device must be a GLOBALROOT device with one trailing `\\`"
                ));
            }
            for (j, e) in v.mounts.iter().enumerate() {
                if e.child >= n {
                    return Err(format!("volume {i} mount {j}: child index out of range"));
                }
                if e.folder.is_empty() || !e.folder.iter().all(|c| is_map_component(c)) {
                    return Err(format!("volume {i} mount {j}: empty or invalid folder"));
                }
                if let Some(k) = v.mounts[..j].iter().position(|o| {
                    o.folder.starts_with(&e.folder) || e.folder.starts_with(&o.folder)
                }) {
                    return Err(format!(
                        "volume {i} mounts {k} and {j}: overlapping folders"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Every registered root as the caller spelled it ([`ParsedPath::original`]), skipped
    /// ones included, in the order the snapshot set was asked for them. A holder of the
    /// map compares these with its own roots: [`ShadowMap::resolve`] picks the longest
    /// registered root, so a map built for another root list would read a root through
    /// a different volume instead of answering `Outside`.
    pub fn root_originals(&self) -> Vec<Vec<u16>> {
        self.roots
            .iter()
            .map(|r| spell_original(r.drive, &r.original))
            .collect()
    }

    /// The index of the root [`ShadowMap::resolve`] reads `comps` (on `drive`) through: the
    /// longest matching `original`, the last one on a tie.
    fn select_root(&self, drive: u16, comps: &[Vec<u16>]) -> Option<usize> {
        self.roots
            .iter()
            .enumerate()
            .filter(|(_, r)| r.drive == drive && comps.starts_with(&r.original))
            .max_by_key(|(_, r)| r.original.len())
            .map(|(i, _)| i)
    }

    /// Resolves an original path (spelled as the caller registered the root, plus names the
    /// walker enumerated) into its shadow path.
    ///
    /// Mount folders match exactly, with no file-id fallback, and that is deliberate. While the
    /// namespace does not change, both sides are stored on-disk names. `root.rel` and every
    /// mount folder come from `GetFinalPathNameByHandleW` on a handle, and the suffix is names
    /// the walker enumerated. So there is no stable spelling difference to match around. They
    /// diverge only when an ancestor is renamed between planning and the snapshot. The mount
    /// then misses and the walker records it as a link with a warning. Repairing that is a
    /// re-spelling from the shadow (or rediscovery), not a looser match.
    ///
    /// `original` is split leniently (`split_walker_path`): enumerated names that the root
    /// grammar refuses (`aux.c`, `odd.`) are compared as they are, so a mount below one is
    /// still crossed.
    pub fn resolve(&self, original: &[u16]) -> Result<Resolution, PathError> {
        let (drive, comps) = split_walker_path(original)?;
        let comps = &comps[..];
        // Longest matching root: drive letter ASCII-folded (the split upper-cases it), other
        // components exact.
        let Some(root) = self.select_root(drive, comps) else {
            return Ok(Resolution::Outside);
        };
        let root = &self.roots[root];
        let suffix = &comps[root.original.len()..];
        let spelling = |consumed_suffix: usize| {
            let mut out = vec![root.drive, COLON, BACKSLASH];
            let mut all = root.original.clone();
            all.extend_from_slice(&suffix[..consumed_suffix.min(suffix.len())]);
            join_into(&mut out, &all);
            out
        };
        let mut vol = root.volume;
        if self.volumes[vol].device.is_none() {
            return Ok(Resolution::Blocked {
                mount: spelling(0),
                reason: self.volumes[vol].skip_reason,
            });
        }
        // `root.rel` is the handle-derived location of the root on its own volume, so the
        // path to it cannot end at or pass through a mount folder of that volume: the handle
        // would have been on the child. An edge there (planned by another scope sharing the
        // volume's edge table, whatever its state) means the namespace changed after
        // discovery, and crossing it would read another volume in place of the discovered
        // directory. Discovery refuses a root that is a mount folder, so failing the root and
        // every path that selects it is the same outcome, not a link entry. This
        // detects only mount edges present in the plan.
        if self.volumes[vol]
            .mounts
            .iter()
            .any(|e| root.rel.starts_with(&e.folder))
        {
            return Ok(Resolution::Blocked {
                mount: spelling(0),
                reason: BlockReason::MountChanged,
            });
        }
        let mut rem: Vec<Vec<u16>> = root.rel.clone();
        rem.extend_from_slice(suffix);
        // Number of components of `rem` that belong to the root's rel (not to the suffix).
        let rel_len = root.rel.len();
        let mut consumed = 0usize; // components of the original rem consumed by crossings
        loop {
            let v = &self.volumes[vol];
            // A volume's folders are prefix-free (planning and `validate` reject overlap), so
            // at most one edge matches. From the same root, a stateless lookup therefore takes
            // the edge the walk crossed; there is no longest-key choice to get wrong.
            let hit = v
                .mounts
                .iter()
                .find(|e| !e.folder.is_empty() && rem[consumed..].starts_with(&e.folder));
            let Some(edge) = hit else { break };
            consumed += edge.folder.len();
            let mount = spelling(consumed.saturating_sub(rel_len));
            match edge.state {
                EdgeState::Blocked(reason) => return Ok(Resolution::Blocked { mount, reason }),
                EdgeState::Crossable => {
                    vol = edge.child;
                    if self.volumes[vol].device.is_none() {
                        return Ok(Resolution::Blocked {
                            mount,
                            reason: self.volumes[vol].skip_reason,
                        });
                    }
                }
            }
        }
        // Every volume reached above was checked for a device; this arm cannot be taken.
        let Some(mut out) = self.volumes[vol].device.clone() else {
            return Ok(Resolution::Blocked {
                mount: spelling(consumed.saturating_sub(rel_len)),
                reason: self.volumes[vol].skip_reason,
            });
        };
        join_into(&mut out, &rem[consumed..]);
        Ok(Resolution::Shadow(out))
    }
}

#[cfg(windows)]
pub use self::win_path::ResolvedPath;

#[cfg(windows)]
mod win_path {
    use super::{BlockReason, PathError, Resolution, ShadowMap};
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    /// [`Resolution`] with `PathBuf`s.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ResolvedPath {
        /// Valid only while the snapshot set lives.
        Shadow(PathBuf),
        Blocked {
            mount: PathBuf,
            reason: BlockReason,
        },
        Outside,
    }

    fn to_path(w: &[u16]) -> PathBuf {
        PathBuf::from(OsString::from_wide(w))
    }

    impl ShadowMap {
        pub fn resolve_path(&self, p: &Path) -> Result<ResolvedPath, PathError> {
            let wide: Vec<u16> = p.as_os_str().encode_wide().collect();
            Ok(match self.resolve(&wide)? {
                Resolution::Shadow(s) => ResolvedPath::Shadow(to_path(&s)),
                Resolution::Blocked { mount, reason } => ResolvedPath::Blocked {
                    mount: to_path(&mount),
                    reason,
                },
                Resolution::Outside => ResolvedPath::Outside,
            })
        }
    }
}

/// The mount-point reparse tag used by Windows.
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// The symbolic-link reparse tag used by Windows.
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::System::SystemServices as ss;
    assert!(IO_REPARSE_TAG_MOUNT_POINT == ss::IO_REPARSE_TAG_MOUNT_POINT);
    assert!(IO_REPARSE_TAG_SYMLINK == ss::IO_REPARSE_TAG_SYMLINK);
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

/// `\\?\Volume{g}\` → `\??\Volume{g}\`, the substitute-name spelling of a mount point.
#[cfg(any(windows, test))]
pub(crate) fn nt_volume_name(win32: &[u16]) -> Vec<u16> {
    match win32.strip_prefix(VERBATIM_PREFIX) {
        Some(rest) => [NT_PREFIX, rest].concat(),
        None => win32.to_vec(),
    }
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

/// Extracts the normalized mount folder from a no-follow handle's final path.
#[cfg(any(windows, test))]
pub(crate) fn mount_folder_components(volume: &[u16], path: &[u16]) -> Option<Vec<Vec<u16>>> {
    let (parent, rel) = split_volume_path(path)?;
    (wide_eq_ascii_ci(&parent, volume) && !rel.is_empty()).then_some(rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{FakeTopo, plan_for};
    use crate::{MountPolicy, UnsupportedVolume};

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

    #[cfg(feature = "serde")]
    #[test]
    fn block_reason_display_matches_serde() -> Result<(), serde_json::Error> {
        for reason in [
            BlockReason::MountPolicy,
            BlockReason::VolumeSkipped,
            BlockReason::VolumeUnsupported,
            BlockReason::MountChanged,
        ] {
            assert_eq!(serde_json::to_value(reason)?, reason.to_string());
        }
        Ok(())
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

    #[test]
    fn reparse_buffer_parsing() {
        let name = w(r"\??\Volume{abc}\");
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
        for c in &name {
            buf.extend_from_slice(&c.to_le_bytes());
        }
        buf.extend_from_slice(&[0, 0]);
        let link = parse_reparse_link(&buf).expect("mount point link parses");
        assert_eq!(link.substitute_name, name);
        assert!(link.print_name.is_empty());
        assert_eq!(link.symlink_flags, None);
        assert_eq!(parse_reparse_link(&buf[..20]), None);

        // The physical buffer still contains both names, beyond the declared payload.
        buf[4..6].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(parse_reparse_link(&buf), None);
        assert_eq!(
            nt_volume_name(&w(r"\\?\Volume{abc}\")),
            w(r"\??\Volume{abc}\")
        );
    }

    const V1: &str = r"\\?\Volume{11111111-0000-0000-0000-000000000000}\";
    const V2: &str = r"\\?\Volume{22222222-0000-0000-0000-000000000000}\";
    const V3: &str = r"\\?\Volume{33333333-0000-0000-0000-000000000000}\";

    fn dev(i: usize) -> Option<Vec<u16>> {
        Some(w(&format!(
            r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy{}\",
            i + 1
        )))
    }

    fn shadow(s: &str) -> Resolution {
        Resolution::Shadow(w(s))
    }

    fn map(
        topo: &mut FakeTopo,
        roots: &[(&str, &str, &str)],
        mounts: MountPolicy,
        unsupported: UnsupportedVolume,
    ) -> ShadowMap {
        let plan = plan_for(topo, roots, mounts, unsupported).expect("plan");
        ShadowMap::from_plan(&plan, dev)
    }

    fn res(m: &ShadowMap, p: &str) -> Resolution {
        m.resolve(&w(p)).expect("path resolves")
    }

    #[test]
    fn built_maps_validate_and_broken_ones_do_not() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        assert_eq!(m.validate(), Ok(()));
        assert_eq!(ShadowMap::default().validate(), Ok(()));
        let mut bad = m.clone();
        bad.roots[0].volume = 99;
        assert!(bad.validate().is_err());
        let mut bad = m.clone();
        bad.volumes[0].mounts[0].child = 99;
        assert!(bad.validate().is_err());
        let mut bad = m.clone();
        bad.volumes[0].device = Some(w(r"\\?\GLOBALROOT\Device\X"));
        assert!(bad.validate().is_err());
        let mut bad = m.clone();
        bad.roots[0].drive = u16::from(b'c');
        assert!(bad.validate().is_err());
        // Overlapping folders on one volume: a duplicate, then a descendant.
        let mut bad = m.clone();
        let dup = bad.volumes[0].mounts[0].clone();
        bad.volumes[0].mounts.push(dup);
        assert!(bad.validate().is_err());
        let mut bad = m.clone();
        let mut inner = bad.volumes[0].mounts[0].clone();
        inner.folder.push(w("J"));
        bad.volumes[0].mounts.insert(0, inner);
        assert!(bad.validate().is_err());
        // A sibling that merely shares a string prefix is fine.
        let mut ok = m;
        let mut sib = ok.volumes[0].mounts[0].clone();
        sib.folder = vec![w("Data"), w("m10")];
        ok.volumes[0].mounts.push(sib);
        assert_eq!(ok.validate(), Ok(()));
        // Devices outside the GLOBALROOT device namespace, or with a second level.
        for device in [
            r"shadow1\",
            r"\\?\GLOBALROOT\Device\",
            r"\\?\GLOBALROOT\Device\X\Y\",
            r"\\?\GLOBALROOT\X\",
            r"\\?\C:\X\",
        ] {
            let mut bad = ok.clone();
            bad.volumes[0].device = Some(w(device));
            assert!(bad.validate().is_err(), "{device}");
        }
        // Components that would split or escape differently when opened.
        for component in ["a:b", r"a\b", "..", "a/b"] {
            let mut bad = ok.clone();
            bad.roots[0].rel.push(w(component));
            assert!(bad.validate().is_err(), "{component}");
            let mut bad = ok.clone();
            bad.volumes[0].mounts[0].folder.push(w(component));
            assert!(bad.validate().is_err(), "{component}");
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
        assert_eq!(strip_nt_prefix(&w(r"\??\C:\x")), Some(&w(r"C:\x")[..]));
    }

    /// A mount below a directory name the root grammar refuses is still crossed: walker
    /// names are compared, never handed to Win32 name parsing.
    #[test]
    fn resolve_crosses_mounts_below_names_the_root_grammar_refuses() {
        for name in ["odd.", "aux.c", "trail ", "COM1.log"] {
            let mut topo = FakeTopo::default();
            topo.mount(V1, &format!(r"Data\{name}\m1\"), V2);
            let m = map(
                &mut topo,
                &[(r"C:\Data", V1, "Data")],
                MountPolicy::Include,
                UnsupportedVolume::Fail,
            );
            let device = dev(1)
                .map(|d| String::from_utf16_lossy(&d))
                .unwrap_or_default();
            assert_eq!(
                res(&m, &format!(r"C:\Data\{name}\m1\x")),
                shadow(&format!("{device}x")),
                "{name}"
            );
        }
        for bad in [r"C:\Data\..\x", r"C:\Data\a:b", r"C:\Data\\x", "Data"] {
            assert!(ShadowMap::default().resolve(&w(bad)).is_err(), "{bad}");
        }
        assert_eq!(walker_depth(&w(r"C:\Data\odd.\")), Some(2));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_roundtrip_keeps_resolution() -> Result<(), serde_json::Error> {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Block,
            UnsupportedVolume::Fail,
        );
        let text = serde_json::to_string(&m)?;
        let back: ShadowMap = serde_json::from_str(&text)?;
        assert_eq!(back, m);
        assert_eq!(back.validate(), Ok(()));
        for p in [r"C:\Data\a", r"C:\Data\m1\x", r"D:\x"] {
            assert_eq!(res(&back, p), res(&m, p), "{p}");
        }
        let mut bad = m;
        bad.roots[0].volume = 99;
        let text = serde_json::to_string(&bad)?;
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
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Block,
            UnsupportedVolume::Fail,
        );
        let value = serde_json::to_value(&m)?;
        assert_eq!(serde_json::from_value::<ShadowMap>(value.clone())?, m);
        for at in ["", "/roots/0", "/volumes/0", "/volumes/0/mounts/0"] {
            let mut extra = value.clone();
            if let Some(object) = extra.pointer_mut(at).and_then(|v| v.as_object_mut()) {
                object.insert("unknown".into(), serde_json::Value::Bool(true));
            }
            assert!(serde_json::from_value::<ShadowMap>(extra).is_err(), "{at}");
        }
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
    fn resolve_basic_longest_match_and_folding() {
        let mut topo = FakeTopo::default();
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, r"Data"), (r"C:\Data\Deep", V2, r"")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        assert_eq!(
            res(&m, r"C:\Data"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\Data")
        );
        assert_eq!(
            res(&m, r"c:\Data\a\b.txt"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\Data\a\b.txt")
        );
        assert_eq!(
            res(&m, r"C:\Data\Deep\x"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\x")
        );
        assert_eq!(
            res(&m, r"C:\Data\Deep\"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\")
        );
        // exact non-drive components
        assert_eq!(res(&m, r"C:\data\x"), Resolution::Outside);
        assert_eq!(res(&m, r"C:\DataX"), Resolution::Outside);
        assert_eq!(res(&m, r"D:\Data"), Resolution::Outside);
        assert_eq!(m.resolve(&w("C:/Data")), Err(PathError::ForwardSlash));
    }

    #[test]
    fn normalized_mount_preserves_scope_and_case_sensitive_siblings() {
        // The topology spelling was DATA\MOUNT. The no-follow handle reports Data\Mount.
        let final_path = w(&format!(r"{V1}Data\Mount"));
        let folder = mount_folder_components(&w(V1), &final_path).expect("a mount folder");
        assert_eq!(folder, vec![w("Data"), w("Mount")]);
        assert_eq!(mount_folder_components(&w(V2), &final_path), None);
        assert_eq!(mount_folder_components(&w(V1), &w(V1)), None);

        let mut folder_path = Vec::new();
        join_into(&mut folder_path, &folder);
        folder_path.push(BACKSLASH);
        let mut topo = FakeTopo::default();
        topo.mount(
            V1,
            &String::from_utf16(&folder_path).expect("valid UTF-16"),
            V2,
        );
        let m = map(
            &mut topo,
            &[(r"C:\DATA", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        assert_eq!(
            m.crossable_edges()[0].operator.as_deref(),
            Some(w(r"C:\DATA\Mount").as_slice())
        );
        assert_eq!(
            res(&m, r"C:\DATA\Mount\x"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\x")
        );
        assert_eq!(
            res(&m, r"C:\DATA\mount\x"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\Data\mount\x")
        );
    }

    #[test]
    fn resolve_mounts_two_hop_and_block() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        topo.mount(V2, r"inner\m2\", V3);
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        assert_eq!(
            res(&m, r"C:\Data\m1"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\")
        );
        assert_eq!(
            res(&m, r"C:\Data\m1\f"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\f")
        );
        assert_eq!(
            res(&m, r"C:\Data\m1\inner\m2\z"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3\z")
        );

        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Block,
            UnsupportedVolume::Fail,
        );
        assert_eq!(
            res(&m, r"C:\Data\m1\f"),
            Resolution::Blocked {
                mount: w(r"C:\Data\m1"),
                reason: BlockReason::MountPolicy
            }
        );
        assert_eq!(
            res(&m, r"C:\Data\m"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\Data\m")
        );
    }

    #[test]
    fn resolve_mount_changed_and_skipped() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        topo.unsupported(V3);
        let mut m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data"), (r"E:\", V3, "")],
            MountPolicy::Include,
            UnsupportedVolume::Skip,
        );
        let edges = m.crossable_edges();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0].shadow_folder,
            w(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\Data\m1")
        );
        assert_eq!(edges[0].child, w(V2));
        assert_eq!(edges[0].operator, Some(w(r"C:\Data\m1")));
        m.block_edge(edges[0].volume, edges[0].edge, BlockReason::MountChanged);
        assert_eq!(
            res(&m, r"C:\Data\m1"),
            Resolution::Blocked {
                mount: w(r"C:\Data\m1"),
                reason: BlockReason::MountChanged
            }
        );
        assert_eq!(
            res(&m, r"E:\x"),
            Resolution::Blocked {
                mount: w(r"E:\"),
                reason: BlockReason::VolumeSkipped
            }
        );
    }

    #[test]
    fn root_at_or_under_a_shared_edge_fails_instead_of_crossing() {
        // Another scope planned `Data\m1 -> V2` on C; these roots were discovered on C at
        // or under that folder, so the folder became a mount after discovery.
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let mut m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        let comps = |s: &str| s.split('\\').map(w).collect::<Vec<_>>();
        for (orig, rel) in [(r"X\M", r"Data\m1"), (r"Y", r"Data\m1\deep")] {
            m.roots.push(RootEntry {
                drive: u16::from(b'C'),
                original: comps(orig),
                volume: 0,
                rel: comps(rel),
            });
        }
        assert_eq!(m.validate(), Ok(()));
        let blocked = |mount: &str| Resolution::Blocked {
            mount: w(mount),
            reason: BlockReason::MountChanged,
        };
        assert_eq!(res(&m, r"C:\X\M"), blocked(r"C:\X\M"));
        assert_eq!(res(&m, r"C:\X\M\child"), blocked(r"C:\X\M"));
        assert_eq!(res(&m, r"C:\Y\f"), blocked(r"C:\Y"));
        // The same holds for a blocked edge, whatever its own reason.
        let mut b = m.clone();
        b.block_edge(0, 0, BlockReason::MountPolicy);
        assert_eq!(res(&b, r"C:\Y"), blocked(r"C:\Y"));
        // The root that legitimately reaches the edge still crosses it, and only it spells it.
        assert_eq!(
            res(&m, r"C:\Data\m1\f"),
            shadow(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy2\f")
        );
        assert_eq!(m.crossable_edges()[0].operator, Some(w(r"C:\Data\m1")));
    }

    #[test]
    fn edge_spelling_belongs_to_the_longest_root() {
        // `C:\Data\m1` overlaps `C:\Data` and owns the spelling; its own `rel` is the edge,
        // so it resolves to an error and no root spells the edge.
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        let mut m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        );
        m.roots.push(RootEntry {
            drive: u16::from(b'C'),
            original: vec![w("Data"), w("m1")],
            volume: 0,
            rel: vec![w("Data"), w("m1")],
        });
        assert_eq!(
            res(&m, r"C:\Data\m1"),
            Resolution::Blocked {
                mount: w(r"C:\Data\m1"),
                reason: BlockReason::MountChanged,
            }
        );
        assert_eq!(m.crossable_edges()[0].operator, None);
    }

    #[test]
    fn resolve_unsupported_child_blocked() {
        let mut topo = FakeTopo::default();
        topo.mount(V1, r"Data\m1\", V2);
        topo.unsupported(V2);
        let m = map(
            &mut topo,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Skip,
        );
        assert_eq!(
            res(&m, r"C:\Data\m1\q"),
            Resolution::Blocked {
                mount: w(r"C:\Data\m1"),
                reason: BlockReason::VolumeUnsupported
            }
        );
    }
}
