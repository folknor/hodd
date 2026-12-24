//! Alternate data streams: `FILE_STREAM_INFO` parsing and the notes about them. hodd does not
//! back the streams up, so it says which ones an entry has. Pure code, tested on Linux.

use std::fmt::Write;

use crate::attributes::MetadataNote;
use crate::le_cursor::LeCursor;

/// Offsets in `FILE_STREAM_INFO` after the next-record offset, the name length and the
/// stream size. `sys/windows.rs` checks the layout against the real structure.
pub const STREAM_ALLOCATION_SIZE: usize = 16;
pub const STREAM_NAME: usize = 24;

/// A file's ordinary content, which is backed up.
const DEFAULT_DATA: &str = "::$DATA";
/// Where the Windows Overlay Filter keeps the compressed form of a file's ordinary content.
const WOF_BACKING: &str = ":WofCompressedData:$DATA";
/// Where Windows marks a downloaded file with the zone it came from.
const ZONE_IDENTIFIER: &str = ":Zone.Identifier:$DATA";

const MAX_NAMED: usize = 8;
const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
struct Stream {
    name: Vec<u16>,
    size: u64,
}

impl Stream {
    fn is(&self, name: &str) -> bool {
        self.name.iter().copied().eq(name.encode_utf16())
    }

    /// Stream names ignore case.
    fn is_zone_identifier(&self) -> bool {
        self.name.len() == ZONE_IDENTIFIER.len()
            && self
                .name
                .iter()
                .zip(ZONE_IDENTIFIER.bytes())
                .all(|(&unit, byte)| {
                    u8::try_from(unit).is_ok_and(|u| u.eq_ignore_ascii_case(&byte))
                })
    }

    /// The name without its `:` and `:$DATA` decoration, escaped and shortened.
    fn describe(&self) -> String {
        let mut name = String::new();
        for unit in char::decode_utf16(self.name.iter().copied()) {
            match unit {
                Ok(c) => name.extend(c.escape_debug()),
                Err(e) => _ = write!(name, "\\u{{{:x}}}", e.unpaired_surrogate()),
            }
        }
        let bare = name
            .strip_prefix(':')
            .and_then(|name| name.strip_suffix(":$DATA"))
            .unwrap_or(&name);
        let shown: String = bare.chars().take(MAX_NAME_CHARS).collect();
        let cut = if shown.len() < bare.len() { "..." } else { "" };
        format!("`{shown}{cut}` ({} bytes)", self.size)
    }
}

/// Parses a chain of `FILE_STREAM_INFO` records. False if the chain is malformed, in which
/// case the streams before the fault are still returned.
fn parse(mut record: &[u8]) -> (Vec<Stream>, bool) {
    let mut streams = Vec::new();
    loop {
        let mut cursor = LeCursor::new(record);
        let Some((next, stream)) = parse_record(&mut cursor) else {
            return (streams, false);
        };
        if next == 0 {
            streams.push(stream);
            return (streams, true);
        }
        // A record that runs into the next one has a name that is partly the next one's.
        let Some(rest) = cursor.next_record(next) else {
            return (streams, false);
        };
        streams.push(stream);
        record = rest;
    }
}

fn parse_record(cursor: &mut LeCursor<'_>) -> Option<(usize, Stream)> {
    let next = usize::try_from(cursor.u32()?).ok()?;
    let name_len = usize::try_from(cursor.u32()?).ok()?;
    let size = cursor.u64()?;
    cursor.take(STREAM_NAME - STREAM_ALLOCATION_SIZE)?;
    let name = cursor.wide(name_len)?;
    (!name.is_empty()).then_some((next, Stream { name, size }))
}

