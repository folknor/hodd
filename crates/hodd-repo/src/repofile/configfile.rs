use std::{fmt, ops::RangeInclusive, str::FromStr};

use mzstd::Level;
use serde::{Deserialize, Serialize};

use crate::{
    backend::FileType,
    blob::{BlobType, packer::PackSizing},
    chunker::{ChunkerParams, rabin::check_polynomial},
    define_new_id_struct,
    error::{ErrorKind, RusticError, RusticResult},
    impl_repofile,
    repofile::RepoFile,
};

pub(crate) mod constants {
    use crate::units::{KIB_USIZE, MIB_U32, MIB_USIZE};

    /// Default Tree size
    pub(crate) const DEFAULT_TREE_SIZE: u32 = 4 * MIB_U32;

    /// Default Data size
    pub(crate) const DEFAULT_DATA_SIZE: u32 = 32 * MIB_U32;

    /// the default factor used for repo-size dependent pack size.
    /// 32 * sqrt(reposize in bytes) = 1 MB * sqrt(reposize in GB)
    pub(crate) const DEFAULT_GROW_FACTOR: u32 = 32;

    /// The default (average) size of a chunk = 1 MiB.
    pub(crate) const DEFAULT_CHUNK_SIZE: usize = MIB_USIZE;
    /// The default minimum size of a chunk = 512 kiB.
    pub(crate) const DEFAULT_CHUNK_MIN_SIZE: usize = 512 * KIB_USIZE;
    /// The default maximum size of a chunk = 8 MiB.
    pub(crate) const DEFAULT_CHUNK_MAX_SIZE: usize = 8 * MIB_USIZE;
}

/// The repository versions hodd opens: restic's two.
pub(crate) const SUPPORTED_VERSIONS: RangeInclusive<u32> = 1..=2;

/// The version `init` writes: the one with compression.
pub(crate) const INIT_VERSION: u32 = 2;

define_new_id_struct!(RepositoryId, "repository");
impl_repofile!(ConfigId, FileType::Config, ConfigFile);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[allow(
    missing_copy_implementations,
    reason = "a repository's config is handed around by reference, not copied"
)]
/// The repository config as stored: the wire form, read once at open and written once
/// at init. Nothing uses it directly; [`RepoConfig::parse`] turns it into the settings
/// hodd works with.
///
/// Fields restic or rustic write that hodd has no use for (`append_only`, the pack-size
/// tolerance percents) are not kept: hodd never rewrites a config it read, and serde
/// ignores unknown fields on read.
pub struct ConfigFile {
    /// Repository version.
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
    /// will be reached on average for chunks. Defaults to 1 MiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunk_size: Option<usize>,

    /// The minimum chunk size. For Rabin chunking, this defines the minimum chunk size before chunks are defined by
    /// the Rabin fingerprint. Defaults to 512 KiB.
    /// Has no effect for `FixedSized` chunking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunk_min_size: Option<usize>,

    /// The maximum chunk size. For Rabin chunking, this defines the maximum chunk size, i.e. the size when chunks are cut
    /// even if no cut point has been identified by the Rabin fingerprint. Defaults to 8 MiB.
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

    /// Maximum targeted tree pack size, capped at hodd's pack target ceiling.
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

    /// Maximum targeted data pack size, capped at hodd's pack target ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) datapack_size_limit: Option<u32>,

    /// Do an extra verification by decompressing/decrypting all data before uploading
    /// to the repository. Defaults to true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) extra_verify: Option<bool>,
}

impl ConfigFile {
    #[must_use]
    /// A config of `version` with `id` and the chunker polynomial `poly`, every other
    /// setting left to its default.
    pub fn new(version: u32, id: RepositoryId, poly: u64) -> Self {
        Self {
            version,
            id,
            chunker: None,
            chunker_polynomial: poly,
            chunk_size: None,
            chunk_min_size: None,
            chunk_max_size: None,
            is_hot: None,
            compression: None,
            treepack_size: None,
            treepack_growfactor: None,
            treepack_size_limit: None,
            datapack_size: None,
            datapack_growfactor: None,
            datapack_size_limit: None,
            extra_verify: None,
        }
    }

