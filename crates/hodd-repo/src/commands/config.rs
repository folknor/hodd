//! `config` subcommand
use bytesize::ByteSize;
use derive_setters::Setters;
use serde::Serialize;
use serde_with::{DisplayFromStr, serde_as};

use crate::{
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{ConfigFile, configfile::Chunker},
};

#[serde_as]
#[derive(Debug, Clone, Copy, Default, Serialize, Setters)]
#[serde(rename_all = "kebab-case")]
#[setters(into)]
#[non_exhaustive]
/// Options for the `config` command, used to set repository-wide options
pub struct ConfigOptions {
    /// Set repository version. Allowed versions: 1,2
    pub set_version: Option<u32>,

    /// Set chunker to use. Allowed chunkers: ``rabin``, ``fixed_size``.
    /// See [`ConfigFile::chunker`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_chunker: Option<Chunker>,

    /// Set the chunk size. For the rabin chunker this is the average chunk size.
    /// See [`ConfigFile::chunk_size`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_chunk_size: Option<ByteSize>,

    /// Set the minimum chunk size. Only used for the rabin chunker.
    /// See [`ConfigFile::chunk_min_size`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_chunk_min_size: Option<ByteSize>,

    /// Set the maximum chunk size. Only used for the rabin chunker.
    /// See [`ConfigFile::chunk_max_size`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_chunk_max_size: Option<ByteSize>,

    /// Set compression level. Allowed levels are 1 to 22 and -1 to -7, see <https://facebook.github.io/zstd/>.
    /// Note that 0 equals to no compression
    pub set_compression: Option<i32>,

    /// Record the append-only setting in the repository config.
    pub set_append_only: Option<bool>,

    /// Set the base target size for tree packs. The target grows with the repository.
    /// See [`ConfigFile::packsize`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_treepack_size: Option<ByteSize>,

    /// Set the target size ceiling for tree packs. A written pack can exceed its target.
    /// See [`ConfigFile::packsize`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_treepack_size_limit: Option<ByteSize>,

    /// Set the factor multiplied by the square root of the total tree pack size in bytes.
    /// See [`ConfigFile::packsize`] for the default.
    pub set_treepack_growfactor: Option<u32>,

    /// Set the base target size for data packs. The target grows with the repository.
    /// See [`ConfigFile::packsize`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_datapack_size: Option<ByteSize>,

    /// Set the factor multiplied by the square root of the total data pack size in bytes.
    /// See [`ConfigFile::packsize`] for the default.
    pub set_datapack_growfactor: Option<u32>,

    /// Set the target size ceiling for data packs. A written pack can exceed its target.
    /// See [`ConfigFile::packsize`] for the default.
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub set_datapack_size_limit: Option<ByteSize>,

    /// Do an extra verification by decompressing/decrypting all data before uploading to the repository.
    /// See [`ConfigFile::extra_verify`] for the default.
    pub set_extra_verify: Option<bool>,
}

impl ConfigOptions {
    /// Apply the [`ConfigOptions`] to a given [`ConfigFile`]
    ///
    /// # Arguments
    ///
    /// * `config` - The config to apply the options to
    ///
    /// # Errors
    ///
    /// * If the version is not supported
    /// * If the version is lower than the current version
    /// * If compression is set for a v1 repo
    /// * If the compression level is not supported
    /// * If the size is too large
    /// * If the resulting config fails [`ConfigFile::validate`]
    ///
    /// On error `config` is left unchanged.
    pub fn apply(&self, config: &mut ConfigFile) -> RusticResult<()> {
        let mut candidate = config.clone();
        self.apply_unchecked(&mut candidate)?;
        candidate.validate()?;
        *config = candidate;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn apply_unchecked(&self, config: &mut ConfigFile) -> RusticResult<()> {
        if let Some(version) = self.set_version {
            // only allow versions 1 and 2
            let range = 1..=2;

            if !range.contains(&version) {
                return Err(RusticError::new(
                    ErrorKind::Unsupported,
                    "Config version unsupported. Allowed versions are `{allowed_versions}`. You provided `{current_version}`. Please use a supported version. ",
                )
                .attach_context("current_version", version.to_string())
                .attach_context("allowed_versions", format!("{range:?}")));
            } else if version < config.version {
                return Err(RusticError::new(
                    ErrorKind::Unsupported,
                    "Downgrading config version is unsupported. You provided `{new_version}` which is smaller than `{current_version}`. Please use a version that is greater or equal to the current one.",
                )
                .attach_context("current_version", config.version.to_string())
                .attach_context("new_version", version.to_string()));
            }

            config.version = version;
        }

        if let Some(chunker) = self.set_chunker {
            config.chunker = Some(chunker);
        }

        if let Some(size) = self.set_chunk_size {
            config.chunk_size = Some(checked_size(size, "chunk_size")?);
        }

        if let Some(size) = self.set_chunk_min_size {
            config.chunk_min_size = Some(checked_size(size, "chunk_min_size")?);
        }

        if let Some(size) = self.set_chunk_max_size {
            config.chunk_max_size = Some(checked_size(size, "chunk_max_size")?);
        }

        if let Some(compression) = self.set_compression {
            if config.version == 1 && compression != 0 {
                return Err(RusticError::new(
                    ErrorKind::Unsupported,
                    "Compression `{compression}` unsupported for v1 repos.",
                )
                .attach_context("compression", compression.to_string()));
            }

            let range = zstd::compression_level_range();
            if !range.contains(&compression) {
                return Err(RusticError::new(
                    ErrorKind::Unsupported,
                    "Compression level `{compression}` is unsupported. Allowed levels are `{allowed_levels}`. Please use a supported level.",
                )
                .attach_context("compression", compression.to_string())
                .attach_context("allowed_levels", format!("{range:?}")));
            }
            config.compression = Some(compression);
        }

        if let Some(append_only) = self.set_append_only {
            config.append_only = Some(append_only);
        }

        if let Some(size) = self.set_treepack_size {
            config.treepack_size = Some(checked_size(size, "treepack_size")?);
        }
        if let Some(factor) = self.set_treepack_growfactor {
            config.treepack_growfactor = Some(factor);
        }
        if let Some(size) = self.set_treepack_size_limit {
            config.treepack_size_limit = Some(checked_size(size, "treepack_size_limit")?);
        }

        if let Some(size) = self.set_datapack_size {
            config.datapack_size = Some(checked_size(size, "datapack_size")?);
        }
        if let Some(factor) = self.set_datapack_growfactor {
            config.datapack_growfactor = Some(factor);
        }
        if let Some(size) = self.set_datapack_size_limit {
            config.datapack_size_limit = Some(checked_size(size, "datapack_size_limit")?);
        }

        if let Some(extra_verify) = self.set_extra_verify {
            config.extra_verify = Some(extra_verify);
        }

        Ok(())
    }
}

fn checked_size<T>(size: ByteSize, field: &'static str) -> RusticResult<T>
where
    T: TryFrom<u64, Error = std::num::TryFromIntError>,
{
    T::try_from(size.as_u64()).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Size `{size}` is too large for config field `{field}`.",
            err,
        )
        .attach_context("size", size.to_string())
        .attach_context("field", field)
    })
}
