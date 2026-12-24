#[cfg(not(windows))]
use std::os::unix::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt::{self, Debug, Write},
    num::ParseIntError,
    path::Path,
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::blob::{DataId, tree::TreeId};

/// Deserializes `null` as the type's default, like an absent field with `#[serde(default)]`.
fn deserialize_default_from_null<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(<Option<T> as Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

/// [`NodeErrorKind`] describes the errors that can be returned by an action utilizing a node in Backends
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum NodeErrorKind {
    /// Unexpected EOF while parsing filename: `{file_name}`
    UnexpectedEOF {
        /// The filename
        file_name: String,
    },
    /// Invalid unicode while parsing filename: `{file_name}`
    InvalidUnicode {
        /// The filename
        file_name: String,
    },
    /// Unrecognized Escape while parsing filename: `{file_name}`
    UnrecognizedEscape {
        /// The filename
        file_name: String,
    },
    /// Parsing hex escape failed for `{hex}` in filename: `{file_name}` : `{source}`
    ParsingHexFailed {
        /// The filename
        file_name: String,
        /// The hex string
        hex: String,
        /// The error that occurred
        source: ParseIntError,
    },
    /// Parsing unicode escape failed in filename: `{file_name}` : `{source}`
    ParsingUnicodeFailed {
        /// The filename
        file_name: String,
        /// The error that occurred
        source: ParseIntError,
    },
}

pub(crate) type NodeResult<T> = Result<T, NodeErrorKind>;

#[derive(Default, Serialize, Deserialize, Clone, Debug)]
/// A node within the tree hierarchy
pub struct Node {
    /// Name of the node: filename or dirname.
    ///
    /// # Warning
    ///
    /// * This contains an escaped variant of the name in order to handle non-unicode filenames.
    /// * Don't access this field directly, use the [`Node::name()`] method instead!
    #[serde(deserialize_with = "deserialize_node_name")]
    pub name: String,
    #[serde(flatten)]
    /// Information about node type
    pub node_type: NodeType,
    #[serde(flatten)]
    /// Node Metadata
    pub meta: Metadata,
    #[serde(
        default,
        deserialize_with = "deserialize_default_from_null",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    /// restic's `generic_attributes`: OS-specific attributes (e.g. `windows.security_descriptor`).
    ///
    /// # Note
    ///
    /// The values are kept as the raw JSON written by the creator, so they round-trip
    /// unchanged through commands that deserialize and re-serialize trees. `null` and
    /// absent both mean empty. rustic does not interpret them. Placed where restic
    /// writes it (after `extended_attributes`, before `content`).
    pub generic_attributes: BTreeMap<String, Box<RawValue>>,
    #[serde(default, deserialize_with = "deserialize_default_from_null")]
    /// Contents of the Node
    ///
    /// # Note
    ///
    /// This should be only set for regular files.
    pub content: Option<Vec<DataId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Subtree of the Node.
    ///
    /// # Note
    ///
    /// This should be only set for directories. (TODO: Check if this is correct)
    pub subtree: Option<TreeId>,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Node {}

impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Node {
    /// Field order, as a derive would; `generic_attributes` compares as
    /// `(key, raw JSON text)` pairs since [`RawValue`] is neither `Eq` nor `Ord`.
    fn cmp(&self, other: &Self) -> Ordering {
        fn raw(n: &Node) -> impl Iterator<Item = (&String, &str)> {
            n.generic_attributes.iter().map(|(k, v)| (k, v.get()))
        }
        self.name
            .cmp(&other.name)
            .then_with(|| self.node_type.cmp(&other.node_type))
            .then_with(|| self.meta.cmp(&other.meta))
            .then_with(|| raw(self).cmp(raw(other)))
            .then_with(|| self.content.cmp(&other.content))
            .then_with(|| self.subtree.cmp(&other.subtree))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "type", rename_all = "lowercase")]
/// Types a [`Node`] can have with type-specific additional information
#[derive(Default)]
pub enum NodeType {
    /// Node is a regular file
    #[default]
    File,
    /// Node is a directory
    Dir,
    /// Node is a symlink
    Symlink {
        /// The target of the symlink
        ///
        /// # Warning
        ///
        /// * This contains the target only if it is a valid unicode target.
        /// * Don't access this field directly, use the [`NodeType::to_link()`] method instead!
        linktarget: String,
        #[serde(with = "crate::repofile::optional_base64")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The raw link target saved as bytes.
        ///
        /// This is only filled (and mandatory) if the link target is non-unicode.
        linktarget_raw: Option<Vec<u8>>,
    },
    /// Node is a block device file
    Dev {
        #[serde(default)]
        /// Device id
        device: u64,
    },
    /// Node is a char device file
    Chardev {
        #[serde(default)]
        /// Device id
        device: u64,
    },
    /// Node is a fifo
    Fifo,
    /// Node is a socket
    Socket,
}

impl fmt::Display for NodeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File => f.write_str("file"),
            Self::Dir => f.write_str("dir"),
            Self::Symlink { linktarget, .. } => write!(f, "symlink:{linktarget}"),
            Self::Dev { device } => write!(f, "dev:{device}"),
            Self::Chardev { device } => write!(f, "chardev:{device}"),
            Self::Fifo => f.write_str("fifo"),
            Self::Socket => f.write_str("socket"),
        }
    }
}

