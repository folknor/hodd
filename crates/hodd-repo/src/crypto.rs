use crate::RusticResult;

pub(crate) mod aespoly1305;
pub(crate) mod hasher;

/// Length of the nonce prepended to encrypted data, in bytes.
pub(crate) const NONCE_LEN: u32 = 16;
/// Length of the authentication tag appended to encrypted data, in bytes.
pub(crate) const MAC_LEN: u32 = 16;
/// Combined nonce and authentication tag length, in bytes.
pub(crate) const OVERHEAD: u32 = NONCE_LEN.saturating_add(MAC_LEN);

/// A trait for encrypting and decrypting data.
pub trait CryptoKey: Clone + Copy + Sized + Send + Sync + 'static {
    /// Decrypt the given data.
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
