//! Operating system randomness and canonical run identifiers.

use std::{fmt, str::FromStr};

use crate::error::{ErrorKind, RusticError, RusticResult};

pub(crate) fn fill(bytes: &mut [u8]) -> RusticResult<()> {
    getrandom::fill(bytes).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Cryptography,
            "Could not obtain operating system randomness.",
            err,
        )
    })
}

/// A 128-bit identifier with canonical lowercase UUID text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunId([u8; 16]);

impl RunId {
    /// Generate an identifier with UUID version 4 and RFC variant bits.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot provide entropy.
    pub fn random() -> RusticResult<Self> {
        let mut bytes = [0; 16];
        fill(&mut bytes)?;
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
pub struct ParseRunIdError;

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

/// `SplitMix64` with a fixed byte order for reproducible chunk fixtures.
#[cfg(test)]
pub(crate) fn fill_seeded(mut state: u64, bytes: &mut [u8]) {
    for chunk in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
    }
}

/// Exercises arbitrary byte vectors over the full 16-bit length range.
#[cfg(test)]
pub(crate) fn check_byte_cases(
    mut check: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    let all_bytes: Vec<_> = (0..=u8::MAX).collect();
    for bytes in [
        b"".as_slice(),
        b"\0",
        b"\xff",
        b"\x7f\xc0\x80\xf4\x90\x80\x80\xe2\x82",
        "a/\u{00df}/\u{2764}/\u{1f4af}".as_bytes(),
        &all_bytes,
    ] {
        check(bytes).with_context(|| format!("edge case {bytes:?}"))?;
    }
    for (seed, len) in [
        (0, 1),
        (1, 63),
        (2, 64),
        (3, 65),
        (4, 4095),
        (5, 4096),
        (6, 4097),
        (7, 65535),
    ]
    .into_iter()
    .chain((8..520).map(|seed| {
        let mut len = [0; 2];
        fill_seeded(!seed, &mut len);
        (seed, usize::from(u16::from_le_bytes(len)))
    })) {
        let mut bytes = vec![0; len];
        fill_seeded(seed, &mut bytes);
        match catch_unwind(AssertUnwindSafe(|| check(&bytes))) {
            Ok(result) => result.with_context(|| format!("seed {seed}, length {len}"))?,
            Err(panic) => {
                eprintln!("seed {seed}, length {len}");
                resume_unwind(panic);
            }
        }
    }
    Ok(())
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
