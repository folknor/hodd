//! What hodd records about an entry beyond restic's own node fields, and the notes raised
//! while collecting its metadata.
//!
//! Two generic attributes are hodd's own. Restic keeps a generic attribute it does not know
//! when it reads a tree, where it drops an unknown node field. During a restore it prints one
//! warning per unknown key ("Found an unrecognized generic attribute in the repository ...
//! You may need to upgrade"), still applies the rest and does not count an error. So each key
//! is written only on a node that needs it: a snapshot with nothing to report restores
//! without the warning.
//!
//! - [`CONTENT_NOT_CAPTURED`]: the entry is recorded empty because its default file data or
//!   its directory children were not read ([`Unread`]). Its absence proves nothing: older
//!   hodd versions and restic do not write it. Never use a marked file to replace live
//!   content or a marked directory to decide which children to delete. Even an unmarked
//!   directory can lack excluded or unreadable children.
//! - [`EXTENDED_ATTRIBUTES`]: what the ordinary `extended_attributes` list cannot say
//!   ([`ExtendedAttributes::remainder`]).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hodd_repo::repofile::ExtendedAttribute;
use serde::Serialize;

/// The generic attribute on an entry recorded empty although its content was not read.
pub const CONTENT_NOT_CAPTURED: &str = "hodd.content_not_captured";
/// The generic attribute with the extended attribute facts restic's list has no place for.
pub const EXTENDED_ATTRIBUTES: &str = "hodd.extended_attributes";

/// Why an entry's content was not read. Its JSON is the value of [`CONTENT_NOT_CAPTURED`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
#[allow(dead_code, reason = "each platform produces some of the reasons")]
pub enum Unread {
    /// A recall attribute says that a storage provider may have to supply the data or the
    /// directory's entries, so reading it could download it.
    CloudPlaceholder,
    /// A reparse point hodd does not know how to read.
    UnsupportedReparseTag {
        #[serde(skip_serializing_if = "Option::is_none")]
        tag: Option<u32>,
    },
    UnknownFileType,
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CloudPlaceholder => f.write_str("cloud placeholder, recall attribute set"),
            Self::UnsupportedReparseTag { tag: Some(tag) } => {
                write!(f, "unsupported reparse tag {tag:#010x}")
            }
            Self::UnsupportedReparseTag { tag: None } => {
                f.write_str("unsupported reparse tag (none reported)")
            }
            Self::UnknownFileType => f.write_str("unknown file type"),
        }
    }
}

/// A problem met while collecting an entry's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "each platform raises some of the notes")]
pub enum MetadataNote {
    /// SeSecurityPrivilege is not held: no SACL for the rest of the walk.
    SaclDropped,
    /// Access to this entry's SACL was denied; its descriptor was read without it.
    SaclDenied,
    AccessDenied,
    SecurityDescriptor(String),
    /// The descriptor is recorded, but which of its permissions are inherited may be missing,
    /// and why.
    Inheritance(String),
    ExtendedAttributes(String),
    Timestamp(&'static str),
    /// The user or group name of an id that is not recorded, and why.
    OwnerName(String),
    /// No more owner names are looked up in this walk, and why.
    OwnerNamesStopped(String),
    /// Alternate data streams that are not backed up.
    Streams(String),
    /// The entry's only stream that is not backed up is the mark Windows puts on downloads.
    ZoneIdentifier(String),
    /// The entry may have alternate data streams, but they could not all be listed.
    StreamsUnchecked(String),
    /// The recall attribute that only the parent's listing shows could not be looked up for
    /// this backup root, and why.
    RecallUnchecked(String),
}

/// One Linux extended attribute or Windows EA as the system returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAttribute {
    pub name: Vec<u8>,
    /// The EA's flags byte. Always 0 on Linux.
    pub flags: u8,
    pub value: Vec<u8>,
}

/// The extended attributes collected for one entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtendedAttributes {
    pub list: Vec<RawAttribute>,
    /// The list, or a value, could not be read, so the entry may have more than `list`.
    pub incomplete: bool,
}

/// The value of [`EXTENDED_ATTRIBUTES`].
#[derive(Debug, Serialize)]
pub struct Remainder {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attributes: Vec<RemainderAttribute>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    incomplete: bool,
}

/// Names and values are base64, so no JSON encoder can change them.
#[derive(Debug, Serialize)]
struct RemainderAttribute {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    flags: Option<u8>,
    /// Absent where the ordinary list holds the attribute.
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

impl ExtendedAttributes {
    /// The attributes for the node's ordinary list, which stock restic restores.
    ///
    /// Restic writes a name that is not UTF-8 with replacement characters. Such a name can
    /// equal another attribute's real name and overwrite its value on restore, or grow past
    /// the length limit and fail the restore of the attributes after it. Those attributes are
    /// left out here and kept whole in [`Self::remainder`].
    pub fn ordinary(&self) -> Vec<ExtendedAttribute> {
        self.list
            .iter()
            .filter_map(|ea| {
                Some(ExtendedAttribute {
                    name: std::str::from_utf8(&ea.name).ok()?.to_owned(),
                    value: Some(ea.value.clone()),
                })
            })
            .collect()
    }

