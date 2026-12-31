use std::{collections::TryReserveError, mem, sync::Arc};

use aes::{
    Aes128Enc, Aes256Enc,
    cipher::{BlockCipherEncrypt, KeyInit as _, KeyIvInit, StreamCipher},
};
use ctr::Ctr128BE;
use poly1305::Poly1305;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::{
    crypto::{CryptoKey, MAC_LEN, MASTER_KEY_LEN, MasterKeyBytes, NONCE_LEN, OVERHEAD, Secret},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    hex,
};

pub(crate) mod secret;

pub(crate) type Nonce = [u8; 16];
type Tag = [u8; 16];
type BoxedError = Box<dyn std::error::Error + Send + Sync>;

/// AES-256-CTR as Go's `cipher.NewCTR` does it: the whole 16 byte IV is a big-endian
/// counter, so a carry out of the low 64 bits reaches the high ones. (`Ctr64BE`, which the
/// old `aes256ctr_poly1305aes` crate used, drops that carry and would diverge from restic.)
type Aes256Ctr = Ctr128BE<Aes256Enc>;

/// Restic's Poly1305-AES: the one-time key is `r || AES-128_k(nonce)`. The `poly1305` crate
/// clamps `r` itself, as the algorithm requires, so `r` is passed through as stored.
fn poly1305_aes(k: &[u8], r: &[u8], nonce: &Nonce) -> Result<Poly1305, BoxedError> {
    let mut mac_key = Zeroizing::new([0u8; 32]);
    let (polynomial, pad) = mac_key.split_at_mut(16);
    polynomial.copy_from_slice(r);
    pad.copy_from_slice(nonce);
    Aes128Enc::new_from_slice(k)?.encrypt_block(pad.try_into()?);

    Ok(Poly1305::new_from_slice(mac_key.as_slice())?)
}

/// Encrypts `buf` in place and returns the tag over the ciphertext.
fn seal_detached(key: &MasterKeyBytes, nonce: &Nonce, buf: &mut [u8]) -> Result<Tag, BoxedError> {
    Aes256Ctr::new_from_slices(&key[..32], nonce)?.try_apply_keystream(buf)?;
    let mac = poly1305_aes(&key[32..48], &key[48..], nonce)?;
    let mut tag = [0u8; 16];
    tag.copy_from_slice(mac.compute_unpadded(buf).as_slice());
    Ok(tag)
}

/// Verifies `tag` over the ciphertext `buf` in constant time, and only then decrypts it in
/// place.
fn open_detached(
    key: &MasterKeyBytes,
    nonce: &Nonce,
    buf: &mut [u8],
    tag: &[u8],
) -> Result<(), BoxedError> {
    let mac = poly1305_aes(&key[32..48], &key[48..], nonce)?;
    let expected = mac.compute_unpadded(buf);
    if !bool::from(expected.as_slice().ct_eq(tag)) {
        return Err("MAC mismatch".into());
    }
    Aes256Ctr::new_from_slices(&key[..32], nonce)?.try_apply_keystream(buf)?;
    Ok(())
}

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
/// Cloning a key shares its allocation. The last owner wipes it in place.
#[derive(Clone, Debug)]
pub struct Key(Arc<Secret<Zeroizing<MasterKeyBytes>>>);

impl Key {
    /// Create a new random [`Key`] using the operating system's entropy source.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot provide entropy.
    pub(crate) fn new() -> RusticResult<Self> {
        let mut key = Self::zeroed();
        crate::randomness::fill(key.fresh_bytes())?;
        Ok(key)
    }

    /// Copy master key bytes into a shared zeroizing allocation.
    #[must_use]
    pub(crate) fn from_bytes(key: &MasterKeyBytes) -> Self {
        let mut out = Self::zeroed();
        out.fresh_bytes().copy_from_slice(key);
        out
    }

