//! Repository config options for `init`
use crate::ByteSize;

#[cfg(test)]
use crate::repofile::configfile::Chunker;

use crate::{
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{ConfigFile, RepoConfig},
};

#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
/// Settings for a new repository's config. Unset options keep the defaults
/// [`RepoConfig::parse`] resolves; the version is always the one `init` writes.
pub struct ConfigOptions {
    /// Set chunker to use. Allowed chunkers: ``rabin``, ``fixed_size``. Defaults to Rabin.
    #[cfg(test)]
    pub(crate) set_chunker: Option<Chunker>,

    /// Set the chunk size. For the rabin chunker this is the average chunk size.
    #[cfg(test)]
    pub(crate) set_chunk_size: Option<ByteSize>,

    /// Set the zstd compression level: 1 to 22, or a negative level for faster
    /// compression. 0 stores data uncompressed.
    pub set_compression: Option<i32>,

    /// Set the base target size for data packs. The target grows with the repository.
    pub set_datapack_size: Option<ByteSize>,

    /// Set the factor multiplied by the square root of the total data pack size in bytes.
    pub set_datapack_growfactor: Option<u32>,

    /// Set the target size ceiling for data packs. A written pack can exceed its target.
    pub set_datapack_size_limit: Option<ByteSize>,
}

impl ConfigOptions {
    /// Writes the options into `config` and parses the result.
    ///
    /// # Errors
    ///
    /// * If a size does not fit its config field
    /// * If the resulting config fails [`RepoConfig::parse`]
    ///
    /// On error `config` is left unchanged.
    pub(crate) fn apply(&self, config: &mut ConfigFile) -> RusticResult<RepoConfig> {
        let mut candidate = config.clone();
        self.write(&mut candidate)?;
        let parsed = RepoConfig::parse(&candidate)?;
        *config = candidate;
        Ok(parsed)
    }

    fn write(&self, config: &mut ConfigFile) -> RusticResult<()> {
        #[cfg(test)]
        if let Some(chunker) = self.set_chunker {
            config.chunker = Some(chunker);
        }
        #[cfg(test)]
        if let Some(size) = self.set_chunk_size {
            config.chunk_size = Some(checked_size(size, "chunk_size")?);
        }
        if let Some(compression) = self.set_compression {
            config.compression = Some(compression);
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
        Ok(())
    }
}

fn checked_size<T>(size: ByteSize, field: &'static str) -> RusticResult<T>
where
    T: TryFrom<u64, Error = std::num::TryFromIntError>,
{
    T::try_from(size.as_u64()).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InvalidInput,
            "Size `{size}` is too large for config field `{field}`.",
            err,
        )
        .attach_context("size", size.to_string())
        .attach_context("field", field)
    })
}
