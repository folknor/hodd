//! `key` subcommand
use bytes::Bytes;

use crate::{
    crypto::{aespoly1305::Key, hasher::hash},
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{KeyFile, KeyId, keyfile::ScryptCost},
};

#[derive(Debug, Clone)]
#[non_exhaustive]
/// Options for the `key` command. These are used when creating a new key.
pub struct KeyOptions {
    /// Set 'hostname' in public key information
    pub hostname: Option<String>,
    /// The scrypt cost of the key file: [`ScryptCost::WRITER`] except in this crate's
    /// unit tests. Not settable from outside the crate (see [`ScryptCost`]), so other
    /// crates' tests, the doctest and the verifier pay the production derivation when
    /// they create a key or open by password. That is the price of no public way to
    /// write a weak key; the workspace builds the KDF crates optimised in the dev profile
    /// to keep it small.
    pub(crate) cost: ScryptCost,
}

impl Default for KeyOptions {
    fn default() -> Self {
        Self {
            hostname: None,
            cost: ScryptCost::WRITER,
        }
    }
}

impl KeyOptions {
    /// Sets the hostname recorded in the key file.
    #[must_use]
    pub fn hostname(mut self, hostname: impl Into<Option<String>>) -> Self {
        self.hostname = hostname.into();
        self
    }

    /// Options that write the key at the cheap test cost, so a unit test that inits a
    /// repository skips the 128 MiB derivation on init and on every open.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cheap_kdf() -> Self {
        Self {
            hostname: None,
            cost: ScryptCost::TEST,
        }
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
    let keyfile = KeyFile::generate(key, &pass, opts.hostname.clone(), opts.cost)?;

    let data = serde_json::to_vec(&keyfile).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to serialize keyfile to JSON.",
            err,
        )
    })?;

    Ok((KeyId::from(hash(&data)), data.into()))
}