    /// Create a new [`Key`] from the AES key and numbers `k` and `r` for `Poly1305AES`.
    ///
    /// # Arguments
    ///
    /// * `encrypt` - The AES key.
    /// * `k` - The number k for `Poly1305AES`.
    /// * `r` - The number r for `Poly1305AES`.
    #[must_use]
    pub(crate) fn from_keys(encrypt: &[u8; 32], k: &[u8; 16], r: &[u8; 16]) -> Self {
        let mut key = Self::zeroed();
        let bytes = key.fresh_bytes();
        bytes[..32].copy_from_slice(encrypt);
        bytes[32..48].copy_from_slice(k);
        bytes[48..].copy_from_slice(r);
        key
    }

    fn zeroed() -> Self {
        Self(Arc::new(Secret(Zeroizing::new([0; MASTER_KEY_LEN]))))
    }

    fn fresh_bytes(&mut self) -> &mut MasterKeyBytes {
        &mut Arc::get_mut(&mut self.0)
            .expect("fresh key has one owner")
            .0
    }

    /// Derive directly into the final key allocation.
    pub(crate) fn derive(
        password: &[u8],
        salt: &[u8],
        params: hodd_scrypt::Params,
    ) -> Result<Self, TryReserveError> {
        let mut key = Self::zeroed();
        hodd_scrypt::derive(password, salt, params, key.fresh_bytes())?;
        Ok(key)
    }

    fn bytes(&self) -> &MasterKeyBytes {
        self.0.expose()
    }

    /// Copy the key into the caller's zeroizing buffer for process transfer.
    pub fn copy_bytes_to(&self, out: &mut Zeroizing<MasterKeyBytes>) {
        out.copy_from_slice(self.bytes());
    }

    /// Check restic's validity rule: none of the AES key, MAC `k` or MAC `r`
    /// may be all zero.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let (encrypt, k, r) = self.to_keys();
        let parts = [("encryption key", encrypt), ("MAC k", k), ("MAC r", r)];
        for (name, part) in parts {
            if part.iter().all(|b| *b == 0) {
                return Err(format!("has an all-zero {name}"));
            }
        }
        Ok(())
    }

    /// Borrow the AES key and numbers `k` and `r` for `Poly1305AES`.
    pub(crate) fn to_keys(&self) -> (&[u8], &[u8], &[u8]) {
        let key = self.bytes();
        (&key[..32], &key[32..48], &key[48..])
    }

    /// Decrypt plaintext containing secrets, such as a key-file payload.
    ///
    /// The returned buffer is wiped on drop. Keep it wrapped while using the plaintext.
    ///
    /// # Arguments
    ///
    /// * `data` - The encrypted/MACed data.
    ///
    /// # Errors
    ///
    /// * If the MAC couldn't be checked.
    pub(crate) fn decrypt_secret(&self, data: &[u8]) -> RusticResult<Zeroizing<Vec<u8>>> {
        let Some((nonce, rest)) = data.split_first_chunk::<{ NONCE_LEN as usize }>() else {
            return Err(RusticError::new(
                ErrorKind::Cryptography,
                "Data is too short to contain a nonce, cannot decrypt.",
            ));
        };

        let fail = |err: BoxedError| {
            RusticError::with_source(
                ErrorKind::Cryptography,
                "Data decryption failed, MAC check failed.",
                err,
            )
            .attach_context("nonce", hex::encode(nonce))
            .attach_error_code(ErrorCode::AuthenticationFailed)
        };

        let Some((ciphertext, tag)) = rest.split_last_chunk::<{ MAC_LEN as usize }>() else {
            return Err(fail("data is shorter than its MAC".into()));
        };
        let mut out = Zeroizing::new(ciphertext.to_vec());
        open_detached(self.bytes(), nonce, &mut out, tag).map_err(fail)?;
        Ok(out)
    }

    /// Encrypt a buffer whose first 16 bytes are reserved for the nonce and
    /// whose capacity includes space for the tag.
    pub(crate) fn seal_framed(&self, res: &mut Vec<u8>) -> RusticResult<()> {
        let mut nonce: Nonce = [0; 16];
        crate::randomness::fill(&mut nonce)?;
        res[..NONCE_LEN as usize].copy_from_slice(&nonce);
        let tag =
            seal_detached(self.bytes(), &nonce, &mut res[NONCE_LEN as usize..]).map_err(|err| {
                RusticError::with_source(ErrorKind::Cryptography, "Data encryption failed.", err)
                    .attach_context("nonce", hex::encode(nonce))
            })?;
        res.extend_from_slice(&tag);
        Ok(())
    }
}

