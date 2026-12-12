//! The `Id` type and related functions

use std::{fmt, ops::Deref, path::Path, str::FromStr};

use log::debug;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{
    FileType,
    error::{ErrorKind, RusticError},
    hex::{self, HexError},
};

pub(crate) mod constants {
    /// The length of the hash in bytes
    pub(crate) const LEN: usize = 32;
    /// The length of the hash in hexadecimal characters
    pub(crate) const HEX_LEN: usize = LEN * 2;
}

#[macro_export]
/// Generate newtypes for `Id`s identifying Repository files
macro_rules! define_new_id_struct {
    ($a:ident, $b: expr) => {
        #[doc = concat!("An Id identifying a ", stringify!($b))]
        #[derive(
            Debug,
            Clone,
            Copy,
            Default,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            serde::Serialize,
            serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $a($crate::Id);

        impl ::std::ops::Deref for $a {
            type Target = $crate::Id;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl ::std::fmt::Display for $a {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                ::std::fmt::Display::fmt(&self.0, f)
            }
        }

        impl ::std::convert::From<$crate::Id> for $a {
            fn from(id: $crate::Id) -> Self {
                Self(id)
            }
        }

        impl ::std::str::FromStr for $a {
            type Err = <$crate::Id as ::std::str::FromStr>::Err;

            fn from_str(s: &str) -> ::std::result::Result<Self, Self::Err> {
                s.parse().map(Self)
            }
        }

        impl $a {
            /// impl `into_inner`
            #[must_use]
            pub fn into_inner(self) -> $crate::Id {
                self.0
            }
        }
    };
}

/// `Id` is the hash id of an object.
///
/// It is being used to identify blobs or files saved in the repository.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(
    /// The actual hash
    [u8; constants::LEN],
);

/// Decodes a hexadecimal string of either case into exactly 32 bytes.
fn decode_hex(s: &str) -> Result<[u8; constants::LEN], HexError> {
    let mut out = [0_u8; constants::LEN];
    hex::decode_into(s, &mut out)?;
    Ok(out)
}

/// `Id` serializes as the newtype struct `Id` around its hex string, as the derive it
/// replaces did. JSON writes the bare string; formats that name newtypes (RON) keep `Id(..)`.
impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_newtype_struct("Id", self.to_hex().as_str())
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HexVisitor;

        impl<'de> de::Visitor<'de> for HexVisitor {
            type Value = Id;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 64 character hexadecimal string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Id, E> {
                decode_hex(v).map(Id).map_err(E::custom)
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Id, E> {
                let s = std::str::from_utf8(v).map_err(E::custom)?;
                self.visit_str(s)
            }

            fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Id, D::Error> {
                d.deserialize_str(Self)
            }
        }

        deserializer.deserialize_newtype_struct("Id", HexVisitor)
    }
}

impl fmt::Display for Id {
    /// Writes the first eight hexadecimal characters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex().as_str()[0..8])
    }
}

impl FromStr for Id {
    type Err = Box<RusticError>;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = decode_hex(s).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InvalidInput,
                "Failed to decode hex string `{value}` into Id. The value must be a valid hexadecimal string.",
                err
            )
            .attach_context("value", s)
        })?;

        Ok(Self(bytes))
    }
}

impl Id {
    /// Creates an `Id` from its 32 hash bytes.
    #[must_use]
    pub const fn new(bytes: [u8; constants::LEN]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw hash bytes.
    pub(crate) const fn as_bytes(&self) -> &[u8; constants::LEN] {
        &self.0
    }

    /// Parse ID ignoring (but logging) errors
    #[must_use]
    pub fn parse_some(name: &str, tpe: FileType) -> Option<Self> {
        name.parse()
            .inspect_err(|err| {
                debug!("ignoring {name} which is no ID while listing {tpe}: {err}");
            })
            .ok()
    }

    /// Generate a random `Id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot provide entropy.
    pub fn random() -> crate::RusticResult<Self> {
        let mut id = Self::default();
        crate::randomness::fill(&mut id.0)?;
        Ok(id)
    }

    /// Convert to [`HexId`].
    ///
    /// # Examples
    ///
    /// ```
    /// use hodd_repo::Id;
    ///
    /// let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".parse::<Id>().unwrap();
    ///
    /// assert_eq!(id.to_hex().as_str(), "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
    /// ```
    ///
    #[must_use]
    pub fn to_hex(self) -> HexId {
        let mut hex_id = HexId::EMPTY;
        for (pair, byte) in hex_id.0.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
            pair[0] = hex::DIGITS[usize::from(byte >> 4)];
            pair[1] = hex::DIGITS[usize::from(byte & 0x0f)];
        }
        hex_id
    }

