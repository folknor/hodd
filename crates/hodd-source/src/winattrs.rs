//! restic's Windows node metadata, encoded exactly as restic does.
//!
//! restic stores Windows metadata in a node's `generic_attributes` map
//! (`restic/internal/data/node.go`, `node_windows.go`): each value is Go's `json.Marshal` of
//! one field of `WindowsAttributes`, absent fields are left out:
//!
//! - `windows.creation_time`: `syscall.Filetime` as `{"LowDateTime":u32,"HighDateTime":u32}`,
//!   the low and high words of the raw 64-bit FILETIME;
//! - `windows.file_attributes`: `uint32` → a JSON number;
//! - `windows.security_descriptor`: `[]byte` → standard padded base64 of the self-relative SD.
//!
//! Neither a directory's case sensitivity nor a link's reparse tag is in this map.
//! A private attribute would make stock restic warn on restore without restoring
//! either property. Missing information about case sensitivity means unknown,
//! even for a directory whose current names all differ when folded.
//!
//! Windows extended attributes go into the ordinary `extended_attributes` list, except for
//! what that list cannot hold ([`crate::attributes`]). The
//! `FILE_FULL_EA_INFORMATION` buffer parser here follows restic's `ea_windows.go` (which
//! uses go-winio's decoder). Everything here is portable and tested on Linux; the Windows
//! calls that fill it live in `sys/windows.rs`.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde_json::value::RawValue;

#[cfg(any(windows, test))]
use crate::attributes::RawAttribute;
#[cfg(any(windows, test))]
use crate::le_cursor::LeCursor;

/// Generic attribute keys (restic `internal/data/node.go`).
pub const CREATION_TIME: &str = "windows.creation_time";
pub const FILE_ATTRIBUTES: &str = "windows.file_attributes";
pub const SECURITY_DESCRIPTOR: &str = "windows.security_descriptor";

/// The generic attributes map as stored on a hodd-repo `Node`.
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
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Filetime {
    low_date_time: u32,
    high_date_time: u32,
}

pub(crate) fn raw<T: Serialize>(v: &T) -> Option<Box<RawValue>> {
    // Serialising numbers, strings and structs of them can't fail.
    serde_json::value::to_raw_value(v).ok()
}

impl WindowsAttributes {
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
}