impl CryptoKey for Key {
    fn decrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        Ok(mem::take(&mut *self.decrypt_secret(data)?))
    }

    fn encrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>> {
        let mut res = Zeroizing::new(Vec::with_capacity(
            data.len().saturating_add(OVERHEAD as usize),
        ));
        res.resize(NONCE_LEN as usize, 0);
        res.extend_from_slice(data);
        self.seal_framed(&mut res)?;
        Ok(mem::take(&mut *res))
    }
}

#[cfg(test)]
mod tests {
    use aes::cipher::Array;
    use anyhow::{Result, anyhow};

    use super::*;

    fn ok<T>(res: RusticResult<T>) -> Result<T> {
        res.map_err(|err| anyhow!("{err:?}"))
    }

    fn boxed<T>(res: Result<T, BoxedError>) -> Result<T> {
        res.map_err(|err| anyhow!("{err}"))
    }

    /// Restic's key layout: encryption key, then MAC `k`, then MAC `r`.
    fn restic_key() -> Result<Key> {
        let mut bytes = Zeroizing::new([0; MASTER_KEY_LEN]);
        hex::decode_into(
            concat!(
                "303e8687b1d7db18421bdc6bb8588ccadac4d59ee87b8ff70c44e635790cafef",
                "ef4d8824cb80b2bcc5fbff8a9b12a42c",
                "cc8d4b948ee0ebfe1d415de921d10353",
            ),
            &mut bytes[..],
        )?;
        Ok(Key::from_bytes(&bytes))
    }

    #[test]
    fn key_debug_redacts_bytes() {
        let key = Key::from_bytes(&[42; MASTER_KEY_LEN]);
        assert_eq!(format!("{key:?}"), "Key([redacted])");
    }

    #[test]
    fn encrypt_decrypt_hello() -> Result<()> {
        let key = Key::new()?;
        let data: Vec<u8> = b"Hello!".to_vec();
        let enc = ok(key.encrypt_data(&data))?;
        let dec = ok(key.decrypt_data(&enc))?;
        assert_eq!(data, dec);
        Ok(())
    }

    #[test]
    fn encrypt_decrypt_empty() -> Result<()> {
        let key = Key::new()?;
        let data = Vec::<u8>::new();
        let enc = ok(key.encrypt_data(&data))?;
        let dec = ok(key.decrypt_data(&enc))?;
        assert_eq!(data, dec);
        Ok(())
    }

    #[test]
    fn decrypt_empty() -> Result<()> {
        let key = Key::new()?;
        let data = Vec::<u8>::new();
        let res = key.decrypt_data(&data);
        assert!(res.is_err());
        Ok(())
    }

    #[test]
    fn decrypt_shorter_than_mac_fails() -> Result<()> {
        let key = Key::new()?;
        for len in [16, 17, 31] {
            assert!(key.decrypt_data(&vec![7u8; len]).is_err(), "len {len}");
        }
        Ok(())
    }

    #[test]
    fn tampering_is_rejected() -> Result<()> {
        let key = Key::new()?;
        let enc = ok(key.encrypt_data(b"some plaintext that spans blocks"))?;
        assert!(key.decrypt_data(&enc).is_ok());
        // A bit in the nonce, in the ciphertext, and in the tag.
        for pos in [0, NONCE_LEN as usize + 3, enc.len() - 1] {
            let mut bad = enc.clone();
            bad[pos] ^= 0x01;
            assert!(key.decrypt_data(&bad).is_err(), "flip at {pos}");
        }
        Ok(())
    }

