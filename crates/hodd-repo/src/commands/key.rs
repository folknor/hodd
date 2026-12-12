//! `key` subcommand
use bytes::Bytes;

use crate::{
    crypto::{aespoly1305::Key, hasher::hash},
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{KeyFile, KeyId},
};

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
/// Options for the `key` command. These are used when creating a new key.
pub struct KeyOptions {
    /// Set 'hostname' in public key information
    pub hostname: Option<String>,
}

impl KeyOptions {
    /// Sets the hostname recorded in the key file.
    #[must_use]
    pub fn hostname(mut self, hostname: impl Into<Option<String>>) -> Self {
        self.hostname = hostname.into();
        self
    }
}

/// Builds the key file wrapping `key` under `pass`, without writing it.
///
/// # Errors
///
/// * If the key could not be serialized.
///
/// # Returns
///
/// The id of the key file and its bytes.
pub(crate) fn key_file(opts: &KeyOptions, pass: &[u8], key: &Key) -> RusticResult<(KeyId, Bytes)> {
    let keyfile = KeyFile::generate(key, &pass, opts.hostname.clone())?;

    let data = serde_json::to_vec(&keyfile).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to serialize keyfile to JSON.",
            err,
        )
    })?;

    Ok((KeyId::from(hash(&data)), data.into()))
}