/// The notes for one stream query: the streams that are not backed up, and separately whether
/// the answer was unreadable in part. `wof` is set where the entry was seen to be backed by
/// the Windows Overlay Filter. Without that a stream with the backing's name is reported: a
/// needless note is better than a stream nobody hears about.
///
/// A `Zone.Identifier` alone has a note of its own, because most file servers hold downloads
/// and would otherwise warn on every run. That takes a list known to be whole.
pub fn notes(info: &[u8], wof: bool, object: &str) -> Vec<MetadataNote> {
    let (streams, complete) = parse(info);
    let mut dropped: Vec<_> = streams
        .iter()
        .filter(|stream| !stream.is(DEFAULT_DATA) && !(wof && stream.is(WOF_BACKING)))
        .collect();
    // Windows promises no order.
    dropped.sort_by(|a, b| a.name.cmp(&b.name));
    let mut notes = Vec::new();
    if !dropped.is_empty() {
        let mut detail = object.to_owned();
        for (i, stream) in dropped.iter().take(MAX_NAMED).enumerate() {
            detail.push_str(if i == 0 { "" } else { ", " });
            detail.push_str(&stream.describe());
        }
        if dropped.len() > MAX_NAMED {
            _ = write!(detail, " and {} more", dropped.len() - MAX_NAMED);
        }
        let only_zone = complete && dropped.len() == 1 && dropped[0].is_zone_identifier();
        notes.push(if only_zone {
            MetadataNote::ZoneIdentifier(detail)
        } else {
            MetadataNote::Streams(detail)
        });
    }
    if !complete {
        notes.push(MetadataNote::StreamsUnchecked(format!(
            "{object}malformed stream information"
        )));
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(streams: &[(&[u16], u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, (name, size)) in streams.iter().enumerate() {
            let len = STREAM_NAME + name.len() * 2;
            let padded = len.next_multiple_of(8);
            let last = i + 1 == streams.len();
            let next = if last { 0 } else { padded };
            let start = out.len();
            out.extend(u32::try_from(next).expect("offset fits").to_le_bytes());
            out.extend(
                u32::try_from(name.len() * 2)
                    .expect("length fits")
                    .to_le_bytes(),
            );
            out.extend(size.to_le_bytes());
            out.extend(4096u64.to_le_bytes());
            out.extend(name.iter().flat_map(|unit| unit.to_le_bytes()));
            if !last {
                out.resize(start + padded, 0);
            }
        }
        out
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn only_named_streams_are_reported() {
        let main = wide("::$DATA");
        let zone = wide(":Zone.Identifier:$DATA");
        assert!(notes(&chain(&[(&main, 5)]), false, "").is_empty());
        // A directory has no unnamed stream, so the first record can be a named one. The
        // query buffer is larger than the answer.
        let mut directory = chain(&[(&zone, 26)]);
        directory.resize(1024, 0);
        assert_eq!(
            notes(&directory, false, "volume root: "),
            [MetadataNote::ZoneIdentifier(
                "volume root: `Zone.Identifier` (26 bytes)".into()
            )]
        );
        let user = wide(":user:$DATA");
        assert_eq!(
            notes(&chain(&[(&main, 5), (&user, 1)]), false, ""),
            [MetadataNote::Streams("`user` (1 bytes)".into())]
        );
    }

    #[test]
    fn a_zone_identifier_is_set_apart_only_when_it_is_alone() {
        let main = wide("::$DATA");
        let zone = wide(":zone.IDENTIFIER:$DATA");
        let backing = wide(WOF_BACKING);
        let alone = [MetadataNote::ZoneIdentifier(
            "`zone.IDENTIFIER` (26 bytes)".into(),
        )];
        let info = chain(&[(&main, 5), (&zone, 26)]);
        assert_eq!(notes(&info, false, ""), alone);
        let info = chain(&[(&zone, 26), (&backing, 9)]);
        assert_eq!(notes(&info, true, ""), alone);

        for other in [
            ":user:$DATA",
            ":Zone.Identifier2:$DATA",
            ":Zone.Identifier:$OTHER",
        ] {
            let other = wide(other);
            for streams in [
                vec![(&other[..], 1)],
                vec![(&zone[..], 26), (&other[..], 1)],
            ] {
                let notes = notes(&chain(&streams), false, "");
                assert!(
                    matches!(notes.as_slice(), [MetadataNote::Streams(detail)]
                        if streams.len() == 1 || detail.contains("zone.IDENTIFIER")),
                    "{notes:?}"
                );
            }
        }
        // Another stream may be behind the fault.
        let mut cut = chain(&[(&zone, 26), (&main, 5)]);
        cut.truncate(cut.len() - 1);
        assert!(matches!(
            notes(&cut, false, "").as_slice(),
            [MetadataNote::Streams(_), MetadataNote::StreamsUnchecked(_)]
        ));
    }

    #[test]
    fn wof_backing_is_content_only_on_a_wof_file() {
        let backing = wide(WOF_BACKING);
        let user = wide(":user:$DATA");
        let info = chain(&[(&backing, 9), (&user, 1)]);
        assert_eq!(
            notes(&info, true, ""),
            [MetadataNote::Streams("`user` (1 bytes)".into())]
        );
        assert_eq!(
            notes(&info, false, ""),
            [MetadataNote::Streams(
                "`WofCompressedData` (9 bytes), `user` (1 bytes)".into()
            )]
        );
    }

    #[test]
    fn a_malformed_chain_reports_what_it_held_and_that_it_is_incomplete() {
        let main = wide("::$DATA");
        let user = wide(":user:$DATA");
        let unchecked = MetadataNote::StreamsUnchecked("malformed stream information".into());
        let truncated = |streams: &[(&[u16], u64)]| {
            let mut info = chain(streams);
            info.truncate(info.len() - 1);
            info
        };
        // Nothing named was seen, so nothing is claimed to be lost.
        assert_eq!(
            notes(&truncated(&[(&main, 5), (&user, 1)]), false, ""),
            std::slice::from_ref(&unchecked)
        );
        assert_eq!(notes(&[], false, ""), std::slice::from_ref(&unchecked));
        assert_eq!(notes(&[0; 64], false, ""), std::slice::from_ref(&unchecked));
        assert_eq!(
            notes(&truncated(&[(&user, 1), (&main, 5)]), false, ""),
            [
                MetadataNote::Streams("`user` (1 bytes)".into()),
                unchecked.clone()
            ]
        );
        // The first record's name would take in bytes of the second.
        let mut overlap = chain(&[(&user, 1), (&main, 5)]);
        overlap[..4].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(notes(&overlap, false, ""), [unchecked]);
    }

    #[test]
    fn rendered_names_are_escaped_and_bounded() {
        let mut odd = wide(":a\n");
        odd.push(0xd800);
        odd.extend(wide(":$DATA"));
        let long = wide(&format!(":{}:$DATA", "x".repeat(255)));
        let mut streams: Vec<(&[u16], u64)> = vec![(&odd, 1), (&long, 2)];
        streams.resize(20, (&long, 2));
        let notes = notes(&chain(&streams), false, "");
        let [MetadataNote::Streams(detail)] = notes.as_slice() else {
            panic!("expected one note, got {notes:?}");
        };
        assert!(
            detail.starts_with(r"`a\n\u{d800}` (1 bytes), `xxx"),
            "{detail}"
        );
        assert!(detail.contains("xxx...` (2 bytes)"), "{detail}");
        assert!(detail.ends_with(" and 12 more"), "{detail}");
        assert!(detail.len() < 1000, "{}", detail.len());
    }
}
