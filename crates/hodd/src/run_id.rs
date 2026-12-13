//! Canonical run identifiers.

use std::{ffi::OsStr, fmt, str::FromStr};

use hodd_repo::hex::decode_into_lower;

/// A version 4 UUID with the RFC variant and canonical lowercase text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RunId([u8; 16]);

impl RunId {
    /// Generate an identifier with UUID version 4 and RFC variant bits.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot provide entropy.
    pub(crate) fn random() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(Self(bytes))
    }

    /// Whether an entry in the runs directory has a canonical run directory name.
    pub(crate) fn is_run_dir_name(name: &OsStr) -> bool {
        name.to_str()
            .is_some_and(|text| text.parse::<Self>().is_ok())
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// The input is outside the canonical run ID text format.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("expected a lowercase hyphenated version 4 UUID with the RFC variant")]
pub(crate) struct ParseRunIdError;

impl FromStr for RunId {
    type Err = ParseRunIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0; 16];
        let mut groups = text.split('-');
        for range in [0..4, 4..6, 6..8, 8..10, 10..16] {
            let group = groups.next().ok_or(ParseRunIdError)?;
            decode_into_lower(group, &mut bytes[range]).map_err(|_| ParseRunIdError)?;
        }
        if groups.next().is_some() || bytes[6] >> 4 != 4 || bytes[8] >> 6 != 2 {
            return Err(ParseRunIdError);
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::RunId;

    #[test]
    fn run_ids_use_canonical_text() -> anyhow::Result<()> {
        let canonical = "01234567-89ab-4def-8123-456789abcdef";
        assert_eq!(canonical.parse::<RunId>()?.to_string(), canonical);
        assert!(RunId::is_run_dir_name(OsStr::new(canonical)));
        for invalid in [
            "0123456789ab4def8123456789abcdef",
            "01234567-89AB-4def-8123-456789abcdef",
            "01234567_89ab-4def-8123-456789abcdef",
            "01234567-89ab-4def-8123-456789abcdef-",
            "01234567-89ab-1def-8123-456789abcdef",
            "01234567-89ab-7def-8123-456789abcdef",
            "01234567-89ab-4def-c123-456789abcdef",
        ] {
            assert!(invalid.parse::<RunId>().is_err());
            assert!(!RunId::is_run_dir_name(OsStr::new(invalid)));
        }

        let id = RunId::random()?;
        assert_eq!(id.0[6] >> 4, 4);
        assert_eq!(id.0[8] >> 6, 2);
        assert_eq!(id.to_string().parse::<RunId>()?, id);
        Ok(())
    }
}