/// Parses a chain of `FILE_FULL_EA_INFORMATION` records (`NtQueryEaFile` output):
/// `NextEntryOffset: u32, Flags: u8, EaNameLength: u8, EaValueLength: u16`, then the name,
/// a NUL and the value. Names stay raw bytes: they are in no known encoding.
/// `None` if a record is truncated, its name terminator is missing, or the chain
/// overlaps a record or points outside the buffer.
#[cfg(any(windows, test))]
#[must_use]
pub(crate) fn parse_full_ea(mut record: &[u8]) -> Option<Vec<RawAttribute>> {
    let mut out = Vec::new();
    while !record.is_empty() {
        let mut cursor = LeCursor::new(record);
        let next = usize::try_from(cursor.u32()?).ok()?;
        let flags = cursor.u8()?;
        let name_len = usize::from(cursor.u8()?);
        let value_len = usize::from(cursor.u16()?);
        let name = cursor.take(name_len)?;
        if cursor.u8()? != 0 {
            return None;
        }
        let value = cursor.take(value_len)?;
        out.push(RawAttribute {
            name: name.to_vec(),
            flags,
            value: value.to_vec(),
        });
        if next == 0 {
            break;
        }
        record = cursor.next_record(next)?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // restic's own test security descriptors (`internal/fs/sd_windows_test_helpers.go`,
    // testFileSDs[0] and testDirSDs[1]).
    const FILE_SD: &str = "AQAUvBQAAAAwAAAAAAAAAEwAAAABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvqAwAAAQUAAAAAAAUVAAAAiJ9YrlaggurMvSarAQIAAAIAfAAEAAAAAAAkAKkAEgABBQAAAAAABRUAAACIn1iuVqCC6sy9JqvtAwAAABAUAP8BHwABAQAAAAAABRIAAAAAEBgA/wEfAAECAAAAAAAFIAAAACACAAAAECQA/wEfAAEFAAAAAAAFFQAAAIifWK5WoILqzL0mq+oDAAA=";

    fn texts(m: &GenericAttributes) -> Vec<(&str, &str)> {
        m.iter().map(|(k, v)| (k.as_str(), v.get())).collect()
    }

    #[test]
    fn encodes_like_restic() -> anyhow::Result<()> {
        let a = WindowsAttributes {
            creation_time: Some(0x0123_4567_89ab_cdef),
            file_attributes: Some(0x20),
            security_descriptor: Some(STANDARD.decode(FILE_SD)?),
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
        Ok(())
    }

    #[test]
    fn absent_fields_are_omitted() {
        let a = WindowsAttributes {
            file_attributes: Some(0),
            ..WindowsAttributes::default()
        };
        assert_eq!(texts(&a.to_generic()), [(FILE_ATTRIBUTES, "0")]);
        assert!(WindowsAttributes::default().to_generic().is_empty());
    }

    fn ea(name: &[u8], flags: u8, value: &[u8]) -> RawAttribute {
        RawAttribute {
            name: name.to_vec(),
            flags,
            value: value.to_vec(),
        }
    }

    fn ea_record(next: u32, name: &[u8], value: &[u8]) -> Vec<u8> {
        let mut r = next.to_le_bytes().to_vec();
        r.push(0);
        r.push(u8::try_from(name.len()).expect("test name fits u8"));
        r.extend(
            u16::try_from(value.len())
                .expect("test value fits u16")
                .to_le_bytes(),
        );
        r.extend(name);
        r.push(0);
        r.extend(value);
        r
    }

    #[test]
    fn documented_ea_layout() {
        // FILE_FULL_EA_INFORMATION. The first record uses 13 bytes and
        // NextEntryOffset skips three padding bytes to the second record.
        let buf = b"\x10\0\0\0\0\x01\x03\0A\0\x01\0\xff\xcc\xcc\xcc\
                    \0\0\0\0\0\x02\x01\0BC\0\x42";
        assert_eq!(
            parse_full_ea(buf),
            Some(vec![ea(b"A", 0, &[1, 0, 255]), ea(b"BC", 0, &[66])])
        );
    }

    #[test]
    fn ea_bounds_hold_across_value_lengths() {
        for len in 1..=128 {
            let value = vec![0x55; len];
            let last = ea_record(0, b"X", &value);
            assert_eq!(parse_full_ea(&last), Some(vec![ea(b"X", 0, &value)]));
            for end in 1..last.len() {
                assert!(parse_full_ea(&last[..end]).is_none());
            }

            let next = last.len().next_multiple_of(4);
            let mut chain = ea_record(u32::try_from(next).expect("test EA fits u32"), b"X", &value);
            chain.resize(next, 0);
            chain.extend(&last);
            assert_eq!(
                parse_full_ea(&chain),
                Some(vec![ea(b"X", 0, &value), ea(b"X", 0, &value)])
            );
            let overlap = u32::try_from(last.len() - 1).expect("test EA fits u32");
            chain[..4].copy_from_slice(&overlap.to_le_bytes());
            assert!(parse_full_ea(&chain).is_none());
        }
    }

    #[test]
    fn parses_full_ea_chain() -> anyhow::Result<()> {
        let mut first = ea_record(0, b"USER.A", b"hello");
        // Records are 4-byte aligned; NextEntryOffset skips the padding.
        while first.len() % 4 != 0 {
            first.push(0);
        }
        let next = u32::try_from(first.len())?;
        first[0..4].copy_from_slice(&next.to_le_bytes());
        let mut buf = first;
        let mut flagged = ea_record(0, b"B\xff", b"");
        flagged[4] = 0x80;
        buf.extend(flagged);
        // Trailing zeros (an over-sized buffer) are ignored after the last record.
        buf.extend([0; 16]);
        assert_eq!(
            parse_full_ea(&buf).ok_or_else(|| anyhow::anyhow!("EA chain parses"))?,
            [ea(b"USER.A", 0, b"hello"), ea(b"B\xff", 0x80, b""),]
        );
        assert_eq!(
            parse_full_ea(&[]).ok_or_else(|| anyhow::anyhow!("empty chain parses"))?,
            []
        );
        assert!(parse_full_ea(&buf[..10]).is_none());
        Ok(())
    }
}