impl NodeType {
    #[cfg(not(windows))]
    /// Get a [`NodeType`] from a linktarget path
    #[must_use]
    pub fn from_link(target: &Path) -> Self {
        let (linktarget, linktarget_raw) = target.to_str().map_or_else(
            || {
                (
                    target.as_os_str().to_string_lossy().to_string(),
                    Some(target.as_os_str().as_bytes().to_vec()),
                )
            },
            |t| (t.to_string(), None),
        );
        Self::Symlink {
            linktarget,
            linktarget_raw,
        }
    }

    /// Get a [`NodeType`] from a linktarget path.
    #[cfg(windows)]
    #[must_use]
    pub fn from_link(target: &Path) -> Self {
        let raw = windows_path_bytes(target.as_os_str().encode_wide());
        match String::from_utf8(raw) {
            Ok(linktarget) => Self::Symlink {
                linktarget,
                linktarget_raw: None,
            },
            Err(err) => {
                let raw = err.into_bytes();
                Self::Symlink {
                    linktarget: String::from_utf8_lossy(&raw).into_owned(),
                    linktarget_raw: Some(raw),
                }
            }
        }
    }

    /// The link path of a [`NodeType::Symlink`], or `None` for any other node type.
    #[cfg(not(windows))]
    #[must_use]
    pub fn to_link(&self) -> Option<&Path> {
        match self {
            Self::Symlink {
                linktarget,
                linktarget_raw,
            } => Some(linktarget_raw.as_ref().map_or_else(
                || Path::new(linktarget),
                |t| Path::new(OsStr::from_bytes(t)),
            )),
            _ => None,
        }
    }

    /// The link path of a [`NodeType::Symlink`], or `None` for any other node type.
    #[cfg(windows)]
    #[must_use]
    pub fn to_link(&self) -> Option<Cow<'_, Path>> {
        match self {
            Self::Symlink {
                linktarget,
                linktarget_raw,
            } => Some(
                linktarget_raw
                    .as_deref()
                    .and_then(windows_path_from_bytes)
                    .map_or_else(
                        || Cow::Borrowed(Path::new(linktarget)),
                        |path| Cow::Owned(path.into()),
                    ),
            ),
            _ => None,
        }
    }
}

