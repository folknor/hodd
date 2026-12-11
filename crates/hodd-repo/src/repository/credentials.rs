use crate::repofile::MasterKey;

#[derive(Debug, Clone)]
/// Credential to open a repository
pub enum Credentials {
    /// credentials are given directly by specifying the masterkey
    Masterkey(MasterKey),
    /// credentials are given by a password
    Password(String),
}

impl Credentials {
    /// Convenience constructor for password
    pub fn password(pass: impl AsRef<str>) -> Self {
        Self::Password(pass.as_ref().to_string())
    }
}
