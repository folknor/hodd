use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{
    backend::FileType,
    blob::{BlobType, packer::PackSizeLimit},
    chunker::{ChunkerParams, rabin::check_polynomial},
    define_new_id_struct,
    error::{ErrorKind, RusticError, RusticResult},
    impl_repofile,
    repofile::RepoFile,
};

pub(super) mod constants {
    use crate::units::{KIB_USIZE, MIB_U32, MIB_USIZE};

    /// Default Tree size
    pub(super) const DEFAULT_TREE_SIZE: u32 = 4 * MIB_U32;

    /// Default Data size
    pub(super) const DEFAULT_DATA_SIZE: u32 = 32 * MIB_U32;

    /// the default factor used for repo-size dependent pack size.
    /// 32 * sqrt(reposize in bytes) = 1 MB * sqrt(reposize in GB)
    pub(super) const DEFAULT_GROW_FACTOR: u32 = 32;

    /// The default (average) size of a chunk = 1 MiB.
    pub(super) const DEFAULT_CHUNK_SIZE: usize = MIB_USIZE;
    /// The default minimum size of a chunk = 512 kiB.
    pub(super) const DEFAULT_CHUNK_MIN_SIZE: usize = 512 * KIB_USIZE;
    /// The default maximum size of a chunk = 8 MiB.
    pub(super) const DEFAULT_CHUNK_MAX_SIZE: usize = 8 * MIB_USIZE;
}

define_new_id_struct!(RepositoryId, "repository");
impl_repofile!(ConfigId, FileType::Config, ConfigFile);

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
#[allow(
    missing_copy_implementations,
    reason = "a repository's config is handed around by reference, not copied"
)]
/// The config file describes all repository-wide information.
///
/// It is usually saved in the repository as `config`
pub struct ConfigFile {
    /// Repository version. Currently 1 and 2 are supported
    pub version: u32,

    /// The [`Id`] identifying the repository
    pub id: RepositoryId,

    /// The chunker polynomial used to chunk data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunker: Option<Chunker>,

    /// The chunker polynomial used to chunk data in case of Rabin content defined chunking.
    /// Stored as a lowercase hex string, read with the rules of restic's parser.
    #[serde(with = "hex_polynomial")]
    pub chunker_polynomial: u64,

    /// The (average) chunk size. For `FixedSized` chunking, this is the chunk size, for Rabin chunking, this size
    /// will be reached on average for chunks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunk_size: Option<usize>,

    /// The minimum chunk size. For Rabin chunking, this defines the minimum chunk size before chunks are defined by
    /// the Rabin fingerprint.
    /// Has no effect for `FixedSized` chunking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunk_min_size: Option<usize>,

    /// The maximum chunk size. For Rabin chunking, this defines the maximum chunk size, i.e. the size when chunks are cut
    /// even if no cut point has been identified by the Rabin fingerprint.
    /// Has no effect for `FixedSized` chunking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunk_max_size: Option<usize>,

    /// Marker if this is a hot repository. If not set, this is no hot repository
    ///
    /// # Note
    ///
    /// When using hot/cold repositories, this is only set within the hot part of the repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_hot: Option<bool>,

    /// Append-only marker preserved for repository config compatibility.
    ///
    /// hodd treats this as metadata. Append-only protection is enforced by the
    /// backend, for example by rest-server's append-only mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_only: Option<bool>,

    /// Compression level
    ///
    /// # Note
    ///
    /// `Some(0)` means no compression. If not set, use the default compression:
    /// * for repository version 1, use no compression (as not supported)
    /// * for repository version 2, use the zstd default compression
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compression: Option<i32>,

    /// Size of tree packs. This will be enhanced by the `treepack_growfactor` depending on the repository size
    ///
    /// If not set, defaults to 4 MiB
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) treepack_size: Option<u32>,

    /// Grow factor to increase size of tree packs depending on the repository size
    ///
    /// If not set, defaults to `32`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) treepack_growfactor: Option<u32>,

    /// Maximum targeted tree pack size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) treepack_size_limit: Option<u32>,

    /// Size of data packs. This will be enhanced by the `datapack_growfactor` depending on the repository size
    ///
    /// If not set, defaults to `32 MiB`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) datapack_size: Option<u32>,

    /// Grow factor to increase size of data packs depending on the repository size
    ///
    /// If not set, defaults to `32`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) datapack_growfactor: Option<u32>,

    /// maximum targeted data pack size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) datapack_size_limit: Option<u32>,

    /// Minimum pack-size tolerance preserved in repository JSON for compatibility.
    /// hodd does not use it for pack sizing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_packsize_tolerate_percent: Option<u32>,

    /// Maximum pack-size tolerance preserved in repository JSON for compatibility.
    /// hodd does not use it for pack sizing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_packsize_tolerate_percent: Option<u32>,

    /// Do an extra verification by decompressing/decrypting all data before uploading to the repository
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) extra_verify: Option<bool>,
}

