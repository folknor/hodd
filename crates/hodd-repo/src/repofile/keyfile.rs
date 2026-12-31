use std::{
    fmt::{self, Write as _},
    mem,
};

use base64::Engine as _;
use bytes::Bytes;

use hodd_scrypt::{Params, ParamsError};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize, de, ser};
use zeroize::Zeroizing;

use crate::{
    ReadWarningSink,
    backend::{FILE_ID_MISMATCH, FILE_TOO_LARGE, FileType, ReadBackend},
    crypto::{
        CryptoKey, MAC_LEN, NONCE_LEN, Secret,
        aespoly1305::{Key, framing_problem},
    },
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::{RepoFile, impl_repoid},
};

/// Error code of a key search that found no usable key and key files it could not use
/// (damaged, misnamed, unsupported), or no key files at all.
pub const KEY_FILES_UNUSABLE: ErrorCode = ErrorCode::KeyFilesUnusable;
/// Error code of a key search in which the password opened key files, but the config does
/// not authenticate under any master key they hold: the config is damaged, or the keys
/// belong to another repository (e.g. strays of an interrupted `init`).
pub const CONFIG_UNDER_NO_KEY: ErrorCode = ErrorCode::ConfigUnderNoKey;

// Each attempt has its own bounded file read, and `Params` bounds its scrypt.
const MAX_KEY_FILES_PER_OPEN: usize = 16;

/// Salt length restic requires (and writes).
const SALT_LEN: usize = 64;

/// The scrypt cost of a new key file: N = 2^17, r = 8, p = 1 (128 MiB).
///
/// Crate-private on purpose: [`Params`] has a ceiling and no floor, so a public cost would be
/// a supported way to write a key file that is cheap to brute-force offline. Every public
/// write path uses this one; only this crate's unit tests write with [`TEST_COST`], to skip
/// the 128 MiB derivation.
pub(crate) const WRITER_COST: Params = cost(1 << 17, 8, 1);

/// N = 16, r = 8, p = 1: a cheap cost for unit tests only.
#[cfg(test)]
pub(crate) const TEST_COST: Params = cost(16, 8, 1);

/// A cost known at compile time, where one that hodd could not read back does not build.
const fn cost(n: u32, r: u32, p: u32) -> Params {
    match Params::new(n, r, p) {
        Ok(params) => params,
        Err(_) => panic!("not a cost hodd reads"),
    }
}

impl_repoid!(KeyId, FileType::Key);

/// Key files describe information about repository access keys.
///
/// They are usually stored in the repository under `/keys/<ID>`
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(crate) struct KeyFile {
    /// Hostname where the key was created
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,

    /// User which created the key
    // Restic key files can supply this metadata when hodd opens an existing repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    #[serde(default, with = "crate::repofile::optional_zoned_time")]
    /// Creation time of the key
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<ZonedDateTime>,

    /// The used key derivation function (currently only `scrypt`)
    pub kdf: String,

    /// Parameter N for `scrypt`
    #[serde(rename = "N")]
    pub n: u32,

    /// Parameter r for `scrypt`
    pub r: u32,

    /// Parameter p for `scrypt`
    pub p: u32,

    /// The key data encrypted by `scrypt`
    #[serde(with = "crate::repofile::base64_bytes")]
    pub data: Vec<u8>,

    /// The salt used with `scrypt`
    #[serde(with = "crate::repofile::base64_bytes")]
    pub salt: Vec<u8>,
}

impl RepoFile for KeyFile {
    const TYPE: FileType = FileType::Key;
    const ENCRYPTED: bool = false;
    type Id = KeyId;
}

/// What a password does to one key file.
pub(crate) enum Unwrapped {
    /// The password opens it; the master key it holds.
    Opened(Key),
    /// The file is well-formed and the password does not authenticate it.
    Rejected,
    /// The file cannot be used, whatever the password; why.
    Unusable(String),
}

impl KeyFile {
    /// The scrypt cost of this key file, or why the file cannot be used whatever the password.
    ///
    /// These are restic's checks (only `scrypt`, a 64-byte salt, `N` a power of two above 1,
    /// framed data) plus hodd's resource limits for `scrypt`.
    fn check_envelope(&self) -> Result<Params, String> {
        if self.kdf != "scrypt" {
            return Err(format!(
                "its key derivation function `{}` is not supported (only scrypt)",
                self.kdf
            ));
        }
        if self.salt.len() != SALT_LEN {
            return Err(format!(
                "its salt is {} bytes, not {SALT_LEN}",
                self.salt.len()
            ));
        }
        let params = Params::new(self.n, self.r, self.p).map_err(|err| {
            let problem = match err {
                ParamsError::Invalid => "are invalid",
                ParamsError::TooCostly => {
                    "exceed hodd's resource limits (stock restic may still open it)"
                }
            };
            format!(
                "its scrypt parameters N = {}, r = {}, p = {} {problem}",
                self.n, self.r, self.p
            )
        })?;
        framing_problem(&self.data).map_or(Ok(params), |problem| {
            Err(format!("its encrypted master key {problem}"))
        })
    }

