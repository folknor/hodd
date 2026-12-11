use zeroize::Zeroizing;

use crate::{crypto::aespoly1305::secret::Secret, repofile::MasterKey};

#[derive(Debug, Clone)]
/// Credential to open a repository
pub enum Credentials {
    /// credentials are given directly by specifying the masterkey
    Masterkey(MasterKey),
    /// credentials are given by password bytes
    Password(Secret<Zeroizing<Vec<u8>>>),
}

impl Credentials {
    /// Copies password bytes as supplied, with no decoding or trimming.
    pub fn password(pass: impl AsRef<[u8]>) -> Self {
        Self::Password(Secret(Zeroizing::new(pass.as_ref().to_vec())))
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
}