    /// What [`Self::ordinary`] cannot express: attributes whose names are not UTF-8, EA flags
    /// and a list known to be incomplete. `None` when there is nothing to add.
    pub fn remainder(&self) -> Option<Remainder> {
        let attributes: Vec<_> = self
            .list
            .iter()
            .filter_map(|ea| {
                let listed = std::str::from_utf8(&ea.name).is_ok();
                (!listed || ea.flags != 0).then(|| RemainderAttribute {
                    name: STANDARD.encode(&ea.name),
                    flags: (ea.flags != 0).then_some(ea.flags),
                    value: (!listed).then(|| STANDARD.encode(&ea.value)),
                })
            })
            .collect();
        (self.incomplete || !attributes.is_empty()).then_some(Remainder {
            attributes,
            incomplete: self.incomplete,
        })
    }

    /// One message for each attribute stock restic cannot restore as it was.
    pub fn restore_limits(&self) -> impl Iterator<Item = String> {
        self.list.iter().filter_map(|ea| {
            let name = ea.name.escape_ascii();
            if std::str::from_utf8(&ea.name).is_err() {
                Some(format!(
                    "`{name}`: the name is not UTF-8, so stock restic does not restore it. Its \
                     name and value are kept in the snapshot"
                ))
            } else if ea.flags != 0 {
                Some(format!(
                    "`{name}`: stock restic restores it without its flags {:#04x}, which are \
                     kept in the snapshot",
                    ea.flags
                ))
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(name: &[u8], flags: u8, value: &[u8]) -> RawAttribute {
        RawAttribute {
            name: name.to_vec(),
            flags,
            value: value.to_vec(),
        }
    }

    #[test]
    fn ordinary_attributes_need_no_remainder() {
        let eas = ExtendedAttributes {
            list: vec![raw(b"user.a", 0, b"1"), raw(b"user.empty", 0, b"")],
            incomplete: false,
        };
        assert!(eas.remainder().is_none());
        assert_eq!(eas.restore_limits().count(), 0);
        let ordinary = eas.ordinary();
        assert_eq!(ordinary[0].name, "user.a");
        assert_eq!(ordinary[1].value.as_deref(), Some(&[][..]));
    }

    #[test]
    fn unrepresentable_names_and_flags_are_kept_beside_the_list() -> anyhow::Result<()> {
        let eas = ExtendedAttributes {
            list: vec![
                raw(b"user.\xff", 0, b"first"),
                raw(b"user.\xfe", 0x80, b""),
                raw("user.\u{fffd}".as_bytes(), 0, b"genuine"),
                raw(b"A&B", 0x80, b"flagged"),
            ],
            incomplete: false,
        };
        let ordinary = eas.ordinary();
        assert_eq!(
            ordinary
                .iter()
                .map(|ea| (ea.name.as_str(), ea.value.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("user.\u{fffd}", Some(&b"genuine"[..])),
                ("A&B", Some(&b"flagged"[..])),
            ]
        );
        assert_eq!(
            serde_json::to_string(&eas.remainder())?,
            concat!(
                r#"{"attributes":[{"name":"dXNlci7/","value":"Zmlyc3Q="},"#,
                r#"{"name":"dXNlci7+","flags":128,"value":""},"#,
                r#"{"name":"QSZC","flags":128}]}"#,
            )
        );
        assert_eq!(eas.restore_limits().count(), 3);
        Ok(())
    }

    #[test]
    fn an_incomplete_list_says_so_even_when_empty() -> anyhow::Result<()> {
        let eas = ExtendedAttributes {
            list: Vec::new(),
            incomplete: true,
        };
        assert_eq!(
            serde_json::to_string(&eas.remainder())?,
            r#"{"incomplete":true}"#
        );
        Ok(())
    }

    #[test]
    fn unread_reasons_have_a_stable_encoding() -> anyhow::Result<()> {
        for (reason, json) in [
            (
                Unread::CloudPlaceholder,
                r#"{"reason":"cloud-placeholder"}"#,
            ),
            (
                Unread::UnsupportedReparseTag {
                    tag: Some(0xc000_0004),
                },
                r#"{"reason":"unsupported-reparse-tag","tag":3221225476}"#,
            ),
            (
                Unread::UnsupportedReparseTag { tag: None },
                r#"{"reason":"unsupported-reparse-tag"}"#,
            ),
            (Unread::UnknownFileType, r#"{"reason":"unknown-file-type"}"#),
        ] {
            assert_eq!(serde_json::to_string(&reason)?, json);
        }
        Ok(())
    }
}