    /// Tries the password on this key file.
    ///
    /// # Errors
    ///
    /// * If there is no memory for `scrypt`, which says nothing about the password.
    pub(crate) fn unwrap_master_key(&self, passwd: &impl AsRef<[u8]>) -> RusticResult<Unwrapped> {
        let params = match self.check_envelope() {
            Ok(params) => params,
            Err(problem) => return Ok(Unwrapped::Unusable(problem)),
        };
        let plain = {
            let user_key = derive_wrapping_key(passwd.as_ref(), &self.salt, params)?;

            // The framing was checked, so the only failure left is authentication (C001).
            user_key.decrypt_secret(&self.data)
        };
        let Ok(plain) = plain else {
            return Ok(Unwrapped::Rejected);
        };
        let master = serde_json::from_slice::<KeyFilePayload>(&plain);
        drop(plain);
        let master = match master {
            Ok(master) => master.key(),
            // Serde errors can quote decrypted input, including field names and values.
            Err(err) => Err(format!(
                "is not valid master key JSON (line {}, column {})",
                err.line(),
                err.column()
            )),
        };
        Ok(match master {
            Ok(key) => Unwrapped::Opened(key),
            Err(problem) => Unwrapped::Unusable(format!(
                "the password authenticates it, but the master key it holds {problem}"
            )),
        })
    }

    /// Generate a new [`KeyFile`] from a given key and password.
    ///
    /// # Arguments
    ///
    /// * `key` - The key to use for encryption
    /// * `passwd` - The password to use for the key derivation function
    /// * `hostname` - The hostname to use for the [`KeyFile`]
    /// * `cost` - The scrypt cost; [`WRITER_COST`] outside unit tests
    ///
    /// # Errors
    ///
    /// * If there is no entropy for the salt or no memory for `scrypt`
    ///
    /// # Returns
    ///
    /// The generated [`KeyFile`]
    pub(crate) fn generate(
        key: &Key,
        passwd: &impl AsRef<[u8]>,
        hostname: Option<String>,
        cost: Params,
    ) -> RusticResult<Self> {
        let mut salt = vec![0; SALT_LEN];
        crate::randomness::fill(&mut salt)?;

        let wrapping_key = derive_wrapping_key(passwd.as_ref(), &salt, cost)?;
        let (encrypt, k, r) = key.to_keys();
        let data = seal_master_key(
            &wrapping_key,
            &KeyFilePayload {
                encrypt,
                mac: Mac { k, r },
            },
        )?;

        Ok(Self {
            hostname,
            // Key creation has no explicit operator identity to record.
            username: None,
            kdf: "scrypt".to_string(),
            n: cost.n(),
            r: cost.r(),
            p: cost.p(),
            created: Some(super::snapshotfile::now_utc()),
            data,
            salt,
        })
    }
}

fn derive_wrapping_key(passwd: &[u8], salt: &[u8], cost: Params) -> RusticResult<Key> {
    Key::derive(passwd, salt, cost).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Cryptography,
            "Not enough memory to derive a key from the password with scrypt (N = {n}, r = {r}, \
             p = {p}).",
            err,
        )
        .attach_context("n", cost.n().to_string())
        .attach_context("r", cost.r().to_string())
        .attach_context("p", cost.p().to_string())
    })
}

// Restic's key fields use padded standard base64 on write and accept omitted padding.
const KEY_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
);

fn serialize_secret<S: serde::Serializer>(
    bytes: &impl AsRef<[u8]>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let bytes = bytes.as_ref();
    let len = base64::encoded_len(bytes.len(), true)
        .ok_or_else(|| ser::Error::custom("key field is too large"))?;
    let mut encoded = Zeroizing::new(vec![0; len]);
    let len = KEY_BASE64
        .encode_slice(bytes, &mut encoded)
        .map_err(ser::Error::custom)?;
    serializer.serialize_str(std::str::from_utf8(&encoded[..len]).map_err(ser::Error::custom)?)
}

