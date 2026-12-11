use aes256ctr_poly1305aes::{
    Aes256CtrPoly1305Aes,
    aead::{self, Aead, AeadInPlace},
};
use rand::{Rng, rng};

use crate::{
    crypto::{CryptoKey, NONCE_LEN, OVERHEAD},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
};

pub(crate) mod secret;

use secret::Secret;

pub(crate) type Nonce = aead::Nonce<Aes256CtrPoly1305Aes>;
pub(crate) type AeadKey = aes256ctr_poly1305aes::Key;

/// Why `data` cannot be a ciphertext of this scheme whatever the key: shorter than nonce and
/// MAC, or an all-zero nonce, both of which restic refuses before trying a key.
pub(crate) fn framing_problem(data: &[u8]) -> Option<&'static str> {
    if data.len() < OVERHEAD as usize {
        Some("is shorter than its nonce and MAC")
    } else if data[..NONCE_LEN as usize].iter().all(|b| *b == 0) {
        Some("has an all-zero nonce")
    } else {
        None
    }
}

/// The `Key` is used to encrypt/MAC and check/decrypt data.
///
/// It is a 64 byte key that is used to derive the AES256 encryption key and the numbers `k` and `r` used in the `Poly1305AES` MAC.
///
/// The first 32 bytes are used for the AES256 encryption.
///
/// The next 16 bytes are used for the number `k` of `Poly1305AES`.
///
/// The last 16 bytes are used for the number `r` of `Poly1305AES`.
///
#[derive(Clone, Debug, Copy)]
pub struct Key(Secret<AeadKey>);

impl Key {
    /// Create a new random [`Key`] using a suitable entropy source.
    #[must_use]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let mut key = AeadKey::default();
        rng().fill_bytes(&mut key);
        Self(Secret(key))
    }

    /// Create a new [`Key`] from a slice.
    ///
    /// # Arguments
    ///
    /// * `key` - The slice to create the [`Key`] from.
    #[must_use]
    pub fn from_slice(key: &[u8]) -> Self {
        Self(Secret(*AeadKey::from_slice(key)))
    }

    /// Create a new [`Key`] from the AES key and numbers `k` and `r` for `Poly1305AES`.
    ///
    /// # Arguments
    ///
    /// * `encrypt` - The AES key.
    /// * `k` - The number k for `Poly1305AES`.
    /// * `r` - The number r for `Poly1305AES`.
    #[must_use]
    pub fn from_keys(encrypt: &[u8], k: &[u8], r: &[u8]) -> Self {
        let mut key = AeadKey::default();
        key[0..32].copy_from_slice(encrypt);
        key[32..48].copy_from_slice(k);
        key[48..64].copy_from_slice(r);

        Self(Secret(key))
    }

    /// The 64 key bytes in a buffer wiped on drop.
    #[must_use]
    pub(crate) fn bytes(&self) -> zeroize::Zeroizing<[u8; 64]> {
        let mut out = zeroize::Zeroizing::new([0u8; 64]);
        out.copy_from_slice(self.0.0.as_slice());
        out
    }

    /// The key from its 64 bytes, or why they are not a valid key: none of the AES key,
    /// MAC `k` or MAC `r` may be all zero (restic's validity rule, as for key files).
    pub(crate) fn from_bytes_checked(bytes: &[u8; 64]) -> Result<Self, String> {
        let parts = [
            ("encryption key", &bytes[0..32]),
            ("MAC k", &bytes[32..48]),
            ("MAC r", &bytes[48..64]),
        ];
        for (name, part) in parts {
            if part.iter().all(|b| *b == 0) {
                return Err(format!("has an all-zero {name}"));
            }
        }
        Ok(Self::from_slice(bytes))
    }

    /// Returns the AES key and numbers `k`and `r` for `Poly1305AES`.
    #[must_use]
    pub fn to_keys(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut encrypt = vec![0; 32];
        let mut k = vec![0; 16];
        let mut r = vec![0; 16];
        let Secret(key) = &self.0;
        encrypt[0..32].copy_from_slice(&key[0..32]);
        k[0..16].copy_from_slice(&key[32..48]);
        r[0..16].copy_from_slice(&key[48..64]);

        (encrypt, k, r)
    }
}

impl CryptoKey for Key {
    /// Returns the decrypted data from the given encrypted/MACed data.
    ///
    /// # Arguments
    ///
    /// * `data` - The encrypted/MACed data.
    ///
    /// # Errors
    ///
    /// * If the MAC couldn't be checked.
    fn decrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        if data.len() < NONCE_LEN as usize {
            return Err(RusticError::new(
                ErrorKind::Cryptography,
                "Data is too short to contain a nonce, cannot decrypt.",
            ));
        }

        let nonce = Nonce::from_slice(&data[..NONCE_LEN as usize]);
        let Secret(key) = &self.0;
        Aes256CtrPoly1305Aes::new(key)
            .decrypt(nonce, &data[NONCE_LEN as usize..])
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Cryptography,
                    "Data decryption failed, MAC check failed.",
                    err,
                )
                .attach_context("nonce", format!("{nonce:?}"))
                .attach_error_code(ErrorCode::AuthenticationFailed)
            })
    }

    /// Returns the encrypted+MACed data from the given data.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to encrypt.
    ///
    /// # Errors
    ///
    /// * If the data could not be encrypted.
    fn encrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        let mut nonce = Nonce::default();
        rng().fill_bytes(&mut nonce);

        let mut res = Vec::with_capacity(data.len().saturating_add(OVERHEAD as usize));
        res.extend_from_slice(&nonce);
        res.extend_from_slice(data);
        let Secret(key) = &self.0;
        let tag = Aes256CtrPoly1305Aes::new(key)
            .encrypt_in_place_detached(&nonce, &[], &mut res[NONCE_LEN as usize..])
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Cryptography, "Data encryption failed.", err)
                    .attach_context("nonce", format!("{nonce:?}"))
            })?;
        res.extend_from_slice(&tag);
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_debug_redacts_bytes() {
        let key = Key::from_slice(&[42; 64]);
        assert_eq!(format!("{key:?}"), "Key([redacted])");
    }

    #[test]
    fn encrypt_decrypt_hello() {
        let key = Key::new();
        let data: Vec<u8> = b"Hello!".to_vec();
        let enc = key.encrypt_data(&data).unwrap();
        let dec = key.decrypt_data(&enc).unwrap();
        assert_eq!(data, dec);
    }

    #[test]
    fn encrypt_decrypt_empty() {
        let key = Key::new();
        let data = Vec::<u8>::new();
        let enc = key.encrypt_data(&data).unwrap();
        let dec = key.decrypt_data(&enc).unwrap();
        assert_eq!(data, dec);
    }

    #[test]
    fn decrypt_empty() {
        let key = Key::new();
        let data = Vec::<u8>::new();
        let res = key.decrypt_data(&data);
        assert!(res.is_err());
    }
}