/// Metadata of a [`Node`]
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Metadata {
    /// Unix file mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Unix mtime (last modification time)
    #[serde(default, with = "crate::repofile::optional_timestamp")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
    /// Unix atime (last access time)
    #[serde(default, with = "crate::repofile::optional_timestamp")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atime: Option<Timestamp>,
    /// Unix ctime (last status change time)
    #[serde(default, with = "crate::repofile::optional_timestamp")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctime: Option<Timestamp>,
    /// Unix uid (user id)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Unix gid (group id)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Unix user name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Unix group name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Unix inode number
    #[serde(default, skip_serializing_if = "is_default")]
    pub inode: u64,
    /// Unix device id
    #[serde(default, skip_serializing_if = "is_default")]
    pub device_id: u64,
    /// Size of the node
    #[serde(default, skip_serializing_if = "is_default")]
    pub size: u64,
    /// Number of hardlinks to this node
    #[serde(default, skip_serializing_if = "is_default")]
    pub links: u64,
    /// Extended attributes of the node
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extended_attributes: Vec<ExtendedAttribute>,
}

pub(crate) fn is_default<T: Default + PartialEq>(t: &T) -> bool {
    t == &T::default()
}

/// Extended attribute of a [`Node`]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
pub struct ExtendedAttribute {
    /// Name of the extended attribute
    pub name: String,
    /// Value of the extended attribute
    #[serde(with = "crate::repofile::optional_base64")]
    pub value: Option<Vec<u8>>,
}

impl Node {
    /// Create a new [`Node`] with the given name, type and metadata
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the node
    /// * `node_type` - Type of the node
    /// * `meta` - Metadata of the node
    ///
    /// # Returns
    ///
    /// The created [`Node`]
    #[must_use]
    pub fn new_node(name: &OsStr, node_type: NodeType, meta: Metadata) -> Self {
        Self {
            name: escape_filename(name),
            node_type,
            content: None,
            subtree: None,
            meta,
            generic_attributes: BTreeMap::new(),
        }
    }
    #[must_use]
    /// Evaluates if this node is a directory
    pub const fn is_dir(&self) -> bool {
        matches!(self.node_type, NodeType::Dir)
    }

    #[must_use]
    /// Evaluates if this node is a symlink
    pub const fn is_symlink(&self) -> bool {
        matches!(self.node_type, NodeType::Symlink { .. })
    }

    #[must_use]
    /// Evaluates if this node is a regular file
    pub const fn is_file(&self) -> bool {
        matches!(self.node_type, NodeType::File)
    }

    #[must_use]
    /// Get the node name as `OsStr`, undoing name escaping.
    ///
    /// Repository reads reject names that cannot be decoded. If a caller
    /// assigns a malformed name directly, decoding returns the stored spelling.
    pub fn name(&self) -> Cow<'_, OsStr> {
        match self.name_bytes() {
            Cow::Borrowed(_) => Cow::Borrowed(OsStr::new(&self.name)),
            #[cfg(not(windows))]
            Cow::Owned(bytes) => Cow::Owned(OsStr::from_bytes(&bytes).to_os_string()),
            #[cfg(windows)]
            Cow::Owned(bytes) => windows_path_from_bytes(&bytes)
                .map_or_else(|| Cow::Borrowed(OsStr::new(&self.name)), Cow::Owned),
        }
    }

    /// Decoded name bytes, the key used by restic to order a tree.
    pub(crate) fn name_bytes(&self) -> Cow<'_, [u8]> {
        unescape_filename_bytes(&self.name).unwrap_or(Cow::Borrowed(self.name.as_bytes()))
    }
}

fn deserialize_node_name<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    let decoded = unescape_filename_bytes(&name).map_err(serde::de::Error::custom)?;
    // No directory can hold such an entry. Other names one host allows and another
    // does not (a backslash, a drive prefix) are legal in a tree: they are only
    // compared here, never joined to a path.
    if matches!(&*decoded, b"" | b"." | b"..") || decoded.iter().any(|b| matches!(b, b'/' | 0)) {
        return Err(serde::de::Error::custom(format_args!(
            "Node name {name:?} cannot name a directory entry"
        )));
    }
    #[cfg(windows)]
    if let Cow::Owned(bytes) = decoded
        && windows_wide_from_bytes(&bytes).is_none()
    {
        return Err(serde::de::Error::custom(format_args!(
            "Invalid Windows WTF-8 in node name {name:?}"
        )));
    }
    #[cfg(not(windows))]
    drop(decoded);
    Ok(name)
}