fn deserialize_secret<'de, D: serde::Deserializer<'de>, T: From<Zeroizing<Vec<u8>>>>(
    deserializer: D,
) -> Result<T, D::Error> {
    struct Base64Key;

    impl de::Visitor<'_> for Base64Key {
        type Value = Zeroizing<Vec<u8>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a base64 key field")
        }

        fn visit_str<E: de::Error>(self, encoded: &str) -> Result<Self::Value, E> {
            let mut decoded = Zeroizing::new(vec![0; base64::decoded_len_estimate(encoded.len())]);
            let len = KEY_BASE64
                .decode_slice(encoded, &mut decoded)
                .map_err(|_| E::custom("invalid base64 key field"))?;
            decoded.truncate(len);
            Ok(decoded)
        }
    }

    deserializer.deserialize_str(Base64Key).map(T::from)
}

fn seal_master_key(
    wrapping_key: &Key,
    master: &KeyFilePayload<impl AsRef<[u8]>>,
) -> RusticResult<Vec<u8>> {
    // The compact JSON has 36 structural bytes and at most 92 bytes of base64
    // for a 32-byte encryption key and two 16-byte MAC keys.
    let capacity = NONCE_LEN as usize + 36 + 92 + MAC_LEN as usize;
    let mut framed = Zeroizing::new(Vec::with_capacity(capacity));
    let end = capacity - MAC_LEN as usize;
    framed.resize(end, 0);
    // Limit the writer so plaintext can never trigger a buffer reallocation.
    let mut output = &mut framed[NONCE_LEN as usize..end];
    // Serializing a well-formed in-memory key into its sized buffer cannot fail on
    // repository input, so a failure is an internal error, not a key error.
    serde_json::to_writer(&mut output, master).map_err(|err| {
        RusticError::with_source(ErrorKind::Internal, "Could not serialize master key.", err)
            .ask_report()
    })?;
    let unused = output.len();
    framed.truncate(end - unused);
    wrapping_key.seal_framed(&mut framed)?;
    Ok(mem::take(&mut *framed))
}

/// Poly1305-AES fields of the encrypted key-file JSON.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "T: AsRef<[u8]>",
    deserialize = "T: From<Zeroizing<Vec<u8>>>"
))]
struct Mac<T = Secret<Zeroizing<Vec<u8>>>> {
    #[serde(
        serialize_with = "serialize_secret",
        deserialize_with = "deserialize_secret"
    )]
    k: T,
    #[serde(
        serialize_with = "serialize_secret",
        deserialize_with = "deserialize_secret"
    )]
    r: T,
}

/// Decrypted key-file JSON, with borrowed fields for writing and wiped buffers for reading.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "T: AsRef<[u8]>",
    deserialize = "T: From<Zeroizing<Vec<u8>>>"
))]
struct KeyFilePayload<T = Secret<Zeroizing<Vec<u8>>>> {
    mac: Mac<T>,
    #[serde(
        serialize_with = "serialize_secret",
        deserialize_with = "deserialize_secret"
    )]
    encrypt: T,
}

impl KeyFilePayload {
    fn key(&self) -> Result<Key, String> {
        fn part<'a, const N: usize>(bytes: &'a [u8], name: &str) -> Result<&'a [u8; N], String> {
            bytes
                .try_into()
                .map_err(|_| format!("has a {}-byte {name}, not {N} bytes", bytes.len()))
        }

        let key = Key::from_keys(
            part(self.encrypt.as_ref(), "encryption key")?,
            part(self.mac.k.as_ref(), "MAC k")?,
            part(self.mac.r.as_ref(), "MAC r")?,
        );
        key.validate()?;
        Ok(key)
    }
}

