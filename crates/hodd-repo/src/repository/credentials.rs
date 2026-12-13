use std::sync::Arc;

use zeroize::Zeroizing;

use crate::crypto::{MasterKeyBytes, Secret, aespoly1305::Key};

#[derive(Debug, Clone)]
/// Credential to open a repository
pub enum Credentials {
    /// The shared master key returned by [`Repository::master_key`]. An open
    /// with this credential checks the key directly against the config and skips
    /// the key files and KDF.
    ///
    /// [`Repository::master_key`]: crate::Repository::master_key
    Masterkey(Key),
    /// credentials are given by password bytes
    Password(Arc<Secret<Zeroizing<Vec<u8>>>>),
}

impl Credentials {
    /// Copies password bytes as supplied, with no decoding or trimming.
    pub fn password(pass: impl AsRef<[u8]>) -> Self {
        Self::Password(Arc::new(Secret(Zeroizing::new(pass.as_ref().to_vec()))))
    }

    /// Copies the 64 master key bytes into a buffer wiped on drop.
    #[must_use]
    pub fn master_key(key: &MasterKeyBytes) -> Self {
        Self::Masterkey(Key::from_bytes(key))
    }
}

#[cfg(test)]
mod tests {
    use super::Credentials;
    use crate::crypto::MASTER_KEY_LEN;

    #[test]
    fn password_debug_redacts_bytes() {
        let credentials = Credentials::password(b"secret\xff");
        assert_eq!(format!("{credentials:?}"), "Password([redacted])");
    }

    #[test]
    fn master_key_debug_redacts_bytes() {
        let credentials = Credentials::master_key(&[7; MASTER_KEY_LEN]);
        assert_eq!(format!("{credentials:?}"), "Masterkey(Key([redacted]))");
    }
}