/// The native name of a stored tree entry, read on its own for an entry that does
/// not decode as a [`Node`]. `None` if the name is missing or unusable itself.
pub(crate) fn stored_name(entry: &RawValue) -> Option<OsString> {
    #[derive(Deserialize)]
    struct Named {
        #[serde(deserialize_with = "deserialize_node_name")]
        name: String,
    }

    let Named { name } = serde_json::from_str(entry.get()).ok()?;
    let node = Node {
        name,
        ..Node::default()
    };
    Some(node.name().into_owned())
}

#[cfg(test)]
#[test]
fn rejects_malformed_node_names() {
    for name in [r"bad\q", r"bad\xGG", r"bad\xA", r"bad\x+1", "bad\\"] {
        let json = serde_json::json!({ "name": name, "type": "file" });
        assert!(serde_json::from_value::<Node>(json).is_err(), "{name:?}");
    }
}

#[cfg(all(test, windows))]
#[test]
fn rejects_invalid_windows_node_name_bytes() {
    let json = serde_json::json!({ "name": r"bad\xff", "type": "file" });
    let err = serde_json::from_value::<Node>(json).unwrap_err();
    assert!(err.to_string().contains("Invalid Windows WTF-8"));
}

#[cfg(test)]
#[test]
fn preserves_restic_node_name_encoding() {
    #[cfg(windows)]
    let (name, bytes): (&str, &[u8]) = (r"lone\xed\xa0\x80", b"lone\xed\xa0\x80");
    #[cfg(not(windows))]
    let (name, bytes): (&str, &[u8]) = (r"raw\xff", b"raw\xff");
    let json = serde_json::json!({ "name": name, "type": "file" });
    let node: Node = serde_json::from_value(json).unwrap();
    assert_eq!(node.name_bytes().as_ref(), bytes);
    assert_eq!(serde_json::to_value(&node).unwrap()["name"], name);
}

// Go's Windows filesystem APIs encode UTF-16 as WTF-8. Valid pairs become a
// single UTF-8 character, and lone surrogates retain their three-byte encoding.
#[cfg(any(windows, test))]
fn windows_path_bytes(wide: impl Iterator<Item = u16>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for unit in char::decode_utf16(wide) {
        match unit {
            Ok(c) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(err) => {
                let surrogate = err.unpaired_surrogate();
                bytes.extend_from_slice(&[
                    0xed,
                    0x80 | ((surrogate >> 6) & 0x3f) as u8,
                    0x80 | (surrogate & 0x3f) as u8,
                ]);
            }
        }
    }
    bytes
}

#[cfg(windows)]
fn windows_path_from_bytes(bytes: &[u8]) -> Option<OsString> {
    windows_wide_from_bytes(bytes).map(|wide| OsString::from_wide(&wide))
}

#[cfg(any(windows, test))]
fn windows_wide_from_bytes(mut bytes: &[u8]) -> Option<Vec<u16>> {
    let mut wide = Vec::new();
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                wide.extend(valid.encode_utf16());
                return Some(wide);
            }
            Err(err) => {
                let (valid, invalid) = bytes.split_at(err.valid_up_to());
                wide.extend(std::str::from_utf8(valid).ok()?.encode_utf16());
                let [0xed, middle @ 0xa0..=0xbf, low @ 0x80..=0xbf, rest @ ..] = invalid else {
                    return None;
                };
                wide.push(0xd000 | (u16::from(middle & 0x3f) << 6) | u16::from(low & 0x3f));
                bytes = rest;
            }
        }
    }
}

#[cfg(windows)]
fn escape_filename(name: &OsStr) -> String {
    escape_filename_bytes(&windows_path_bytes(name.encode_wide()))
}

