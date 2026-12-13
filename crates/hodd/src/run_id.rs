//! Canonical run identifiers.

use std::{fmt, str::FromStr};

/// A 128-bit identifier with canonical lowercase UUID text.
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
#[error("expected a lowercase hyphenated run ID")]
pub(crate) struct ParseRunIdError;

impl FromStr for RunId {
    type Err = ParseRunIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 36 {
            return Err(ParseRunIdError);
        }
        let mut bytes = [0; 16];
        let mut digits = 0;
        for (index, ch) in text.bytes().enumerate() {
            if matches!(index, 8 | 13 | 18 | 23) {
                if ch != b'-' {
                    return Err(ParseRunIdError);
                }
                continue;
            }
            let nibble = match ch {
                b'0'..=b'9' => ch - b'0',
                b'a'..=b'f' => ch - b'a' + 10,
                _ => return Err(ParseRunIdError),
            };
            bytes[digits / 2] = (bytes[digits / 2] << 4) | nibble;
            digits += 1;
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::RunId;

    #[test]
    fn run_ids_use_canonical_text() -> anyhow::Result<()> {
        let canonical = "01234567-89ab-4def-8123-456789abcdef";
        assert_eq!(canonical.parse::<RunId>()?.to_string(), canonical);
        for invalid in [
            "0123456789ab4def8123456789abcdef",
            "01234567-89AB-4def-8123-456789abcdef",
            "01234567_89ab-4def-8123-456789abcdef",
        ] {
            assert!(invalid.parse::<RunId>().is_err());
        }

        let id = RunId::random()?;
        assert_eq!(id.0[6] >> 4, 4);
        assert_eq!(id.0[8] >> 6, 2);
        assert_eq!(id.to_string().parse::<RunId>()?, id);
        Ok(())
    }
}
