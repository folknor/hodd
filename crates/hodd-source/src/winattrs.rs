//! restic's Windows node metadata, encoded exactly as restic does (docs/design.md §3).
//!
//! restic stores Windows metadata in a node's `generic_attributes` map
//! (`restic/internal/data/node.go`, `node_windows.go`): each value is Go's `json.Marshal` of
//! one field of `WindowsAttributes`, absent fields are left out:
//!
//! - `windows.creation_time`: `syscall.Filetime` → `{"LowDateTime":u32,"HighDateTime":u32}`;
//! - `windows.file_attributes`: `uint32` → a JSON number;
//! - `windows.security_descriptor`: `[]byte` → standard padded base64 of the self-relative SD.
//!
//! Windows extended attributes go into the ordinary `extended_attributes` list; the
//! `FILE_FULL_EA_INFORMATION` buffer parser here follows restic's `ea_windows.go` (which
//! uses go-winio's decoder). Everything here is portable and tested on Linux; the Windows
//! calls that fill it live in `sys/windows.rs`.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Generic attribute keys (restic `internal/data/node.go`).
pub const CREATION_TIME: &str = "windows.creation_time";
pub const FILE_ATTRIBUTES: &str = "windows.file_attributes";
pub const SECURITY_DESCRIPTOR: &str = "windows.security_descriptor";

/// The generic attributes map as stored on a rustic_core `Node`.
pub type GenericAttributes = BTreeMap<String, Box<RawValue>>;

/// restic's `data.WindowsAttributes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsAttributes {
    /// Raw FILETIME (100 ns since 1601-01-01 UTC).
    pub creation_time: Option<u64>,
    pub file_attributes: Option<u32>,
    /// Binary self-relative security descriptor.
    pub security_descriptor: Option<Vec<u8>>,
}

/// Go's `syscall.Filetime` as `encoding/json` writes it (field order kept).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Filetime {
    #[serde(default)]
    low_date_time: u32,
    #[serde(default)]
    high_date_time: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum WinAttrError {
    #[error("generic attribute `{key}`: {source}")]
    Json {
        key: String,
        source: serde_json::Error,
    },
    #[error("generic attribute `{key}`: {source}")]
    Base64 {
        key: String,
        source: base64::DecodeError,
    },
}

fn raw<T: Serialize>(v: &T) -> Option<Box<RawValue>> {
    // Serialising a u32, a two-u32 struct or a string can't fail.
    serde_json::value::to_raw_value(v).ok()
}

impl WindowsAttributes {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The `generic_attributes` entries restic would write for these values.
    #[must_use]
    pub fn to_generic(&self) -> GenericAttributes {
        let mut m = GenericAttributes::new();
        if let Some(ft) = self.creation_time {
            let ft = Filetime {
                low_date_time: u32::try_from(ft & 0xffff_ffff).unwrap_or_default(),
                high_date_time: u32::try_from(ft >> 32).unwrap_or_default(),
            };
            if let Some(v) = raw(&ft) {
                _ = m.insert(CREATION_TIME.into(), v);
            }
        }
        if let Some(a) = self.file_attributes
            && let Some(v) = raw(&a)
        {
            _ = m.insert(FILE_ATTRIBUTES.into(), v);
        }
        if let Some(sd) = &self.security_descriptor
            && let Some(v) = raw(&STANDARD.encode(sd))
        {
            _ = m.insert(SECURITY_DESCRIPTOR.into(), v);
        }
        m
    }