impl ConfigFile {
    #[must_use]
    /// Creates a new `ConfigFile`.
    ///
    /// # Arguments
    ///
    /// * `version` - The version of the repository
    /// * `id` - The id of the repository
    /// * `poly` - The chunker polynomial
    pub fn new(version: u32, id: RepositoryId, poly: u64) -> Self {
        Self {
            version,
            id,
            chunker_polynomial: poly,
            ..Self::default()
        }
    }

    /// Checks that hodd can use this config and stock restic can open it.
    ///
    /// `open` refuses a config failing this, and `ConfigOptions::apply` refuses to produce
    /// one, so `init` never publishes one.
    ///
    /// This checks the decoded config, not Go's JSON decoding of it: a config only a key
    /// holder can write that spells the hex with JSON escapes or repeats a field under
    /// another letter case can still read differently in restic. No restic, rustic or hodd
    /// writer emits either, so no wire-level parity check is kept.
    ///
    /// # Errors
    ///
    /// * If the config is the hot part of a split repository
    /// * If the version is not 1 or 2
    /// * If the chunker polynomial is reducible, or unusable by the Rabin chunker
    /// * If the chunk sizes are unusable by the configured chunker
    pub fn validate(&self) -> RusticResult<()> {
        // first: a hot half is unusable whatever else it holds, and saying so is the
        // useful diagnosis
        if self.is_hot == Some(true) {
            return Err(RusticError::new(
                ErrorKind::Repository,
                "This repository is the hot part of a split repository. hodd cannot open it.",
            ));
        }
        _ = self.zstd()?;
        let rabin = self.chunker() == Chunker::Rabin;
        check_polynomial(self.chunker_polynomial, rabin)?;
        _ = ChunkerParams::from_config(self)?;
        Ok(())
    }

    /// Get the chunker polynomial
    #[must_use]
    pub fn poly(&self) -> u64 {
        self.chunker_polynomial
    }

    /// Get the compression level
    ///
    /// # Errors
    ///
    /// * If the version is not supported
    pub fn zstd(&self) -> RusticResult<Option<i32>> {
        match (self.version, self.compression) {
            (1, _) | (2, Some(0)) => Ok(None),
            (2, None) => Ok(Some(0)), // use default (=0) zstd compression
            (2, Some(c)) => Ok(Some(c)),
            _ => Err(RusticError::new(
                ErrorKind::Unsupported,
                "Config version `{version}` not supported. Please make sure, that you use the correct version.",
            )
            .attach_context("version", self.version.to_string())),
        }
    }

    /// Whether to verify data by decompressing and decrypting it before writing. Defaults to true.
    #[must_use]
    pub fn extra_verify(&self) -> bool {
        self.extra_verify.unwrap_or(true) // default is to do the extra check
    }

    /// Get the repository's pack sizing parameters.
    ///
    /// The default base target is 4 MiB for tree packs and 32 MiB for data packs.
    /// Both default to a grow factor of 32 and a target ceiling of 4076 MiB.
    /// The pack sizer also caps explicitly configured ceilings at that maximum.
    ///
    /// # Arguments
    ///
    /// * `blob` - The blob type to get the pack size parameters for
    ///
    /// # Returns
    ///
    /// A tuple containing the pack size, the grow factor and the size limit
    #[must_use]
    pub fn packsize(&self, blob: BlobType) -> (u32, u32, u32) {
        match blob {
            BlobType::Tree => (
                self.treepack_size.unwrap_or(constants::DEFAULT_TREE_SIZE),
                self.treepack_growfactor
                    .unwrap_or(constants::DEFAULT_GROW_FACTOR),
                self.treepack_size_limit.unwrap_or(PackSizeLimit::MAX),
            ),
            BlobType::Data => (
                self.datapack_size.unwrap_or(constants::DEFAULT_DATA_SIZE),
                self.datapack_growfactor
                    .unwrap_or(constants::DEFAULT_GROW_FACTOR),
                self.datapack_size_limit.unwrap_or(PackSizeLimit::MAX),
            ),
        }
    }

    /// Get the chunker. Defaults to Rabin.
    #[must_use]
    pub fn chunker(&self) -> Chunker {
        self.chunker.unwrap_or_default()
    }