#[cfg(not(windows))]
fn escape_filename(name: &OsStr) -> String {
    escape_filename_bytes(name.as_bytes())
}

// Quote raw filename bytes for restic's name field.
fn escape_filename_bytes(mut input: &[u8]) -> String {
    let mut s = String::with_capacity(input.len());

    let push = |s: &mut String, p: &str| {
        for c in p.chars() {
            match c {
                '\\' => s.push_str("\\\\"),
                '\"' => s.push_str("\\\""),
                '\u{7}' => s.push_str("\\a"),
                '\u{8}' => s.push_str("\\b"),
                '\u{c}' => s.push_str("\\f"),
                '\n' => s.push_str("\\n"),
                '\r' => s.push_str("\\r"),
                '\t' => s.push_str("\\t"),
                '\u{b}' => s.push_str("\\v"),
                c => s.push(c),
            }
        }
    };

    loop {
        match std::str::from_utf8(input) {
            Ok(valid) => {
                push(&mut s, valid);
                break;
            }
            Err(error) => {
                let (valid, after_valid) = input.split_at(error.valid_up_to());
                push(&mut s, std::str::from_utf8(valid).unwrap());

                if let Some(invalid_sequence_length) = error.error_len() {
                    for b in &after_valid[..invalid_sequence_length] {
                        write!(s, "\\x{b:02x}").unwrap();
                    }
                    input = &after_valid[invalid_sequence_length..];
                } else {
                    for b in after_valid {
                        write!(s, "\\x{b:02x}").unwrap();
                    }
                    break;
                }
            }
        }
    }
    s
}

/// Unescape a filename
///
/// # Arguments
///
/// * `s` - The escaped filename
// inspired by the enquote crate
fn unescape_filename_bytes(s: &str) -> NodeResult<Cow<'_, [u8]>> {
    if !s.contains('\\') {
        return Ok(Cow::Borrowed(s.as_bytes()));
    }

    let mut chars = s.chars();
    let mut u = Vec::with_capacity(s.len());
    loop {
        match chars.next() {
            None => break,
            Some(c) => {
                if c == '\\' {
                    match chars.next() {
                        None => {
                            return Err(NodeErrorKind::UnexpectedEOF {
                                file_name: s.to_string(),
                            });
                        }
                        Some(c) => match c {
                            '\\' => u.push(b'\\'),
                            '"' => u.push(b'"'),
                            '\'' => u.push(b'\''),
                            '`' => u.push(b'`'),
                            'a' => u.push(b'\x07'),
                            'b' => u.push(b'\x08'),
                            'f' => u.push(b'\x0c'),
                            'n' => u.push(b'\n'),
                            'r' => u.push(b'\r'),
                            't' => u.push(b'\t'),
                            'v' => u.push(b'\x0b'),
                            // hex
                            'x' => {
                                let hex = take_hex(&mut chars, 2, s)?;
                                u.push(u8::from_str_radix(&hex, 16).map_err(|err| {
                                    NodeErrorKind::ParsingHexFailed {
                                        file_name: s.to_string(),
                                        hex: hex.clone(),
                                        source: err,
                                    }
                                })?);
                            }
                            // unicode
                            'u' => {
                                let hex = take_hex(&mut chars, 4, s)?;
                                let n = u32::from_str_radix(&hex, 16).map_err(|err| {
                                    NodeErrorKind::ParsingUnicodeFailed {
                                        file_name: s.to_string(),
                                        source: err,
                                    }
                                })?;
                                let c = std::char::from_u32(n).ok_or_else(|| {
                                    NodeErrorKind::InvalidUnicode {
                                        file_name: s.to_string(),
                                    }
                                })?;
                                let mut bytes = vec![0u8; c.len_utf8()];
                                _ = c.encode_utf8(&mut bytes);
                                u.extend_from_slice(&bytes);
                            }
                            'U' => {
                                let hex = take_hex(&mut chars, 8, s)?;
                                let n = u32::from_str_radix(&hex, 16).map_err(|err| {
                                    NodeErrorKind::ParsingUnicodeFailed {
                                        file_name: s.to_string(),
                                        source: err,
                                    }
                                })?;
                                let c = std::char::from_u32(n).ok_or_else(|| {
                                    NodeErrorKind::InvalidUnicode {
                                        file_name: s.to_string(),
                                    }
                                })?;
                                let mut bytes = vec![0u8; c.len_utf8()];
                                _ = c.encode_utf8(&mut bytes);
                                u.extend_from_slice(&bytes);
                            }
                            _ => {
                                return Err(NodeErrorKind::UnrecognizedEscape {
                                    file_name: s.to_string(),
                                });
                            }
                        },
                    }
                } else {
                    let mut bytes = vec![0u8; c.len_utf8()];
                    _ = c.encode_utf8(&mut bytes);
                    u.extend_from_slice(&bytes);
                }
            }
        }
    }

    Ok(Cow::Owned(u))
}