    /// Decodes the Windows entries of a `generic_attributes` map, like restic's
    /// `genericAttributesToWindowsAttrs`. Returns the keys it doesn't know (other OSes,
    /// newer restic). A JSON `null` value counts as absent.
    ///
    /// # Errors
    ///
    /// A known key whose value doesn't decode.
    pub fn from_generic(m: &GenericAttributes) -> Result<(Self, Vec<String>), WinAttrError> {
        fn de<'a, T: Deserialize<'a>>(key: &str, v: &'a RawValue) -> Result<T, WinAttrError> {
            serde_json::from_str(v.get()).map_err(|source| WinAttrError::Json {
                key: key.to_owned(),
                source,
            })
        }
        let mut out = Self::default();
        let mut unknown = Vec::new();
        for (key, v) in m {
            match key.as_str() {
                CREATION_TIME => {
                    out.creation_time = de::<Option<Filetime>>(key, v)?
                        .map(|f| (u64::from(f.high_date_time) << 32) | u64::from(f.low_date_time));
                }
                FILE_ATTRIBUTES => out.file_attributes = de(key, v)?,
                SECURITY_DESCRIPTOR => {
                    out.security_descriptor = de::<Option<String>>(key, v)?
                        .map(|s| STANDARD.decode(s))
                        .transpose()
                        .map_err(|source| WinAttrError::Base64 {
                            key: key.clone(),
                            source,
                        })?;
                }
                _ => unknown.push(key.clone()),
            }
        }
        Ok((out, unknown))
    }
}

/// Windows metadata collected for one entry, beyond what the plain stat has.
#[derive(Debug, Clone, Default)]
pub struct WinMeta {
    pub attrs: WindowsAttributes,
    /// Extended attributes, in the order the file system returned them.
    pub eas: Vec<(String, Vec<u8>)>,
    /// Collection warnings (e.g. a security descriptor that could not be read).
    pub notes: Vec<String>,
}

impl WinMeta {
    /// The EAs in node JSON form (restic: name plus base64 value). rustic_core does not
    /// export its `ExtendedAttribute` type, so `Metadata::extended_attributes` is filled by
    /// deserialising this.
    #[must_use]
    pub fn extended_attributes_json(&self) -> serde_json::Value {
        self.eas
            .iter()
            .map(|(name, value)| serde_json::json!({"name": name, "value": STANDARD.encode(value)}))
            .collect()
    }
}

