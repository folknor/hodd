//! `init` subcommand

use log::info;

use crate::{
    backend::{FileType, WriteBackend},
    chunker::rabin::random_poly,
    commands::{
        config::ConfigOptions,
        key::{KeyOptions, key_file},
    },
    crypto::{CryptoKey, aespoly1305::Key, hasher::hash},
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::{ConfigFile, KeyId, configfile::RepositoryId},
    repository::Repository,
};

/// Initialize a new repository with a password.
///
/// Everything is built and checked in memory first. Then the repository must be empty (no
/// config, key or snapshot files, as restic requires), and the config is published before
/// the key, each only if its name is free:
///
/// * An `init` that loses a race with another one fails at the config and leaves no key
///   behind. A key the config was not written with would make the repository unopenable
///   for stock restic, which stops at the first key the password opens.
/// * A crash between the two writes leaves a config without a key: an empty repository no
///   one can open, which `init` refuses to reuse. Nothing was backed up into it.
/// * A write whose reply was lost is recognised on retry by its identical bytes
///   ([`WriteBackend::write_new`]).
///
/// # Errors
///
/// * If no polynomial could be found in one million tries.
/// * If the config options are invalid or give a config this version cannot use.
/// * If the repository is not empty.
/// * If writing fails, or another writer published a config or key first.
///
/// # Returns
///
/// The master key, the id of the key file and the config.
pub(crate) fn init<S>(
    repo: &Repository<S>,
    password: &str,
    key_opts: &KeyOptions,
    config_opts: &ConfigOptions,
) -> RusticResult<(Key, KeyId, ConfigFile)> {
    let repo_id = RepositoryId::from(Id::random());
    let chunker_poly = random_poly()?;
    let mut config = ConfigFile::new(2, repo_id, chunker_poly);
    config_opts.apply(&mut config)?;
    // what `open` would refuse must not be published
    _ = config.zstd()?;

    let key = Key::new();
    let config_json = serde_json::to_vec(&config).map_err(|err| {
        RusticError::with_source(ErrorKind::Internal, "Failed to serialize the config.", err)
            .ask_report()
    })?;
    let config_data = key.encrypt_data(&config_json)?;
    let (key_id, key_data) = key_file(key_opts, password, key)?;

    repo.be.create()?;
    // Checks what hodd's listing sees. On a local repository that excludes entries stock
    // restic would still enumerate (symbolic links, non-canonical names, e.g. from a
    // `cp -as` staged copy), so init over such a directory can leave restic a key it
    // tries first; hodd keeps one listing policy rather than a second one for init.
    for tpe in [FileType::Config, FileType::Key, FileType::Snapshot] {
        if !repo.be.list(tpe)?.is_empty() {
            return Err(RusticError::new(
                ErrorKind::Configuration,
                "`{name}` already holds `{dir}` files. A repository is only created where there is none.",
            )
            .attach_context("name", repo.name.clone())
            .attach_context("dir", tpe.dirname()));
        }
    }

    repo.be
        .write_new(FileType::Config, &hash(&config_data), config_data.into())?;
    repo.be.write_new(FileType::Key, &key_id, key_data)?;
    info!("key {key_id} successfully added.");
    info!("repository {repo_id} successfully created.");

    Ok((key, key_id, config))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{
        Credentials, KeyOptions, Repository, RepositoryBackends, RepositoryOptions,
        backend::{FILE_EXISTS, WriteBackend},
        backends::LocalBackend,
        commands::config::ConfigOptions,
        id::Id,
    };

    use super::*;

    fn repo(dir: &std::path::Path) -> Repository<()> {
        let be: Arc<dyn WriteBackend> =
            Arc::new(LocalBackend::new(dir.to_str().unwrap(), []).unwrap());
        Repository::new(
            &RepositoryOptions::default().no_cache(true),
            &RepositoryBackends::new(be),
        )
        .unwrap()
    }

    #[test]
    fn init_refuses_a_repository_with_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let r = repo(dir.path());
        r.be.create().unwrap();
        r.be.write_new(FileType::Key, &Id::random(), b"{}".to_vec().into())
            .unwrap();
        let err = init(&r, "pw", &KeyOptions::default(), &ConfigOptions::default()).unwrap_err();
        assert!(err.display_log().contains("holds `keys` files"), "{err}");
        assert_eq!(r.be.list(FileType::Config).unwrap(), Vec::<Id>::new());
    }

    #[test]
    fn init_then_open_with_the_password() {
        let dir = tempfile::tempdir().unwrap();
        let (_, key_id, _) = init(
            &repo(dir.path()),
            "pw",
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )
        .unwrap();
        let open = repo(dir.path()).open(&Credentials::password("pw")).unwrap();
        assert_eq!(open.key_id(), &Some(key_id));
    }

    #[test]
    fn write_new_accepts_identical_bytes_and_refuses_others() {
        let dir = tempfile::tempdir().unwrap();
        let r = repo(dir.path());
        r.be.create().unwrap();
        let id = Id::random();
        r.be.write_new(FileType::Config, &id, b"one".to_vec().into())
            .unwrap();
        r.be.write_new(FileType::Config, &id, b"one".to_vec().into())
            .unwrap();
        let err =
            r.be.write_new(FileType::Config, &id, b"two".to_vec().into())
                .unwrap_err();
        assert!(err.is_code(FILE_EXISTS), "{err}");
        assert_eq!(&r.be.read_full(FileType::Config, &id).unwrap()[..], b"one");
    }
}