fn take_hex(chars: &mut std::str::Chars<'_>, n: usize, name: &str) -> NodeResult<String> {
    let hex: String = chars.take(n).collect();
    if hex.chars().count() != n {
        return Err(NodeErrorKind::UnexpectedEOF {
            file_name: name.to_string(),
        });
    }
    // Integer parsing accepts a leading plus, but restic escapes require hex digits.
    if hex.starts_with('+') {
        return Err(NodeErrorKind::UnrecognizedEscape {
            file_name: name.to_string(),
        });
    }
    Ok(hex)
}

#[cfg(not(windows))]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_type_display() {
        let symlink = NodeType::Symlink {
            linktarget: "t/x".to_string(),
            linktarget_raw: None,
        };
        assert_eq!(NodeType::File.to_string(), "file");
        assert_eq!(NodeType::Dir.to_string(), "dir");
        assert_eq!(symlink.to_string(), "symlink:t/x");
        assert_eq!(NodeType::Dev { device: 7 }.to_string(), "dev:7");
        assert_eq!(NodeType::Chardev { device: 8 }.to_string(), "chardev:8");
        assert_eq!(NodeType::Fifo.to_string(), "fifo");
        assert_eq!(NodeType::Socket.to_string(), "socket");
    }

    #[test]
    fn null_and_absent_node_fields_are_default() {
        let base = r#""name":"a","type":"file""#;
        for extra in [
            "",
            r#","content":null"#,
            r#","generic_attributes":null"#,
            r#","content":null,"generic_attributes":null"#,
        ] {
            let node: Node = serde_json::from_str(&format!("{{{base}{extra}}}")).unwrap();
            assert_eq!(node.content, None);
            assert!(node.generic_attributes.is_empty());
        }
    }

    fn unescape_filename(s: &str) -> NodeResult<Cow<'_, OsStr>> {
        unescape_filename_bytes(s).map(|bytes| match bytes {
            Cow::Borrowed(bytes) => Cow::Borrowed(OsStr::from_bytes(bytes)),
            Cow::Owned(bytes) => Cow::Owned(OsStr::from_bytes(&bytes).to_os_string()),
        })
    }

    #[test]
    fn escape_unescape_is_identity() -> anyhow::Result<()> {
        crate::randomness::check_byte_cases(|bytes| {
            let name = OsStr::from_bytes(bytes);
            let escaped = escape_filename(name);
            let decoded =
                unescape_filename(escaped.as_ref()).map_err(|err| anyhow::anyhow!("{err}"))?;
            anyhow::ensure!(name == decoded, "filename round trip changed the input");
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::unnecessary_wraps)]
    fn escape_cases() -> anyhow::Result<()> {
        let cases: [(&[u8], &str); 17] = [
            (b"\\", r#"\\"#),
            (b"\"", r#"\""#),
            (b"'", r#"'"#),
            (b"`", r#"`"#),
            (b"\x07", r#"\a"#),
            (b"\x08", r#"\b"#),
            (b"\x0b", r#"\v"#),
            (b"\x0c", r#"\f"#),
            (b"\n", r#"\n"#),
            (b"\r", r#"\r"#),
            (b"\t", r#"\t"#),
            (b"\xab", r#"\xab"#),
            (b"\xc2", r#"\xc2"#),
            (b"\xff", r#"\xff"#),
            (b"\xc3\x9f", "\u{00df}"),
            (b"\xe2\x9d\xa4", "\u{2764}"),
            (b"\xf0\x9f\x92\xaf", "\u{01f4af}"),
        ];
        for (input, expected) in cases {
            let name = OsStr::from_bytes(input);
            assert_eq!(expected, escape_filename(name), "{input:?}");
        }
        Ok(())
    }

    #[test]
    fn unescape_cases() -> anyhow::Result<()> {
        let cases: [(&str, &[u8]); 18] = [
            (r#"\\"#, b"\\"),
            (r#"\""#, b"\""),
            (r#"\'"#, b"\'"),
            (r#"\`"#, b"`"),
            (r#"\a"#, b"\x07"),
            (r#"\b"#, b"\x08"),
            (r#"\v"#, b"\x0b"),
            (r#"\f"#, b"\x0c"),
            (r#"\n"#, b"\n"),
            (r#"\r"#, b"\r"),
            (r#"\t"#, b"\t"),
            (r#"\xab"#, b"\xab"),
            (r#"\xAB"#, b"\xab"),
            (r#"\xFF"#, b"\xff"),
            (r#"\u00df"#, b"\xc3\x9f"),
            (r#"\u00DF"#, b"\xc3\x9f"),
            (r#"\u2764"#, b"\xe2\x9d\xa4"),
            (r#"\U0001f4af"#, b"\xf0\x9f\x92\xaf"),
        ];
        for (input, expected) in cases {
            let expected = OsStr::from_bytes(expected);
            let actual =
                unescape_filename(input).map_err(|err| anyhow::anyhow!("{input:?}: {err}"))?;
            assert_eq!(expected, &*actual, "{input:?}");
        }
        Ok(())
    }

    #[test]
    fn from_link_to_link_is_identity() -> anyhow::Result<()> {
        crate::randomness::check_byte_cases(|bytes| {
            let path = Path::new(OsStr::from_bytes(bytes));
            let node = NodeType::from_link(path);
            anyhow::ensure!(
                node.to_link() == Some(path),
                "link round trip changed the target"
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod generic_attributes_tests {
    use super::*;

    // A file node as restic writes it on Windows; the security descriptor is from
    // restic's `internal/fs/sd_windows_test_helpers.go` (`testFileSDs[0]`).
    const RESTIC_NODE: &str = concat!(
        r#"{"name":"a.txt","type":"file","mode":438,"uid":0,"gid":0,"size":3,"#,
        r#""generic_attributes":{"#,
        r#""windows.creation_time":{"LowDateTime":2309737967,"HighDateTime":19088743},"#,
        r#""windows.file_attributes":32,"#,
        r#""windows.security_descriptor":"AQAUvBQAAAAwAAAAAAAAAEwAAAABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvqAwAAAQUAAAAAAAUVAAAAiJ9YrlaggurMvSarAQIAAAIAfAAEAAAAAAAkAKkAEgABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvtAwAAABAUAP8BHwABAQAAAAAABRIAAAAAEBgA/wEfAAECAAAAAAAFIAAAACACAAAAECQA/wEfAAEFAAAAAAAFFQAAAIifWK5WoILqzL0mq+oDAAA=","#,
        r#""x.future":[1, 2,{"b":1,"a":2}]},"#,
        r#""content":["0000000000000000000000000000000000000000000000000000000000000000"]}"#,
    );

    #[test]
    fn generic_attributes_round_trip() {
        let node: Node = serde_json::from_str(RESTIC_NODE).unwrap();
        assert_eq!(node.generic_attributes.len(), 4);
        assert_eq!(
            node.generic_attributes["windows.creation_time"].get(),
            r#"{"LowDateTime":2309737967,"HighDateTime":19088743}"#
        );
        // Unknown values keep their exact tokens (spacing, key order).
        assert_eq!(
            node.generic_attributes["x.future"].get(),
            r#"[1, 2,{"b":1,"a":2}]"#
        );
        // restic's field order is kept, so the node re-encodes byte for byte.
        assert_eq!(serde_json::to_string(&node).unwrap(), RESTIC_NODE);
    }

    #[test]
    fn generic_attributes_null_or_absent_is_empty() {
        let null: Node =
            serde_json::from_str(r#"{"name":"d","type":"dir","generic_attributes":null}"#).unwrap();
        let absent: Node = serde_json::from_str(r#"{"name":"d","type":"dir"}"#).unwrap();
        assert!(null.generic_attributes.is_empty());
        assert_eq!(null, absent);
        assert!(
            !serde_json::to_string(&null)
                .unwrap()
                .contains("generic_attributes")
        );
    }

    #[test]
    fn symlink_wire_format_keeps_utc_times_base64_and_null_values() -> anyhow::Result<()> {
        let node: Node = serde_json::from_str(concat!(
            r#"{"name":"link","type":"symlink","linktarget":"","linktarget_raw":"/w","#,
            r#""mtime":"2024-01-02T03:04:05.25+01:00","atime":null,"inode":0,"#,
            r#""extended_attributes":[{"name":"user.attr","value":null}]}"#,
        ))?;
        assert_eq!(
            serde_json::to_string(&node)?,
            concat!(
                r#"{"name":"link","type":"symlink","linktarget":"","linktarget_raw":"/w==","#,
                r#""mtime":"2024-01-02T02:04:05.25Z","#,
                r#""extended_attributes":[{"name":"user.attr","value":null}],"content":null}"#,
            )
        );
        let null_link: Node = serde_json::from_str(
            r#"{"name":"link","type":"symlink","linktarget":"target","linktarget_raw":null}"#,
        )?;
        assert_eq!(
            serde_json::to_string(&null_link)?,
            r#"{"name":"link","type":"symlink","linktarget":"target","content":null}"#,
        );
        Ok(())
    }

    #[test]
    fn generic_attributes_take_part_in_eq_and_ord() {
        let raw = |s: &str| RawValue::from_string(s.to_string()).unwrap();
        let mut a = Node::new_node(OsStr::new("f"), NodeType::File, Metadata::default());
        let mut b = a.clone();
        assert_eq!(a, b);
        _ = a.generic_attributes.insert("k".into(), raw("1"));
        _ = b.generic_attributes.insert("k".into(), raw("2"));
        assert_ne!(a, b);
        assert!(a < b);
        b.generic_attributes = a.generic_attributes.clone();
        assert_eq!(a.cmp(&b), Ordering::Equal);
    }
}

#[cfg(test)]
#[test]
fn windows_names_keep_lone_surrogates_and_encode_pairs_as_utf8() {
    let wide = [0xd800, 0x0061, 0xdc00, 0xd83d, 0xde00];
    let bytes = windows_path_bytes(wide.into_iter());
    let escaped = escape_filename_bytes(&bytes);
    assert_eq!(escaped, "\\xed\\xa0\\x80a\\xed\\xb0\\x80\u{1F600}");
    assert_eq!(
        &*unescape_filename_bytes(&escaped).unwrap(),
        bytes.as_slice()
    );
    assert_eq!(windows_wide_from_bytes(&bytes).unwrap(), wide);
    assert_eq!(windows_wide_from_bytes(b"\xff"), None);
    assert_eq!(
        escape_filename_bytes(&windows_path_bytes("Data-\u{1F600}".encode_utf16())),
        "Data-\u{1F600}",
    );
    assert_ne!(
        escaped,
        escape_filename_bytes(&windows_path_bytes("�a�\u{1F600}".encode_utf16())),
    );
}
