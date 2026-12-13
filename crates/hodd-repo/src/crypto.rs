use crate::RusticResult;

pub(crate) mod aespoly1305;
pub(crate) mod hasher;

pub use aespoly1305::secret::Secret;

/// Length of a restic master key, in bytes.
pub const MASTER_KEY_LEN: usize = 64;

/// Restic master key bytes in encryption key, MAC k, MAC r order.
pub type MasterKeyBytes = [u8; MASTER_KEY_LEN];

/// Length of the nonce prepended to encrypted data, in bytes.
pub(crate) const NONCE_LEN: u32 = 16;
/// Length of the authentication tag appended to encrypted data, in bytes.
pub(crate) const MAC_LEN: u32 = 16;
/// Combined nonce and authentication tag length, in bytes.
pub(crate) const OVERHEAD: u32 = NONCE_LEN.saturating_add(MAC_LEN);

/// A trait for encrypting and decrypting data.
pub trait CryptoKey: Clone + Sized + Send + Sync + 'static {
    /// Decrypt ordinary repository data into a buffer that is not wiped on drop.
    ///
    /// Use the key's zeroizing decryption path for plaintext containing secrets.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to decrypt.
    ///
    /// # Returns
    ///
    /// A vector containing the decrypted data.
    fn decrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>>;

    /// Encrypt the given data.
    ///
    /// # Arguments
    ///
    /// * `data` - The data to encrypt.
    ///
    /// # Returns
    ///
    /// A vector containing the encrypted data.
    fn encrypt_data(&self, data: &[u8]) -> RusticResult<Vec<u8>>;
}
