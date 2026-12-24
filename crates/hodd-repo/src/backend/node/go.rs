//! The spelling Go gives names, strings and times in the trees restic writes.
//!
//! `restic rewrite` decodes a tree, encodes it again and refuses the snapshot if the bytes
//! differ, so hodd's trees must have the bytes restic would write for the same nodes. The
//! `restic_rewrite` integration test holds this against the pinned restic release.

use std::{
    borrow::Cow,
    fmt::Write as _,
    io::{self, Write},
};

use jiff::{Timestamp, tz::TimeZone};
use serde_json::ser::Formatter;

mod printable;

/// Go's `strconv.IsPrint`, as built into the pinned restic.
fn is_print(c: char) -> bool {
    match c {
        ' '..='~' => true,
        c => printable::CHANGES.partition_point(|&change| change <= u32::from(c)) % 2 == 1,
    }
}

/// Go's `strconv.Quote` without the enclosing quotes, which restic applies to node names.
pub(super) fn quote(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\u{7}' => out.push_str("\\a"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{b}' => out.push_str("\\v"),
                c if is_print(c) => out.push(c),
                c => {
                    // Writing to a string cannot fail.
                    _ = match u32::from(c) {
                        n @ (0..0x20 | 0x7f) => write!(out, "\\x{n:02x}"),
                        n @ 0..0x1_0000 => write!(out, "\\u{n:04x}"),
                        n => write!(out, "\\U{n:08x}"),
                    };
                }
            }
        }
        for byte in chunk.invalid() {
            _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

/// The text of a string that may not be UTF-8: one U+FFFD for each invalid byte, where
/// `String::from_utf8_lossy` writes one for a whole truncated sequence.
pub(super) fn lossy(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    Cow::Owned(out)
}

/// Node timestamps. Go has no missing time: its zero value stands for one, and restic writes
/// it. Go also cannot read a year before 0, so restic moves such a date to the year 0.
pub(super) mod time {
    use super::{TimeZone, Timestamp};
    use serde::{Deserialize, Deserializer, Serializer, ser::Error};

    /// `time.Time{}`, 0001-01-01T00:00:00Z.
    const ZERO: Timestamp = Timestamp::constant(-62_135_596_800, 0);

    #[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)] // Serde's signature.
    pub(in super::super) fn serialize<S: Serializer>(
        time: &Option<Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut time = time.unwrap_or(ZERO);
        let utc = time.to_zoned_datetime(TimeZone::UTC);
        if utc.year() < 0 {
            time = utc
                .with()
                .year(0)
                .build()
                .map_err(S::Error::custom)?
                .timestamp();
        }
        // UTC keeps tree ids independent of the host's time zone.
        serializer.collect_str(&time)
    }

    pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Timestamp>, D::Error> {
        Ok(Option::deserialize(deserializer)?.filter(|time| *time != ZERO))
    }
}

/// Writes JSON as Go's `json.Marshal`: compact, with `<`, `>`, `&`, U+2028 and U+2029 escaped
/// in every string, also inside raw values.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GoFormatter;

const fn html_escape(c: char) -> Option<&'static str> {
    Some(match c {
        '<' => "\\u003c",
        '>' => "\\u003e",
        '&' => "\\u0026",
        '\u{2028}' => "\\u2028",
        '\u{2029}' => "\\u2029",
        _ => return None,
    })
}

impl Formatter for GoFormatter {
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut written = 0;
        for (at, c) in fragment.char_indices() {
            if let Some(escape) = html_escape(c) {
                writer.write_all(&fragment.as_bytes()[written..at])?;
                writer.write_all(escape.as_bytes())?;
                written = at + c.len_utf8();
            }
        }
        writer.write_all(&fragment.as_bytes()[written..])
    }

    /// `fragment` is valid JSON, so the escaped characters occur only in its strings.
    fn write_raw_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut compact = String::with_capacity(fragment.len());
        let (mut in_string, mut escaped) = (false, false);
        for c in fragment.chars() {
            if !in_string && c.is_ascii_whitespace() {
                continue;
            }
            in_string ^= c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            compact.push(c);
        }
        self.write_string_fragment(writer, &compact)
    }
}