/// Finds the key that opens the repository: a key file the password opens whose master key
/// authenticates `config` (the stored config file).
///
/// This search can succeed with an old key. Before retiring one, read the
/// exact replacement file from storage and authenticate the config with it.
///
/// Up to 16 listed key files are considered, until one authenticates the config. A
/// stray key (left by an `init` that lost to a concurrent one, or written by another tool)
/// can hold another master key. Key files are read checked against their id
/// (as restic does), with their listed size as a ceiling, itself capped by a fixed key-file
/// ceiling. Unusable files (misnamed, malformed, over either ceiling, with unsupported
/// parameters or an invalid master key) are skipped and reported. Other backend errors end
/// the search: a transient failure must not turn into a verdict about the password.
///
/// The key files passed over on the way are returned; `Repository::open` keeps them for
/// its caller (`Repository::passed_over_keys`).
///
/// # Errors
///
/// * If `config` cannot be a ciphertext (too short, zero nonce).
/// * If listing or reading key files fails, there is no memory for `scrypt`, or the search
///   reaches its per-open limit.
/// * If the password opens key files but `config` authenticates under none of them (code
///   [`CONFIG_UNDER_NO_KEY`]), naming them and every unusable key file.
/// * If there are no key files, or no key opened and some key files are unusable (code
///   [`KEY_FILES_UNUSABLE`]), naming them.
/// * If every key file was well-formed and rejected the password (code `C002`).
pub(crate) fn find_key<B: ReadBackend>(
    be: &B,
    passwd: &impl AsRef<[u8]>,
    config: &[u8],
    warnings: &ReadWarningSink,
) -> RusticResult<FoundKey> {
    check_config_framing(config)?;

    let listed = be.list_with_size(FileType::Key)?;
    // key files passed over, with why
    let mut findings: Vec<(Id, String)> = Vec::new();
    let mut opened_wrong_master = false;
    for (id, size) in listed.iter().take(MAX_KEY_FILES_PER_OPEN) {
        let unwrapped = match read_key_file(be, id, *size, warnings)? {
            Ok((keyfile, _)) => keyfile
                .unwrap_master_key(passwd)
                .map_err(|err| err.attach_context("key", id.to_hex().as_str()))?,
            Err(problem) => Unwrapped::Unusable(problem),
        };
        match unwrapped {
            Unwrapped::Rejected => {}
            Unwrapped::Unusable(problem) => findings.push((*id, problem)),
            Unwrapped::Opened(key) => {
                if let Ok(config) = key.decrypt_data(config) {
                    return Ok(FoundKey {
                        key,
                        config,
                        #[cfg(test)]
                        id: KeyId::from(*id),
                        passed_over: findings,
                    });
                }
                opened_wrong_master = true;
                findings.push((
                    *id,
                    "the password opens it, but the config does not authenticate under the \
                     master key it holds"
                        .to_string(),
                ));
            }
        }
    }

    let findings_text = format_passed_over_keys(&findings);
    if listed.len() > MAX_KEY_FILES_PER_OPEN {
        return Err(RusticError::new(
            ErrorKind::Key,
            "The key search stopped after {limit} files, leaving {omitted} untried. \
             The password may be right.{findings}",
        )
        .attach_context("limit", MAX_KEY_FILES_PER_OPEN.to_string())
        .attach_context(
            "omitted",
            (listed.len() - MAX_KEY_FILES_PER_OPEN).to_string(),
        )
        .attach_context("findings", findings_text)
        .attach_error_code(KEY_FILES_UNUSABLE));
    }
    if opened_wrong_master {
        return Err(RusticError::new(
            ErrorKind::Key,
            "The password opens key files, but the config authenticates under none of them: \
             the config is damaged or those keys belong to another repository.{findings}",
        )
        .attach_context("findings", findings_text)
        .attach_error_code(CONFIG_UNDER_NO_KEY));
    }
    if listed.is_empty() {
        return Err(RusticError::new(
            ErrorKind::Key,
            "The repository has a config but no key files, so no password can open it.",
        )
        .attach_error_code(KEY_FILES_UNUSABLE));
    }
    if !findings.is_empty() {
        return Err(RusticError::new(
            ErrorKind::Key,
            "No key file opened with the password, and some key files cannot be used, so the \
             password may be right:{findings}",
        )
        .attach_context("findings", findings_text)
        .attach_error_code(KEY_FILES_UNUSABLE));
    }
    Err(RusticError::new(
        ErrorKind::Credentials,
        "No key authenticated with the supplied password. Please check your password and try again.",
    )
    .attach_error_code(ErrorCode::IncorrectPassword))
}

/// The key [`find_key`] found.
#[derive(Debug)]
pub(crate) struct FoundKey {
    /// The master key.
    pub(crate) key: Key,
    /// The config plaintext that authenticated under `key`, still encoded.
    pub(crate) config: Vec<u8>,
    // Key selection tests assert which file matched the config.
    #[cfg(test)]
    pub(crate) id: KeyId,
    /// Key files listed before it that could not be used, with why.
    pub(crate) passed_over: Vec<(Id, String)>,
}

/// Checks that the stored config can be a ciphertext at all, before any key is tried.
///
/// # Errors
///
/// * If it is too short or has an all-zero nonce.
pub(crate) fn check_config_framing(config: &[u8]) -> RusticResult<()> {
    framing_problem(config).map_or(Ok(()), |problem| {
        Err(RusticError::new(
            ErrorKind::Repository,
            "The repository config {problem}: it is damaged.",
        )
        .attach_context("problem", problem))
    })
}

