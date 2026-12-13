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

/// The value of one lowercase hexadecimal digit.
const fn value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Decodes `s`, of either case, into exactly `out.len()` bytes.
pub(crate) fn decode_into(s: &str, out: &mut [u8]) -> Result<(), HexError> {
    decode_into_with_case(s, out, true)
}

/// Decodes lowercase hexadecimal into exactly `out.len()` bytes.
///
/// # Errors
///
/// Returns an error for a length mismatch or a character outside `0-9a-f`.
pub fn decode_into_lower(s: &str, out: &mut [u8]) -> Result<(), HexError> {
    decode_into_with_case(s, out, false)
}

fn decode_into_with_case(s: &str, out: &mut [u8], allow_uppercase: bool) -> Result<(), HexError> {
    if s.len() % 2 != 0 {
        return Err(HexError::OddLength);
    }
    if s.len() / 2 != out.len() {
        return Err(HexError::InvalidLength);
    }
    let mut digits = s.char_indices();
    for byte in out {
        let mut pair = [0_u8; 2];
        for slot in &mut pair {
            let (index, c) = digits.next().ok_or(HexError::InvalidLength)?;
            *slot = u8::try_from(c)
                .ok()
                .and_then(|digit| {
                    value(if allow_uppercase {
                        digit.to_ascii_lowercase()
                    } else {
                        digit
                    })
                })
                .ok_or(HexError::InvalidChar { c, index })?;
        }
        *byte = pair[0] << 4 | pair[1];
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
    use super::{HexError, decode, encode};

    #[test]
    fn round_trips_and_rejects_bad_input() -> Result<(), HexError> {
        assert_eq!(encode([0x01, 0xab, 0xff]), "01abff");
        assert_eq!(decode("01ABff")?, [0x01, 0xab, 0xff]);
        assert_eq!(decode("abc"), Err(HexError::OddLength));
        assert_eq!(
            decode("0g"),
            Err(HexError::InvalidChar { c: 'g', index: 1 })
        );
        Ok(())
    }
}