    /// Known answer taken from restic's `crypto_int_test.go` (`testValues`): a ciphertext
    /// restic produced decrypts here, and sealing the plaintext under the same nonce
    /// reproduces it byte for byte.
    #[test]
    fn restic_known_answer() -> Result<()> {
        let key = restic_key()?;
        let wire = hex::decode(
            "69fb41c62d12def4593bd71757138606338f621aeaeb39da0fe4f99233f8037a54ea63338a813bcf3f75d8c3cc75dddf8750",
        )?;
        let plaintext = b"Dies ist ein Test!";
        assert_eq!(ok(key.decrypt_data(&wire))?, plaintext);

        let (nonce, rest) = wire
            .split_first_chunk::<16>()
            .ok_or_else(|| anyhow!("vector too short"))?;
        let mut buf = plaintext.to_vec();
        let tag = boxed(seal_detached(key.bytes(), nonce, &mut buf))?;
        buf.extend_from_slice(&tag);
        assert_eq!(buf, rest);
        Ok(())
    }

    /// Poly1305-AES vectors from the original paper, as carried in restic's `TestPoly1305`.
    #[test]
    fn poly1305_aes_vectors() -> Result<()> {
        let vectors = [
            (
                "f3f6",
                "851fc40c3467ac0be05cc20404f3f700",
                "ec074c835580741701425b623235add6",
                "fb447350c4e868c52ac3275cf9d4327e",
                "f4c633c3044fc145f84f335cb81953de",
            ),
            (
                "",
                "a0f3080000f46400d0c7e9076c834403",
                "75deaa25c09f208e1dc4ce6b5cad3fbf",
                "61ee09218d29b0aaed7e154a2c5509cc",
                "dd3fab2251f11ac759f0887129cc2ee7",
            ),
            (
                "663cea190ffb83d89593f3f476b6bc24d7e679107ea26adb8caf6652d0656136",
                "48443d0bb0d21109c89a100b5ce2c208",
                "6acb5f61a7176dd320c5c1eb2edcdc74",
                "ae212a55399729595dea458bc621ff0e",
                "0ee1c16bb73f0f4fd19881753c01cdbe",
            ),
            (
                "ab0812724a7f1e342742cbed374d94d136c6b8795d45b3819830f2c04491faf0990c62e48b8018b2c3e4a0fa3134cb67fa83e158c994d961c4cb21095c1bf9",
                "12976a08c4426d0ce8a82407c4f48207",
                "e1a5668a4d5b66a5f68cc5424ed5982d",
                "9ae831e743978d3a23527c7128149e3a",
                "5154ad0d2cb26e01274fc51148491f1b",
            ),
        ];
        for (msg, r, k, nonce, mac) in vectors {
            let nonce: Nonce = hex::decode(nonce)?
                .try_into()
                .map_err(|_| anyhow!("nonce length"))?;
            let state = boxed(poly1305_aes(&hex::decode(k)?, &hex::decode(r)?, &nonce))?;
            let tag = state.compute_unpadded(&hex::decode(msg)?);
            assert_eq!(hex::encode(tag.as_slice()), mac);
        }
        Ok(())
    }

    /// XORs the AES-256 keystream with a plain big-endian 128-bit counter, as Go does.
    fn manual_ctr128(key: &[u8], nonce: &Nonce, data: &mut [u8]) -> Result<()> {
        let aes = Aes256Enc::new_from_slice(key)?;
        let mut counter = u128::from_be_bytes(*nonce);
        for chunk in data.chunks_mut(16) {
            let mut block = Array::from(counter.to_be_bytes());
            aes.encrypt_block(&mut block);
            for (byte, pad) in chunk.iter_mut().zip(block.as_slice()) {
                *byte ^= pad;
            }
            counter = counter.wrapping_add(1);
        }
        Ok(())
    }

    #[test]
    fn counter_carries_into_high_64_bits() -> Result<()> {
        let key = Key::new()?;
        let mut nonce: Nonce = [0x5a; 16];
        nonce[8..].fill(0xff);
        let plain: Vec<u8> = (0..100u8).collect();

        let mut expected = plain.clone();
        manual_ctr128(&key.bytes()[..32], &nonce, &mut expected)?;

        let mut sealed = plain;
        _ = boxed(seal_detached(key.bytes(), &nonce, &mut sealed))?;
        assert_eq!(sealed, expected);
        Ok(())
    }
}