/// Reads and parses a key file, checked against its id, and retains its original bytes.
///
/// Returns `Ok(Err(problem))` for an unusable file: longer than its listed size, misnamed
/// (its content does not hash to its id), or invalid JSON for a key file.
///
/// # Errors
///
/// * If the backend fails to read it.
pub(crate) fn read_key_file<B: ReadBackend>(
    be: &B,
    id: &Id,
    size: u32,
    warnings: &ReadWarningSink,
) -> RusticResult<Result<(KeyFile, Bytes), String>> {
    // The listed size comes from the server; it bounds the read only below our own ceiling.
    let ceiling = FileType::Key.max_stored();
    if size > ceiling {
        return Ok(Err(format!(
            "it is listed at {size} bytes, over the {ceiling} byte ceiling for key files"
        )));
    }
    let data = match be.read_full_verified_at_most(FileType::Key, id, size, warnings) {
        Ok(data) => data,
        Err(err) if err.is_code(FILE_ID_MISMATCH) => {
            return Ok(Err(
                "its content does not hash to its name, on either of two reads".to_string(),
            ));
        }
        Err(err) if err.is_code(FILE_TOO_LARGE) => {
            return Ok(Err(format!("it exceeds its listed size of {size} bytes")));
        }
        Err(err) => return Err(err),
    };
    // Only the position: serde's message can quote a field value, such as a hostname or
    // username, and this text reaches logs and status.
    Ok(serde_json::from_slice(&data)
        .map(|key| (key, data))
        .map_err(|err| {
            format!(
                "is not a key file (line {}, column {})",
                err.line(),
                err.column()
            )
        }))
}