    /// Returns the lowercase hexadecimal shard name for this id.
    #[must_use]
    pub fn shard(self) -> String {
        Self::shard_from_byte(self.0[0])
    }

    pub(crate) fn shard_from_byte(byte: u8) -> String {
        let digits = [
            hex::DIGITS[usize::from(byte >> 4)],
            hex::DIGITS[usize::from(byte & 0x0f)],
        ];
        digits.map(char::from).iter().collect()
    }

    /// Checks if the [`Id`] is zero
    ///
    /// # Examples
    ///
    /// ```
    /// use hodd_repo::Id;
    ///
    /// let id = "0000000000000000000000000000000000000000000000000000000000000000".parse::<Id>().unwrap();
    ///
    /// assert!(id.is_null());
    /// ```
    #[must_use]
    pub fn is_null(&self) -> bool {
        self == &Self::default()
    }
}

impl fmt::Debug for Id {
    /// Format the `Id` as a hexadecimal string
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", &*self.to_hex())
    }
}

/// An `Id` in hexadecimal format
#[derive(Copy, Clone, Debug)]
pub struct HexId([u8; constants::HEX_LEN]);

impl HexId {
    /// An empty [`HexId`]
    const EMPTY: Self = Self([b'0'; constants::HEX_LEN]);

    /// Get the string representation of a [`HexId`]
    ///
    /// # Panics
    ///
    /// * If the [`HexId`] is not a valid UTF-8 string
    #[must_use]
    pub fn as_str(&self) -> &str {
        // This is only ever filled with hex chars, which are ascii
        std::str::from_utf8(&self.0).unwrap()
    }
}

impl Deref for HexId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<Path> for HexId {
    fn as_ref(&self) -> &Path {
        self.as_str().as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOWER: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn hex_round_trip() {
        let id: Id = LOWER.parse().unwrap();
        assert_eq!(id.to_hex().as_str(), LOWER);
        assert_eq!(id.0[0], 0x01);
        assert_eq!(id.0[31], 0xef);
        assert_eq!(id.shard(), "01");
        assert_eq!(Id::shard_from_byte(0xab), "ab");
    }

    #[test]
    fn upper_case_is_accepted() {
        let upper: Id = LOWER.to_uppercase().parse().unwrap();
        assert_eq!(upper.to_hex().as_str(), LOWER);
    }

    #[test]
    fn invalid_hex_is_rejected() {
        assert!("".parse::<Id>().is_err());
        assert!(LOWER[1..].parse::<Id>().is_err());
        assert!(LOWER[2..].parse::<Id>().is_err());
        assert!(format!("{LOWER}00").parse::<Id>().is_err());
        assert!(format!("g{}", &LOWER[1..]).parse::<Id>().is_err());
        assert_eq!(decode_hex(&LOWER[1..]), Err(HexError::OddLength));
        assert_eq!(decode_hex(&LOWER[2..]), Err(HexError::InvalidLength));
        assert_eq!(
            decode_hex(&format!("{}z", &LOWER[1..])),
            Err(HexError::InvalidChar { c: 'z', index: 63 })
        );
    }

    #[test]
    fn serde_is_a_lowercase_hex_string() {
        let id: Id = LOWER.parse().unwrap();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{LOWER}\""));
        assert_eq!(serde_json::from_str::<Id>(&json).unwrap(), id);
        let upper = format!("\"{}\"", LOWER.to_uppercase());
        assert_eq!(serde_json::from_str::<Id>(&upper).unwrap(), id);
        assert!(serde_json::from_str::<Id>("\"abcd\"").is_err());
        assert!(serde_json::from_str::<Id>("5").is_err());
    }

    #[test]
    fn display_is_the_first_eight_characters() {
        let id: Id = LOWER.parse().unwrap();
        assert_eq!(id.to_string(), "01234567");
        assert_eq!(format!("{id:?}"), LOWER);
        assert_eq!(Id::new(id.0), id);
    }

    #[test]
    fn newtype_forwards_to_id() {
        crate::define_new_id_struct!(TestId, "test");
        let id: TestId = LOWER.parse().unwrap();
        assert_eq!(id.to_string(), "01234567");
        assert_eq!(*id, LOWER.parse::<Id>().unwrap());
        assert_eq!(TestId::from(*id), id);
        assert_eq!(id.into_inner(), *id);
        assert!("xyz".parse::<TestId>().is_err());
    }

    #[test]
    fn enum_display_names() {
        assert_eq!(FileType::Config.to_string(), "Config");
        assert_eq!(FileType::Snapshot.to_string(), "Snapshot");
        assert_eq!(crate::BlobType::Tree.to_string(), "Tree");
        assert_eq!(crate::BlobType::Data.to_string(), "Data");
    }
}
