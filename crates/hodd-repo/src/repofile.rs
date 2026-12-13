use std::{borrow::Cow, ops::Deref, str::FromStr};

use jiff::{
    Timestamp, ZonedDateTime,
    civil::Time,
    fmt::temporal::{DateTimePrinter, Pieces},
    tz::TimeZone,
};
use serde::{Deserialize, Deserializer, Serialize, de, de::DeserializeOwned};

pub(crate) mod configfile;
pub(crate) mod indexfile;
pub(crate) mod keyfile;
pub(crate) mod packfile;
pub(crate) mod snapshotfile;

/// Marker trait for repository files which are stored as JSON
pub trait RepoFile: Serialize + DeserializeOwned + Sized + Send + Sync + 'static {
    /// The [`FileType`] associated with the repository file
    const TYPE: FileType;
    /// Indicate whether the files are stored encrypted
    const ENCRYPTED: bool = true;
    /// The Id type associated with the repository file
    type Id: RepoId;
}

/// Marker trait for Ids which identify repository files
pub trait RepoId: Deref<Target = Id> + From<Id> + Sized + Copy + Send + Sync + 'static {
    /// The [`FileType`] associated with Id type
    const TYPE: FileType;
}

#[macro_export]
/// Generate newtypes for `Id`s identifying Repository files
macro_rules! impl_repoid {
    ($a:ident, $b: expr) => {
        $crate::define_new_id_struct!($a, concat!("repository file of type", stringify!($b)));
        impl $crate::repofile::RepoId for $a {
            const TYPE: FileType = $b;
        }
    };
}

#[macro_export]
/// Generate newtypes for `Id`s identifying Repository files implementing `RepoFile`
macro_rules! impl_repofile {
    ($a:ident, $b: expr, $c: ty) => {
        $crate::impl_repoid!($a, $b);
        impl RepoFile for $c {
            const TYPE: FileType = $b;
            type Id = $a;
        }
    };
}

/// helper struct for serializing and deserializing
///
/// This is used in order to stay compatible with the restic repository format.
/// Its methods also support parsing and printing timestamps directly.
#[derive(Debug, Clone, Copy)]
pub struct RusticTime;

impl RusticTime {
    /// best-effort parsing of a string into a `ZonedDateTime`.
    ///
    /// # Errors
    pub fn parse(
        s: &str,
        default_time: Time,
        default_zone: TimeZone,
    ) -> Result<ZonedDateTime, jiff::Error> {
        if let Ok(zoned) = ZonedDateTime::from_str(s) {
            return Ok(zoned);
        }
        let pieces = Pieces::parse(&s)?;
        let time = pieces.time().unwrap_or(default_time);
        let dt = pieces.date().to_datetime(time);
        let zone = pieces.to_time_zone()?.unwrap_or_else(|| {
            pieces
                .to_numeric_offset()
                .map_or(default_zone, TimeZone::fixed)
        });
        dt.to_zoned_datetime(zone)
    }

    /// Best-effort parsing of a string into a `ZonedDateTime`.
    ///
    /// Uses 00:00 if no time is given and UTC if no zone is given.
    ///
    /// # Errors
    pub fn parse_utc(s: &str) -> Result<ZonedDateTime, jiff::Error> {
        Self::parse(s, Time::MIN, TimeZone::UTC)
    }

    /// Display a `ZonedDateTime` in a restic-compatible way, i.e. with offset, but without timezone
    #[must_use]
    pub fn to_string(source: &ZonedDateTime) -> String {
        DateTimePrinter::new().timestamp_with_offset_to_string(&source.timestamp(), source.offset())
    }
}

impl RusticTime {
    pub(crate) fn serialize<S: serde::Serializer>(
        source: &ZonedDateTime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&Self::to_string(source))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ZonedDateTime, D::Error> {
        let value = Cow::<str>::deserialize(deserializer)?;
        Self::parse_utc(&value).map_err(de::Error::custom)
    }
}

/// Restic uses standard base64. Write padding and accept input with or without it.
pub(crate) mod base64_bytes {
    use super::{Cow, Deserialize, Deserializer, de};
    use base64::Engine as _;

    const ENGINE: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );

    pub(crate) fn serialize<S: serde::Serializer>(
        bytes: &[u8],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&ENGINE.encode(bytes))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let value = Cow::<str>::deserialize(deserializer)?;
        ENGINE.decode(value.as_bytes()).map_err(de::Error::custom)
    }
}

mod timestamp {
    use jiff::Timestamp;

    // UTC keeps tree IDs independent of the host time zone and preserves the instant.
    pub(super) fn serialize<S: serde::Serializer>(
        value: &Timestamp,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
}

mod span {
    use super::{Cow, Deserialize, Deserializer, de};
    use jiff::Span;

    pub(super) fn serialize<S: serde::Serializer>(
        value: &Span,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Span, D::Error> {
        Cow::<str>::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

// Apply the field's wire adapter only to present values. Serde handles JSON null.
macro_rules! optional_adapter {
    ($name:ident, $t:ty, $serialize:literal, $deserialize:literal) => {
        pub(crate) mod $name {
            use super::*;

            #[derive(Serialize)]
            struct Borrowed<'a>(#[serde(serialize_with = $serialize)] &'a $t);

            #[derive(Deserialize)]
            struct Owned(#[serde(deserialize_with = $deserialize)] $t);

            #[allow(clippy::ref_option)] // Serde passes a reference to the field.
            pub(crate) fn serialize<S: serde::Serializer>(
                value: &Option<$t>,
                serializer: S,
            ) -> Result<S::Ok, S::Error> {
                value.as_ref().map(Borrowed).serialize(serializer)
            }

            pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
            ) -> Result<Option<$t>, D::Error> {
                Ok(Option::<Owned>::deserialize(deserializer)?.map(|value| value.0))
            }
        }
    };
}

optional_adapter!(
    optional_base64,
    Vec<u8>,
    "base64_bytes::serialize",
    "base64_bytes::deserialize"
);
optional_adapter!(
    optional_timestamp,
    Timestamp,
    "timestamp::serialize",
    "Timestamp::deserialize"
);
optional_adapter!(
    optional_zoned_time,
    ZonedDateTime,
    "RusticTime::serialize",
    "RusticTime::deserialize"
);
optional_adapter!(
    optional_span,
    jiff::Span,
    "span::serialize",
    "span::deserialize"
);

// Part of public API
use crate::Id;

pub use {
    crate::{
        backend::{
            ALL_FILE_TYPES, FileType,
            node::{ExtendedAttribute, Metadata, Node, NodeType},
        },
        blob::{ALL_BLOB_TYPES, BlobType, tree::Tree},
    },
    configfile::{Chunker, ConfigFile, RepoConfig},
    indexfile::{IndexBlob, IndexFile, IndexId, IndexPack},
    keyfile::{KeyFile, KeyId, MasterKey},
    packfile::{HeaderEntry, PackHeaderLength, PackHeaderRef, PackId},
    snapshotfile::{DeleteOption, SnapshotFile, SnapshotId, SnapshotSummary, StringList},
};