/// Formats skipped key files as indented lines, each with a leading newline.
#[must_use]
pub fn format_passed_over_keys(findings: &[(Id, String)]) -> String {
    let mut text = String::new();
    for (id, problem) in findings {
        _ = write!(text, "\n  key {}: {problem}", id.to_hex().as_str());
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        backend::{
            WriteBackend,
            scripted::{Call, Reply, ScriptedBackend},
        },
        backends::LocalBackend,
        crypto::hasher::hash,
    };

    fn sink() -> ReadWarningSink {
        Arc::new(crate::repository::log_read_warning)
    }

    fn search(be: &impl ReadBackend, passwd: &str, config: &[u8]) -> RusticResult<FoundKey> {
        find_key(be, &passwd, config, &sink())
    }

    /// Bytes are written as padded standard base64 and read with or without padding.
    #[test]
    fn base64_fields_are_padded_and_read_either_way() {
        let mac = Mac {
            k: &[0xfb, 0xff][..],
            r: &[1, 2, 3][..],
        };
        let json = serde_json::to_string(&mac).unwrap();
        assert_eq!(json, r#"{"k":"+/8=","r":"AQID"}"#);
        let read: Mac = serde_json::from_str(r#"{"k":"+/8","r":"AQID"}"#).unwrap();
        assert_eq!(read.k.as_ref(), &[0xfb, 0xff]);
        assert_eq!(read.r.as_ref(), &[1, 2, 3]);
        assert!(serde_json::from_str::<Mac>(r#"{"k":"-_8=","r":""}"#).is_err());
    }

    /// A key file for `master` under `passwd`, written by the real generator at the
    /// test cost.
    fn keyfile(master: &Key, passwd: impl AsRef<[u8]>) -> anyhow::Result<KeyFile> {
        Ok(KeyFile::generate(master, &passwd, None, TEST_COST)?)
    }

    /// The writer cost is exactly restic-compatible N = 2^17, r = 8, p = 1. That it
    /// builds only proves that it fits the reader limits.
    #[test]
    fn the_writer_cost_is_pinned() {
        assert_eq!(
            (WRITER_COST.n(), WRITER_COST.r(), WRITER_COST.p()),
            (131_072, 8, 1)
        );
    }

    #[test]
    fn a_generated_key_file_has_its_cost_and_opens() -> anyhow::Result<()> {
        let master = Key::new()?;
        let file = keyfile(&master, "pw")?;
        assert_eq!(
            (file.kdf.as_str(), file.n, file.r, file.p),
            ("scrypt", 16, 8, 1)
        );
        assert_eq!(file.salt.len(), SALT_LEN);
        let Unwrapped::Opened(opened) = file.unwrap_master_key(&"pw")? else {
            anyhow::bail!("the password must open the generated key file");
        };
        assert_eq!(opened.to_keys(), master.to_keys());
        Ok(())
    }

    #[test]
    fn opens_keyfile_with_non_utf8_password() -> anyhow::Result<()> {
        use crate::repository::credentials::Credentials;

        let master = Key::new()?;
        let password = b"plain\xffpassword";
        let file = keyfile(&master, password)?;
        let Credentials::Password(password) = Credentials::password(password) else {
            unreachable!();
        };
        let Unwrapped::Opened(opened) = file.unwrap_master_key(password.as_ref()).unwrap() else {
            panic!("password bytes should open the key file");
        };
        assert_eq!(opened.to_keys(), master.to_keys());
        Ok(())
    }

    fn store(be: &Arc<dyn WriteBackend>, keyfile: &KeyFile) -> Id {
        let data = serde_json::to_vec(keyfile).unwrap();
        let id = hash(&data);
        be.write_new(FileType::Key, &id, Bytes::from(data)).unwrap();
        id
    }

    struct Repo {
        _dir: hodd_test_fixture::TestDir,
        be: Arc<dyn WriteBackend>,
        master: Key,
        config: Vec<u8>,
    }

    fn repo() -> anyhow::Result<Repo> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let be: Arc<dyn WriteBackend> = Arc::new(LocalBackend::new(dir.path().to_str().unwrap()));
        be.create().unwrap();
        let master = Key::new()?;
        let config = master.encrypt_data(b"{}").unwrap();
        Ok(Repo {
            _dir: dir,
            be,
            master,
            config,
        })
    }

    #[test]
    fn a_stray_key_before_the_right_one_is_passed_over() -> anyhow::Result<()> {
        let master = Key::new()?;
        let config = master.encrypt_data(b"{}")?;
        let mut listing = Vec::new();
        let mut files = std::collections::HashMap::new();
        for key in [Key::new()?, Key::new()?, master] {
            let data = Bytes::from(serde_json::to_vec(&keyfile(&key, "pw")?)?);
            let id = hash(&data);
            listing.push((id, u32::try_from(data.len())?));
            _ = files.insert(id, data);
        }
        let [(first, _), (second, _), (good, _)] = listing.as_slice() else {
            unreachable!();
        };
        let (first, second, good) = (*first, *second, *good);
        let be = ScriptedBackend::new(move |call| match *call {
            Call::List(FileType::Key) => Ok(Reply::List(listing.clone())),
            Call::Read(FileType::Key, id, limit) => {
                let data = &files[&id];
                crate::check_at_most(FileType::Key, &id, data.len() as u64, limit)?;
                Ok(Reply::Bytes(data.clone()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(4);

        let found = search(&be, "pw", &config)?;
        assert_eq!(*found.id, good);
        assert_eq!(found.key.decrypt_data(&config)?, b"{}");
        assert_eq!(
            found
                .passed_over
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            [first, second]
        );
        for (_, problem) in &found.passed_over {
            assert!(
                problem.contains("the config does not authenticate"),
                "{problem}"
            );
        }
        Ok(())
    }

    #[test]
    fn key_search_reports_untried_files_without_rejecting_password() -> anyhow::Result<()> {
        let master = Key::new()?;
        let config = master.encrypt_data(b"{}")?;
        let mut listed = Vec::new();
        let mut wrong_keys = std::collections::HashMap::new();
        for _ in 0..MAX_KEY_FILES_PER_OPEN {
            let bytes = Bytes::from(serde_json::to_vec(&keyfile(&master, "other")?)?);
            let id = hash(&bytes);
            listed.push((id, u32::try_from(bytes.len())?));
            _ = wrong_keys.insert(id, bytes);
        }
        let right = serde_json::to_vec(&keyfile(&master, "pw")?)?;
        listed.push((hash(&right), u32::try_from(right.len())?));
        let be = ScriptedBackend::new(move |call| match *call {
            Call::List(FileType::Key) => Ok(Reply::List(listed.clone())),
            Call::Read(FileType::Key, id, _) => Ok(Reply::Bytes(wrong_keys[&id].clone())),
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(MAX_KEY_FILES_PER_OPEN + 1);

        let err = search(&be, "pw", &config).unwrap_err();
        assert!(err.is_code(KEY_FILES_UNUSABLE));
        assert_eq!(err.context_value("omitted"), Some("1"));
        Ok(())
    }

    #[test]
    fn listed_sizes_bound_reads_and_allow_shorter_keys() -> anyhow::Result<()> {
        let master = Key::new()?;
        let config = master.encrypt_data(b"{}")?;
        let key = Bytes::from(serde_json::to_vec(&keyfile(&master, "pw")?)?);
        let good = hash(&key);
        let size = u32::try_from(key.len())?;
        let oversized = Id::random()?;
        let be = ScriptedBackend::new(move |call| match *call {
            Call::List(FileType::Key) => Ok(Reply::List(vec![(oversized, 2), (good, size + 1)])),
            Call::Read(FileType::Key, id, limit) => {
                let data = if id == oversized {
                    Bytes::from_static(b"oversized")
                } else {
                    assert_eq!(id, good);
                    key.clone()
                };
                crate::check_at_most(FileType::Key, &id, data.len() as u64, limit)?;
                Ok(Reply::Bytes(data))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        });

        let found = search(&be, "pw", &config)?;
        let calls = be.calls();
        assert!(
            matches!(
                calls.as_slice(),
                [Call::List(FileType::Key), Call::Read(FileType::Key, first, 2), Call::Read(FileType::Key, second, limit)]
                    if *first == oversized && *second == good && *limit == size + 1
            ),
            "{calls:?}"
        );
        assert_eq!(*found.id, good);
        assert_eq!(
            found.passed_over,
            vec![(
                oversized,
                "it exceeds its listed size of 2 bytes".to_string()
            )]
        );
        Ok(())
    }

    #[test]
    fn only_strays_report_the_config_mismatch() -> anyhow::Result<()> {
        let r = repo()?;
        _ = store(&r.be, &keyfile(&Key::new()?, "pw")?);
        let err = search(&r.be, "pw", &r.config).unwrap_err();
        assert!(err.is_code(CONFIG_UNDER_NO_KEY), "{err}");
        assert!(!err.is_incorrect_password());
        Ok(())
    }

    #[test]
    fn a_wrong_password_is_c002() -> anyhow::Result<()> {
        let r = repo()?;
        _ = store(&r.be, &keyfile(&r.master, "pw")?);
        let err = search(&r.be, "other", &r.config).unwrap_err();
        assert!(err.is_incorrect_password(), "{err}");
        Ok(())
    }

    #[test]
    fn truncated_keys_are_reported_not_blamed_on_the_password() -> anyhow::Result<()> {
        for len in [0, 15, 20, 31] {
            let r = repo()?;
            let mut damaged = keyfile(&r.master, "pw")?;
            damaged.data.truncate(len);
            let damaged_id = store(&r.be, &damaged);
            _ = store(&r.be, &keyfile(&Key::new()?, "other")?);
            let err = search(&r.be, "pw", &r.config).unwrap_err();
            assert!(err.is_code(KEY_FILES_UNUSABLE), "{len}: {err}");
            assert!(
                err.to_string().contains(&damaged_id.to_hex().to_string()),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_truncated_key_beside_the_right_one_does_not_stop_the_search() -> anyhow::Result<()> {
        let master = Key::new()?;
        let config = master.encrypt_data(b"{}")?;
        let mut damaged = keyfile(&master, "pw")?;
        damaged.data.truncate(20);
        let damaged = Bytes::from(serde_json::to_vec(&damaged)?);
        let good = Bytes::from(serde_json::to_vec(&keyfile(&master, "pw")?)?);
        let damaged_id = hash(&damaged);
        let good_id = hash(&good);
        let listing = vec![
            (damaged_id, u32::try_from(damaged.len())?),
            (good_id, u32::try_from(good.len())?),
        ];
        let be = ScriptedBackend::new(move |call| match *call {
            Call::List(FileType::Key) => Ok(Reply::List(listing.clone())),
            Call::Read(FileType::Key, id, limit) => {
                let data = if id == damaged_id {
                    &damaged
                } else {
                    assert_eq!(id, good_id);
                    &good
                };
                crate::check_at_most(FileType::Key, &id, data.len() as u64, limit)?;
                Ok(Reply::Bytes(data.clone()))
            }
            _ => panic!("unexpected backend call: {call:?}"),
        })
        .with_call_count(3);

        let found = search(&be, "pw", &config)?;
        assert_eq!(*found.id, good_id);
        let [(id, problem)] = found.passed_over.as_slice() else {
            anyhow::bail!("expected one skipped key, got {:?}", found.passed_over);
        };
        assert_eq!(*id, damaged_id);
        assert_eq!(
            problem,
            "its encrypted master key is shorter than its nonce and MAC"
        );
        Ok(())
    }

    #[test]
    fn invalid_envelopes_are_unusable() -> anyhow::Result<()> {
        let cases: [fn(&mut KeyFile); 5] = [
            |k| k.kdf = "argon2".to_string(),
            |k| k.salt.truncate(16),
            |k| k.n = 17,
            |k| k.n = 1 << 30,
            |k| k.data[..16].fill(0),
        ];
        for (i, edit) in cases.into_iter().enumerate() {
            let mut keyfile = keyfile(&Key::new()?, "pw")?;
            edit(&mut keyfile);
            assert!(
                matches!(
                    keyfile.unwrap_master_key(&"pw").unwrap(),
                    Unwrapped::Unusable(_)
                ),
                "case {i}"
            );
        }
        Ok(())
    }

    #[test]
    fn malformed_master_key_diagnostic_omits_plaintext() -> anyhow::Result<()> {
        let mut file = keyfile(&Key::new()?, "pw")?;
        let wrapping_key = Key::derive(b"pw", &file.salt, TEST_COST)?;
        file.data = wrapping_key.encrypt_data(br#"{"mac":"secret-value"}"#)?;
        let Unwrapped::Unusable(problem) = file.unwrap_master_key(&"pw")? else {
            anyhow::bail!("expected unusable key file");
        };
        assert!(problem.contains("master key JSON"));
        assert!(!problem.contains("secret-value"));
        Ok(())
    }

    #[test]
    fn an_invalid_master_key_payload_is_unusable_not_a_panic() -> anyhow::Result<()> {
        let mut keyfile = keyfile(&Key::new()?, "pw")?;
        let params_key = Key::derive(b"pw", &keyfile.salt, TEST_COST)?;
        let master = Key::new()?;
        let (encrypt, k, r) = master.to_keys();
        for (encrypt, k, r, expected) in [
            (&encrypt[..31], k, r, "has a 31-byte encryption key"),
            (encrypt, &k[..15], r, "has a 15-byte MAC k"),
            (encrypt, k, &r[..15], "has a 15-byte MAC r"),
            (&[0; 32][..], k, r, "has an all-zero encryption key"),
            (encrypt, &[0; 16][..], r, "has an all-zero MAC k"),
            (encrypt, k, &[0; 16][..], "has an all-zero MAC r"),
        ] {
            let invalid = KeyFilePayload {
                encrypt,
                mac: Mac { k, r },
            };
            keyfile.data = seal_master_key(&params_key, &invalid)?;
            let Unwrapped::Unusable(problem) = keyfile.unwrap_master_key(&"pw")? else {
                anyhow::bail!("expected unusable key file");
            };
            assert!(problem.contains("authenticates"), "{problem}");
            assert!(problem.contains(expected), "{problem}");
        }
        Ok(())
    }

    #[test]
    fn a_misnamed_key_is_skipped_and_reported() -> anyhow::Result<()> {
        let r = repo()?;
        let data = serde_json::to_vec(&keyfile(&r.master, "pw")?).unwrap();
        let wrong = Id::random()?;
        r.be.write_new(FileType::Key, &wrong, Bytes::from(data))
            .unwrap();
        let err = search(&r.be, "pw", &r.config).unwrap_err();
        assert!(err.is_code(KEY_FILES_UNUSABLE), "{err}");
        assert!(err.to_string().contains("hash"), "{err}");
        Ok(())
    }

    /// Serde would quote the offending value, which in a key file can be a hostname or
    /// username; the diagnostic carries only its position.
    #[test]
    fn a_malformed_key_file_diagnostic_omits_field_values() -> anyhow::Result<()> {
        let r = repo()?;
        let mut json = serde_json::to_value(keyfile(&r.master, "pw")?)?;
        json["N"] = serde_json::json!("private-host-name");
        let data = serde_json::to_vec(&json)?;
        let id = hash(&data);
        let size = u32::try_from(data.len())?;
        r.be.write_new(FileType::Key, &id, Bytes::from(data))?;
        let Err(problem) = read_key_file(&r.be, &id, size, &sink())? else {
            anyhow::bail!("a key file with a string cost must not parse");
        };
        assert!(
            problem.starts_with("is not a key file (line 1, column "),
            "{problem}"
        );
        assert!(!problem.contains("private-host-name"), "{problem}");
        Ok(())
    }

    #[test]
    fn no_key_files_is_not_a_wrong_password() -> anyhow::Result<()> {
        let r = repo()?;
        let err = search(&r.be, "pw", &r.config).unwrap_err();
        assert!(err.is_code(KEY_FILES_UNUSABLE), "{err}");
        Ok(())
    }

    #[test]
    fn a_truncated_config_fails_before_any_key() -> anyhow::Result<()> {
        let r = repo()?;
        _ = store(&r.be, &keyfile(&r.master, "pw")?);
        assert!(search(&r.be, "pw", &r.config[..20]).is_err());
        Ok(())
    }
}