    /// Get the (average) chunk size. Defaults to 1 MiB.
    #[must_use]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size.unwrap_or(constants::DEFAULT_CHUNK_SIZE)
    }
    /// Get the minimum Rabin chunk size. Defaults to 512 KiB.
    #[must_use]
    pub fn chunk_min_size(&self) -> usize {
        self.chunk_min_size
            .unwrap_or(constants::DEFAULT_CHUNK_MIN_SIZE)
    }

    /// Get the maximum Rabin chunk size. Defaults to 8 MiB.
    #[must_use]
    pub fn chunk_max_size(&self) -> usize {
        self.chunk_max_size
            .unwrap_or(constants::DEFAULT_CHUNK_MAX_SIZE)
    }

    /// Determine if two [`ConfigFile`]s have compatible chunker parameters
    #[must_use]
    pub fn has_same_chunker(&self, other: &Self) -> bool {
        match self.chunker() {
            chunker if chunker != other.chunker() => false,
            Chunker::Rabin => {
                self.chunker_polynomial == other.chunker_polynomial
                    && self.chunk_size() == other.chunk_size()
                    && self.chunk_min_size() == other.chunk_min_size()
                    && self.chunk_max_size() == other.chunk_max_size()
            }
            Chunker::FixedSize => self.chunk_size() == other.chunk_size(),
        }
    }
}

/// The polynomial's wire form: a hex string, as restic's `chunker.Pol` writes and reads it.
mod hex_polynomial {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` signature"
    )]
    pub(super) fn serialize<S: Serializer>(poly: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{poly:x}"))
    }

    /// Go's `strconv.ParseUint(s, 16, 64)`: hex digits only, so no sign, `0x` prefix or
    /// underscore. `u64::from_str_radix` alone would take a leading `+`.
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let text = String::deserialize(d)?;
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(D::Error::custom(format!(
                "chunker polynomial `{text}` is not a hex number"
            )));
        }
        u64::from_str_radix(&text, 16).map_err(|_| {
            D::Error::custom(format!("chunker polynomial `{text}` does not fit 64 bits"))
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
/// Supported chunkers used to cut large files into Blobs.
pub enum Chunker {
    #[default]
    /// Rabin chunker - a content defined chunker (CDC) based on Rabin fingerprints
    Rabin,
    /// Fixed size chunker - makes chunks of a given fixed size
    FixedSize,
}

impl fmt::Display for Chunker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rabin => "rabin",
            Self::FixedSize => "fixed_size",
        })
    }
}

impl FromStr for Chunker {
    type Err = Box<RusticError>;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rabin" => Ok(Self::Rabin),
            "fixed_size" => Ok(Self::FixedSize),
            _ => Err(RusticError::new(
                ErrorKind::InvalidInput,
                "only ``rabin`` and ``fixed_size`` are valid chunkers",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Id, commands::config::ConfigOptions};

    const POLY: u64 = 0x003D_A335_8B4D_C173;

    #[test]
    fn chunker_display() {
        assert_eq!(Chunker::Rabin.to_string(), "rabin");
        assert_eq!(Chunker::FixedSize.to_string(), "fixed_size");
    }

    fn config_json(poly: &str) -> String {
        format!(
            r#"{{"version":2,"id":"{}","chunker_polynomial":"{poly}"}}"#,
            &*Id::default().to_hex()
        )
    }

    #[test]
    fn polynomial_reads_as_restic_does() {
        let config: ConfigFile = serde_json::from_str(&config_json("3da3358b4dc173")).unwrap();
        assert_eq!(config.poly(), POLY);
        let config: ConfigFile = serde_json::from_str(&config_json("3DA3358B4DC173")).unwrap();
        assert_eq!(config.poly(), POLY);
        for bad in [
            "",
            "+3da3358b4dc173",
            "0x3da3358b4dc173",
            "3da3_358b",
            "1ffffffffffffffff",
        ] {
            assert!(
                serde_json::from_str::<ConfigFile>(&config_json(bad)).is_err(),
                "{bad}"
            );
        }
        let written =
            serde_json::to_value(ConfigFile::new(2, RepositoryId::default(), POLY)).unwrap();
        assert_eq!(written["chunker_polynomial"], "3da3358b4dc173");
    }

    #[test]
    fn apply_refuses_a_config_open_would_refuse_and_leaves_it_alone() {
        let mut config = ConfigFile::new(2, RepositoryId::default(), 0);
        config.chunker = Some(Chunker::FixedSize);
        config.validate().unwrap();
        let before = config.clone();
        let opts = ConfigOptions {
            set_chunker: Some(Chunker::Rabin),
            ..ConfigOptions::default()
        };
        assert!(opts.apply(&mut config).is_err());
        assert_eq!(config, before);
    }
}
