//! Lowercase hexadecimal encoding and case-sensitive or case-insensitive decoding.

use std::fmt;

/// Why a hexadecimal string could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HexError {
    /// The string has an odd number of characters.
    OddLength,
    /// The string does not decode to the expected number of bytes.
    InvalidLength,
    /// A character is not a hexadecimal digit.
    InvalidChar {
        /// The offending character.
        c: char,
        /// Its byte index in the string.
        index: usize,
    },
}

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OddLength => f.write_str("odd number of digits"),
            Self::InvalidLength => f.write_str("invalid string length"),
            Self::InvalidChar { c, index } => {
                write!(f, "invalid character {c:?} at position {index}")
            }
        }
    }
}

impl std::error::Error for HexError {}

/// The lowercase hexadecimal digits.
const DIGITS: &[u8; 16] = b"0123456789abcdef";

/// What a value table holds for a byte that is no digit.
const INVALID: u8 = 0xff;

/// The value of every byte as a hexadecimal digit, [`INVALID`] for the others.
///
/// Loading a repository index decodes an id for every blob. Decoding by table instead of
/// matching each character took about a quarter off the time to parse an index file.
const fn values(allow_uppercase: bool) -> [u8; 256] {
    let mut values = [INVALID; 256];
    let mut value = 0;
    while value < 16 {
        let digit = DIGITS[value as usize];
        values[digit as usize] = value;
        if allow_uppercase {
            values[digit.to_ascii_uppercase() as usize] = value;
        }
        value += 1;
    }
    values
}

static LOWER: [u8; 256] = values(false);
static EITHER_CASE: [u8; 256] = values(true);

/// Decodes `s`, of either case, into exactly `out.len()` bytes. On an error the content of
/// `out` is unspecified.
pub(crate) fn decode_into(s: &str, out: &mut [u8]) -> Result<(), HexError> {
    decode_with(s, out, &EITHER_CASE)
}

/// Decodes lowercase hexadecimal into exactly `out.len()` bytes.
///
/// # Errors
///
/// Returns an error for a length mismatch or a character outside `0-9a-f`. The content of
/// `out` is then unspecified.
pub fn decode_into_lower(s: &str, out: &mut [u8]) -> Result<(), HexError> {
    decode_with(s, out, &LOWER)
}

fn decode_with(s: &str, out: &mut [u8], values: &[u8; 256]) -> Result<(), HexError> {
    if s.len() % 2 != 0 {
        return Err(HexError::OddLength);
    }
    if s.len() / 2 != out.len() {
        return Err(HexError::InvalidLength);
    }
    let mut seen = 0;
    for (byte, pair) in out.iter_mut().zip(s.as_bytes().as_chunks::<2>().0) {
        let [high, low] = pair.map(|digit| values[usize::from(digit)]);
        seen |= high | low;
        *byte = high << 4 | low;
    }
    // Digits have values below 16, so only `INVALID` sets a high bit.
    if seen > 0x0f
        && let Some((index, c)) = s
            .char_indices()
            .find(|(_, c)| !u8::try_from(*c).is_ok_and(|c| values[usize::from(c)] != INVALID))
    {
        return Err(HexError::InvalidChar { c, index });
    }
    Ok(())
}

/// Decodes `s`, of either case, into bytes.
#[cfg(test)]
pub(crate) fn decode(s: &str) -> Result<Vec<u8>, HexError> {
    let mut out = vec![0; s.len() / 2];
    decode_into(s, &mut out)?;
    Ok(out)
}

/// Encodes `bytes` as lowercase hexadecimal.
pub(crate) fn encode(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = vec![0; bytes.len() * 2];
    encode_into(bytes, &mut out);
    String::from_utf8(out).expect("hexadecimal digits are ASCII")
}

/// Encodes lowercase hexadecimal into a buffer with two slots per input byte.
pub(crate) fn encode_into(bytes: &[u8], out: &mut [u8]) {
    assert_eq!(out.len(), bytes.len() * 2);
    for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        pair[0] = DIGITS[usize::from(byte >> 4)];
        pair[1] = DIGITS[usize::from(byte & 0x0f)];
    }
}

#[cfg(test)]
mod tests {
    use super::{HexError, decode, decode_into_lower, encode};

    #[test]
    fn round_trips_and_rejects_bad_input() -> Result<(), HexError> {
        assert_eq!(encode([0x01, 0xab, 0xff]), "01abff");
        assert_eq!(decode("01ABff")?, [0x01, 0xab, 0xff]);
        assert_eq!(decode("abc"), Err(HexError::OddLength));
        assert_eq!(
            decode("0g"),
            Err(HexError::InvalidChar { c: 'g', index: 1 })
        );
        // The first bad character is named whole, at its byte index.
        for (text, c, index) in [
            ("00gg1z", 'g', 2),
            ("0\u{e9}f", '\u{e9}', 1),
            ("a\u{20ac}", '\u{20ac}', 1),
        ] {
            assert_eq!(decode(text), Err(HexError::InvalidChar { c, index }));
        }
        let mut out = [0; 2];
        decode_into_lower("09af", &mut out)?;
        assert_eq!(out, [0x09, 0xaf]);
        assert_eq!(
            decode_into_lower("09aF", &mut out),
            Err(HexError::InvalidChar { c: 'F', index: 3 })
        );
        for byte in 0..=u8::MAX {
            let c = char::from(byte);
            if c.is_ascii() {
                let digit = c.to_digit(16).and_then(|d| u8::try_from(d).ok());
                assert_eq!(
                    decode(&format!("0{c}")).ok(),
                    digit.map(|d| vec![d]),
                    "{c:?}"
                );
            }
        }
        Ok(())
    }
}