/// Parses a chain of `FILE_FULL_EA_INFORMATION` records (`NtQueryEaFile` output):
/// `NextEntryOffset: u32, Flags: u8, EaNameLength: u8, EaValueLength: u16`, then the name,
/// a NUL and the value. Same rules as go-winio's `DecodeExtendedAttributes`, which restic
/// uses; names that are not UTF-8 are converted lossily, as Go's JSON encoder would.
/// `None` if a record runs past the buffer.
#[must_use]
pub fn parse_full_ea(mut b: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let next = u32::from_le_bytes(b.get(0..4)?.try_into().ok()?) as usize;
        let name_len = usize::from(*b.get(5)?);
        let value_len = usize::from(u16::from_le_bytes(b.get(6..8)?.try_into().ok()?));
        let name = b.get(8..8 + name_len)?;
        let value_at = 8 + name_len + 1;
        let value = b.get(value_at..value_at + value_len)?;
        out.push((String::from_utf8_lossy(name).into_owned(), value.to_vec()));
        if next == 0 {
            break;
        }
        b = b.get(next..)?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // restic's own test security descriptors (`internal/fs/sd_windows_test_helpers.go`,
    // testFileSDs[0] and testDirSDs[1]).
    const FILE_SD: &str = "AQAUvBQAAAAwAAAAAAAAAEwAAAABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvqAwAAAQUAAAAAAAUVAAAAiJ9YrlaggurMvSarAQIAAAIAfAAEAAAAAAAkAKkAEgABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvtAwAAABAUAP8BHwABAQAAAAAABRIAAAAAEBgA/wEfAAECAAAAAAAFIAAAACACAAAAECQA/wEfAAEFAAAAAAAFFQAAAIifWK5WoILqzL0mq+oDAAA=";

    fn generic(pairs: &[(&str, &str)]) -> GenericAttributes {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_owned(),
                    RawValue::from_string((*v).to_owned()).unwrap(),
                )
            })
            .collect()
    }

    fn texts(m: &GenericAttributes) -> Vec<(&str, &str)> {
        m.iter().map(|(k, v)| (k.as_str(), v.get())).collect()
    }

    #[test]
    fn encodes_like_restic() {
        let a = WindowsAttributes {
            creation_time: Some(0x0123_4567_89ab_cdef),
            file_attributes: Some(0x20),
            security_descriptor: Some(STANDARD.decode(FILE_SD).unwrap()),
        };
        let sd = format!("\"{FILE_SD}\"");
        assert_eq!(
            texts(&a.to_generic()),
            [
                (
                    CREATION_TIME,
                    r#"{"LowDateTime":2309737967,"HighDateTime":19088743}"#
                ),
                (FILE_ATTRIBUTES, "32"),
                (SECURITY_DESCRIPTOR, sd.as_str()),
            ]
        );
        let (back, unknown) = WindowsAttributes::from_generic(&a.to_generic()).unwrap();
        assert_eq!(back, a);
        assert!(unknown.is_empty());
    }

    #[test]
    fn absent_fields_are_omitted() {
        let a = WindowsAttributes {
            file_attributes: Some(0),
            ..WindowsAttributes::default()
        };
        assert_eq!(texts(&a.to_generic()), [(FILE_ATTRIBUTES, "0")]);
        assert!(WindowsAttributes::default().to_generic().is_empty());
        assert!(WindowsAttributes::default().is_empty());
    }

    #[test]
    fn decodes_leniently_and_reports_unknown_keys() {
        let m = generic(&[
            (CREATION_TIME, r#"{ "HighDateTime": 1, "LowDateTime": 2 }"#),
            (FILE_ATTRIBUTES, "null"),
            (SECURITY_DESCRIPTOR, "null"),
            ("windows.future", "1"),
            ("linux.something", r#""x""#),
        ]);
        let (a, unknown) = WindowsAttributes::from_generic(&m).unwrap();
        assert_eq!(a.creation_time, Some((1 << 32) | 2));
        assert_eq!(a.file_attributes, None);
        assert_eq!(a.security_descriptor, None);
        assert_eq!(unknown, ["linux.something", "windows.future"]);
    }

    #[test]
    fn rejects_malformed_known_values() {
        for (k, v) in [
            (FILE_ATTRIBUTES, r#""32""#),
            (SECURITY_DESCRIPTOR, r#""not base64!""#),
            (CREATION_TIME, "7"),
        ] {
            assert!(
                WindowsAttributes::from_generic(&generic(&[(k, v)])).is_err(),
                "{k}"
            );
        }
    }

    fn ea_record(next: u32, name: &[u8], value: &[u8]) -> Vec<u8> {
        let mut r = next.to_le_bytes().to_vec();
        r.push(0);
        r.push(u8::try_from(name.len()).unwrap());
        r.extend(u16::try_from(value.len()).unwrap().to_le_bytes());
        r.extend(name);
        r.push(0);
        r.extend(value);
        r
    }

    #[test]
    fn parses_full_ea_chain() {
        let mut first = ea_record(0, b"USER.A", b"hello");
        // Records are 4-byte aligned; NextEntryOffset skips the padding.
        while first.len() % 4 != 0 {
            first.push(0);
        }
        let next = u32::try_from(first.len()).unwrap();
        first[0..4].copy_from_slice(&next.to_le_bytes());
        let mut buf = first;
        buf.extend(ea_record(0, b"B\xff", b""));
        // Trailing zeros (an over-sized buffer) are ignored after the last record.
        buf.extend([0; 16]);
        assert_eq!(
            parse_full_ea(&buf).unwrap(),
            [
                ("USER.A".to_owned(), b"hello".to_vec()),
                ("B\u{fffd}".to_owned(), Vec::new()),
            ]
        );
        assert_eq!(parse_full_ea(&[]).unwrap(), []);
        assert!(parse_full_ea(&buf[..10]).is_none());
        let meta = WinMeta {
            eas: parse_full_ea(&buf).unwrap(),
            ..WinMeta::default()
        };
        assert_eq!(
            meta.extended_attributes_json().to_string(),
            r#"[{"name":"USER.A","value":"aGVsbG8="},{"name":"B�","value":""}]"#
        );
        let m: rustic_core::repofile::Metadata = serde_json::from_value(
            serde_json::json!({"extended_attributes": meta.extended_attributes_json()}),
        )
        .unwrap();
        assert_eq!(
            m.extended_attributes[0].value.as_deref(),
            Some(&b"hello"[..])
        );
    }
}