    /// Get the chunker polynomial
    #[must_use]
    pub fn poly(&self) -> u64 {
        self.chunker_polynomial
    }
}

/// A repository config hodd can use, every default resolved and every value checked:
/// the only form the rest of the crate sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoConfig {
    /// The id identifying the repository.
    pub id: RepositoryId,
    version: u32,
    chunker: ChunkerParams,
    compression: Option<Level>,
    tree_packs: PackSizing,
    data_packs: PackSizing,
    extra_verify: bool,
}

impl RepoConfig {
    /// The one rule for a usable config: checks that hodd can use `file` and stock restic
    /// can open it, and resolves its settings.
    ///
    /// `open` parses the config it reads; `init` parses the config it built before writing
    /// anything, so it never publishes one `open` would refuse.
    ///
    /// This checks the decoded config, not Go's JSON decoding of it: a config only a key
    /// holder can write that spells the hex with JSON escapes or repeats a field under
    /// another letter case can still read differently in restic. No restic, rustic or hodd
    /// writer emits either, so no wire-level parity check is kept.
    ///
    /// A version 1 config compresses nothing whatever its `compression` field says, as
    /// restic and rustic read it.
    ///
    /// `PackSizing::resolve` clamps stored pack size limits to `PACK_TARGET_CEILING`
    /// in `blob/packer.rs` to bound hodd's pack assembly memory. A stored limit gives
    /// writers permission to grow up to it, so smaller writes respect it and hodd can
    /// open valid repositories created by other tools. Stock restic ignores these
    /// fields. `Config` in `internal/restic/config.go` has only `version`, `id`
    /// and `chunker_polynomial`.
    ///
    /// # Errors
    ///
    /// * If the config is the hot part of a split repository
    /// * If the version is not 1 or 2
    /// * If a version 2 compression level is outside what zstd accepts
    /// * If the chunker polynomial is reducible, or unusable by the Rabin chunker
    /// * If the chunk sizes are unusable by the configured chunker
    /// * If a pack size or pack size limit is zero
    pub fn parse(file: &ConfigFile) -> RusticResult<Self> {
        // first: a hot half is unusable whatever else it holds, and saying so is the
        // useful diagnosis
        if file.is_hot == Some(true) {
            return Err(RusticError::new(
                ErrorKind::Repository,
                "This repository is the hot part of a split repository. hodd cannot open it.",
            ));
        }
        if !SUPPORTED_VERSIONS.contains(&file.version) {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Repository config version `{version}` is not supported. Supported versions are `{supported}`.",
            )
            .attach_context("version", file.version.to_string())
            .attach_context("supported", format!("{SUPPORTED_VERSIONS:?}")));
        }
        let compression = match (file.version, file.compression) {
            (1, _) | (_, Some(0)) => None,
            (_, None) => Some(Level::DEFAULT),
            (_, Some(level)) => Some(Level::try_from(level).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Unsupported,
                    "The repository's compression level `{level}` is not one zstd accepts.",
                    err,
                )
                .attach_context("level", level.to_string())
            })?),
        };
        check_polynomial(
            file.chunker_polynomial,
            file.chunker.unwrap_or_default() == Chunker::Rabin,
        )?;
        let chunker = ChunkerParams::from_config(file)?;
        let tree_packs = PackSizing::resolve(
            file.treepack_size.unwrap_or(constants::DEFAULT_TREE_SIZE),
            file.treepack_growfactor
                .unwrap_or(constants::DEFAULT_GROW_FACTOR),
            file.treepack_size_limit.unwrap_or(u32::MAX),
            "treepack",
        )?;
        let data_packs = PackSizing::resolve(
            file.datapack_size.unwrap_or(constants::DEFAULT_DATA_SIZE),
            file.datapack_growfactor
                .unwrap_or(constants::DEFAULT_GROW_FACTOR),
            file.datapack_size_limit.unwrap_or(u32::MAX),
            "datapack",
        )?;
        Ok(Self {
            id: file.id,
            version: file.version,
            chunker,
            compression,
            tree_packs,
            data_packs,
            extra_verify: file.extra_verify.unwrap_or(true),
        })
    }

    /// The repository version.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The chunker parameters.
    pub(crate) fn chunker(&self) -> ChunkerParams {
        self.chunker
    }

    /// The zstd level files and blobs are written with; `None` writes them uncompressed.
    pub(crate) fn compression(&self) -> Option<Level> {
        self.compression
    }

    /// Whether to decrypt and decompress every write again before it is sent.
    pub(crate) fn extra_verify(&self) -> bool {
        self.extra_verify
    }

    /// The pack sizing of `blob` packs.
    pub(crate) fn packs(&self, blob: BlobType) -> PackSizing {
        match blob {
            BlobType::Tree => self.tree_packs,
            BlobType::Data => self.data_packs,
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
    use crate::{
        Id, blob::packer::PACK_TARGET_CEILING, chunker::rabin::TEST_POLY,
        commands::config::ConfigOptions,
    };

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
        assert_eq!(config.poly(), TEST_POLY);
        let config: ConfigFile = serde_json::from_str(&config_json("3DA3358B4DC173")).unwrap();
        assert_eq!(config.poly(), TEST_POLY);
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
            serde_json::to_value(ConfigFile::new(2, RepositoryId::default(), TEST_POLY)).unwrap();
        assert_eq!(written["chunker_polynomial"], "3da3358b4dc173");
    }

    #[test]
    fn apply_refuses_a_config_open_would_refuse_and_leaves_it_alone() {
        let mut config = ConfigFile::new(2, RepositoryId::default(), 0);
        config.chunker = Some(Chunker::FixedSize);
        _ = RepoConfig::parse(&config).unwrap();
        let before = config.clone();
        let opts = ConfigOptions {
            set_chunker: Some(Chunker::Rabin),
            ..ConfigOptions::default()
        };
        assert!(opts.apply(&mut config).is_err());
        assert_eq!(config, before);
    }

    #[test]
    fn init_version_is_supported() {
        assert!(SUPPORTED_VERSIONS.contains(&INIT_VERSION));
    }

    #[test]
    fn compression_resolves_as_restic_reads_it() {
        let parse = |version, compression| {
            let mut config = ConfigFile::new(version, RepositoryId::default(), TEST_POLY);
            config.compression = compression;
            RepoConfig::parse(&config).map(|parsed| parsed.compression())
        };
        assert_eq!(parse(2, None).unwrap(), Some(Level::DEFAULT));
        assert_eq!(parse(2, Some(0)).unwrap(), None);
        assert_eq!(parse(2, Some(-5)).unwrap(), Level::try_from(-5).ok());
        assert!(parse(2, Some(99)).is_err());
        assert_eq!(parse(1, None).unwrap(), None);
        assert_eq!(parse(1, Some(5)).unwrap(), None);
        assert!(parse(3, None).is_err());
    }

    #[test]
    fn pack_sizing_is_checked_and_capped_at_parse() {
        let mut config = ConfigFile::new(2, RepositoryId::default(), TEST_POLY);
        config.datapack_size_limit = Some(u32::MAX);
        config.datapack_size = Some(u32::MAX);
        let parsed = RepoConfig::parse(&config).unwrap();
        assert_eq!(
            parsed.packs(BlobType::Data),
            PackSizing::resolve(PACK_TARGET_CEILING, 32, PACK_TARGET_CEILING, "datapack").unwrap()
        );
        config.treepack_size = Some(0);
        assert!(RepoConfig::parse(&config).is_err());
        config.treepack_size = None;
        config.datapack_size_limit = Some(0);
        assert!(RepoConfig::parse(&config).is_err());
    }
}
