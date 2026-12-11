use zeroize::Zeroizing;

use crate::crypto::aespoly1305::secret::Secret;

#[derive(Debug, Clone)]
/// Credential to open a repository
pub enum Credentials {
    /// The repository's 64-byte master key, as [`Repository::master_key`] returns it: the
    /// open skips the key files (no KDF, no passed-over keys) and checks the key against
    /// the config.
    ///
    /// [`Repository::master_key`]: crate::Repository::master_key
    Masterkey(Secret<Zeroizing<[u8; 64]>>),
    /// credentials are given by password bytes
    Password(Secret<Zeroizing<Vec<u8>>>),
}

impl Credentials {
    /// Copies password bytes as supplied, with no decoding or trimming.
    pub fn password(pass: impl AsRef<[u8]>) -> Self {
        Self::Password(Secret(Zeroizing::new(pass.as_ref().to_vec())))
    }

    /// Copies the 64 master key bytes into a buffer wiped on drop.
    #[must_use]
    pub fn master_key(key: &[u8; 64]) -> Self {
        Self::Masterkey(Secret(Zeroizing::new(*key)))
    }
}

#[cfg(test)]
mod tests {
    use super::Credentials;

    #[test]
    fn password_debug_redacts_bytes() {
        let credentials = Credentials::password(b"secret\xff");
        assert_eq!(format!("{credentials:?}"), "Password([redacted])");
    }

    #[test]
    fn master_key_debug_redacts_bytes() {
        let credentials = Credentials::master_key(&[7; 64]);
        assert_eq!(format!("{credentials:?}"), "Masterkey([redacted])");
    }
}
