//! `init` subcommand

use std::sync::Arc;

use log::debug;

use crate::{
    backend::{FileType, WriteBackend, check_at_most},
    chunker::rabin::random_poly,
    commands::{
        config::ConfigOptions,
        key::{KeyOptions, key_file},
    },
    crypto::{CryptoKey, aespoly1305::Key, hasher::hash},
    error::{ErrorCode, ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::{
        ConfigFile, RepoConfig,
        configfile::{INIT_VERSION, RepositoryId},
        keyfile::{Unwrapped, read_key_file},
    },
    repository::{ReadWarningSink, Repository, log_read_warning},
};

/// Initialize a new repository with a password.
///
/// The key is published before the config, so that an init that stops in between can be
/// finished by a retry with the same password: the one usable key it left behind holds the
/// master key. A config published first would be encrypted under a master key that is lost
/// if the key file never arrives. Nobody could open that repository or resume the init, and
/// the client of an append-only server could not remove the config.
///
/// The price is a race that config first does not have, since only one of two inits can
/// create the config: two inits of one backend at the same time can both publish a key.
/// Then either both see the other's key and give up, and every retry refuses the two keys,
/// or one succeeds and the other leaves a stray key, possibly after the repository has been
/// used. [`Repository::open`] tries further keys, but stock restic stops at the first key
/// the password opens and fails if that is the stray one. Listing the keys again around the
/// key write narrows the race and does not close it, so concurrent initialization of the
/// same backend requires external serialization.
///
/// # Errors
///
/// * If no polynomial could be found in one million tries.
/// * If the config options are invalid or give a config this version cannot use.
/// * If config or snapshot files exist, or an existing key cannot be resumed.
/// * If writing fails, or another writer published a conflicting config or key.
///
/// # Returns
///
/// The master key and the config.
pub(crate) fn init<S>(
    repo: &Repository<S>,
    password: &[u8],
    key_opts: &KeyOptions,
    config_opts: &ConfigOptions,
) -> RusticResult<(Key, RepoConfig)> {
    let repo_id = RepositoryId::from(Id::random()?);
    let chunker_poly = random_poly()?;
    let mut config = ConfigFile::new(INIT_VERSION, repo_id, chunker_poly);
    // parsed before anything is written: what `open` would refuse must not be published
    let parsed = config_opts.apply(&mut config)?;

    let config_json = serde_json::to_vec(&config).map_err(|err| {
        RusticError::with_source(ErrorKind::Internal, "Failed to serialize the config.", err)
            .ask_report()
    })?;

    repo.be.create()?;
    // Use the same listing policy as open. For local repositories this excludes
    // symbolic links and non-canonical names that stock restic may enumerate.
    for tpe in [FileType::Config, FileType::Snapshot] {
        if !repo.be.list(tpe)?.is_empty() {
            return Err(RusticError::new(
                ErrorKind::Configuration,
                "`{name}` already holds `{dir}` files. A repository is only created where there is none.",
            )
            .attach_context("name", repo.name.clone())
            .attach_context("dir", tpe.dirname()));
        }
    }

    let keys = repo.be.list_with_size(FileType::Key)?;
    let invalid_keys = || {
        RusticError::new(
            ErrorKind::Configuration,
            "`{name}` already holds `keys` files. Resuming init requires a single key that opens with this password and an empty backup store.",
        )
        .attach_context("name", repo.name.clone())
    };
    let (key, key_id, key_data) = match keys.as_slice() {
        [] => {
            let key = Key::new()?;
            let (id, data) = key_file(key_opts, password, &key)?;
            (key, *id, data)
        }
        [(id, size)] => {
            // A missing config in a repository with backup data is not an interrupted init.
            if !repo.be.list(FileType::Index)?.is_empty()
                || !repo.be.list(FileType::Pack)?.is_empty()
            {
                return Err(invalid_keys());
            }
            let warnings: ReadWarningSink = Arc::new(log_read_warning);
            let (key_file, data) =
                read_key_file(&repo.be, id, *size, &warnings)?.map_err(|_| invalid_keys())?;
            let key = match key_file.unwrap_master_key(&password)? {
                Unwrapped::Opened(key) => key,
                Unwrapped::Rejected => {
                    return Err(RusticError::new(
                        ErrorKind::Credentials,
                        "No key authenticated with the supplied password. Please check your password and \
                         try again.",
                    )
                    .attach_error_code(ErrorCode::IncorrectPassword));
                }
                Unwrapped::Unusable(problem) => {
                    return Err(RusticError::new(
                        ErrorKind::Configuration,
                        "`{name}` cannot resume init because its existing key is unusable: {problem}",
                    )
                    .attach_context("name", repo.name.clone())
                    .attach_context("problem", problem));
                }
            };
            (key, *id, data)
        }
        _ => return Err(invalid_keys()),
    };
    let config_data = key.encrypt_data(&config_json)?;
    // Refuse before publishing either: a key or config over its stored ceiling would be
    // published and then refused by the next open.
    check_at_most(
        FileType::Key,
        &key_id,
        key_data.len() as u64,
        FileType::Key.max_stored(),
    )?;
    check_at_most(
        FileType::Config,
        &hash(&config_data),
        config_data.len() as u64,
        FileType::Config.max_stored(),
    )?;

    // Deriving a new key takes a while, and another init may have come first meanwhile. Its
    // key shows here even if it is done, since the key is written before the config.
    if !repo
        .be
        .list(FileType::Key)?
        .iter()
        .eq(keys.iter().map(|(id, _)| id))
    {
        return Err(RusticError::new(
            ErrorKind::Configuration,
            "The key files of `{name}` changed during init, so another init may be running. This one stopped before writing a key or config. Retry once no other init is running.",
        )
        .attach_context("name", repo.name.clone()));
    }
    // Re-publish identical bytes on resume so the local backend repeats any failed
    // directory sync before we make the config visible.
    repo.be.write_new(FileType::Key, &key_id, key_data)?;
    debug!("key {key_id} successfully published.");
    // A different key here can make stock restic pick the wrong master key.
    if repo.be.list(FileType::Key)? != [key_id] {
        return Err(invalid_keys());
    }
    repo.be
        .write_new(FileType::Config, &hash(&config_data), config_data.into())?;
    debug!("repository {repo_id} successfully created.");

    Ok((key, parsed))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{
        Credentials, KeyOptions, Repository, RepositoryOptions,
        backend::{FILE_EXISTS, WriteBackend},
        backends::LocalBackend,
        commands::config::ConfigOptions,
        id::Id,
    };

    use super::*;

    fn repo(dir: &std::path::Path) -> Repository<()> {
        let be: Arc<dyn WriteBackend> = Arc::new(LocalBackend::new(dir.to_str().unwrap()));
        Repository::new(&RepositoryOptions::default(), be)
    }

    #[test]
    fn init_key_write_failure_leaves_no_config_and_can_be_retried() -> anyhow::Result<()> {
        use crate::backend::scripted::{Call, Reply, ScriptedBackend};

        let dir = hodd_test_fixture::TestDir::new()?;
        let local = Arc::new(LocalBackend::new(
            dir.path()
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test directory"))?,
        ));
        let target = local.clone();
        let failing = ScriptedBackend::new(move |call| match call {
            Call::Create => target.create().map(|()| Reply::Written),
            Call::List(tpe) => {
                crate::backend::ReadBackend::list_with_size(&*target, *tpe).map(Reply::List)
            }
            Call::WriteNew(FileType::Key, _, _) => Err(RusticError::new(
                ErrorKind::InputOutput,
                "injected key write failure",
            )),
            Call::WriteNew(tpe, id, data) => target
                .write_new(*tpe, id, data.clone())
                .map(|()| Reply::Written),
            _ => panic!("unexpected backend call: {call:?}"),
        });
        let failing = Repository::new(&RepositoryOptions::default(), Arc::new(failing));
        let opts = KeyOptions::cheap_kdf();
        let config = ConfigOptions::default();
        let err = init(&failing, b"pw", &opts, &config).unwrap_err();
        assert!(err.display_log().contains("injected key write failure"));
        let local = Repository::new(&RepositoryOptions::default(), local);
        assert_eq!(local.be.list(FileType::Config)?, Vec::<Id>::new());
        let _ = init(&local, b"pw", &opts, &config)?;
        let _open = local.open(&Credentials::password("pw"))?;
        Ok(())
    }

    #[test]
    fn init_writes_nothing_once_another_key_has_appeared() -> anyhow::Result<()> {
        use crate::backend::scripted::{Call, Reply, ScriptedBackend};
        use std::sync::atomic::{AtomicBool, Ordering};

        let other = Id::random()?;
        let listed = AtomicBool::new(false);
        let racing = ScriptedBackend::new(move |call| match call {
            Call::Create => Ok(Reply::Written),
            Call::List(FileType::Key) if listed.swap(true, Ordering::Relaxed) => {
                Ok(Reply::List(vec![(other, 1)]))
            }
            Call::List(_) => Ok(Reply::List(Vec::new())),
            _ => panic!("unexpected backend call: {call:?}"),
        });
        let racing = Repository::new(&RepositoryOptions::default(), Arc::new(racing));
        let err = init(
            &racing,
            b"pw",
            &KeyOptions::cheap_kdf(),
            &ConfigOptions::default(),
        )
        .unwrap_err();
        assert!(err.display_log().contains("changed during init"), "{err}");
        Ok(())
    }

    #[test]
    fn interrupted_init_resumes_with_the_published_key() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let r = repo(dir.path());
        r.be.create()?;
        let opts = KeyOptions::cheap_kdf();
        let config_opts = ConfigOptions::default();
        let (id, bytes) = key_file(&opts, b"pw", &Key::new()?)?;
        r.be.write_new(FileType::Key, &id, bytes)?;

        let err = init(&r, b"wrong", &opts, &config_opts).unwrap_err();
        assert!(err.is_incorrect_password(), "{err}");
        assert!(err.display_log().contains("check your password"), "{err}");
        assert!(
            !err.display_log().contains("already holds `keys` files"),
            "{err}"
        );
        assert_eq!(r.be.list(FileType::Config)?, Vec::<Id>::new());
        let (_, config) = init(&r, b"pw", &opts, &config_opts)?;
        assert_eq!(r.be.list(FileType::Key)?, [*id]);
        assert_eq!(r.open(&Credentials::password("pw"))?.config(), &config);
        Ok(())
    }

    #[test]
    fn interrupted_init_reports_why_the_existing_key_is_unusable() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let r = repo(dir.path());
        r.be.create()?;
        let opts = KeyOptions::cheap_kdf();
        let (_, bytes) = key_file(&opts, b"pw", &Key::new()?)?;
        let mut key_json: serde_json::Value = serde_json::from_slice(bytes.as_ref())?;
        key_json["kdf"] = serde_json::Value::String("unsupported".into());
        let bytes = serde_json::to_vec(&key_json)?;
        let id = hash(&bytes);
        r.be.write_new(FileType::Key, &id, bytes.into())?;

        let err = init(&r, b"pw", &opts, &ConfigOptions::default()).unwrap_err();
        let rendered = err.display_log();
        assert!(rendered.contains("existing key is unusable"), "{rendered}");
        assert!(rendered.contains("unsupported"), "{rendered}");
        assert!(
            !rendered.contains("already holds `keys` files"),
            "{rendered}"
        );
        assert_eq!(r.be.list(FileType::Config)?, Vec::<Id>::new());
        Ok(())
    }

    #[test]
    fn init_refuses_a_repository_with_a_key() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let r = repo(dir.path());
        r.be.create().unwrap();
        r.be.write_new(FileType::Key, &Id::random()?, b"{}".to_vec().into())
            .unwrap();
        let err = init(
            &r,
            b"pw",
            &KeyOptions::cheap_kdf(),
            &ConfigOptions::default(),
        )
        .unwrap_err();
        assert!(err.display_log().contains("holds `keys` files"), "{err}");
        assert_eq!(r.be.list(FileType::Config).unwrap(), Vec::<Id>::new());
        Ok(())
    }

    #[test]
    fn init_refuses_a_key_open_would_refuse_before_publishing() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let r = repo(dir.path());
        let ceiling = FileType::Key.max_stored() as usize;
        let opts = KeyOptions::cheap_kdf().hostname("h".repeat(ceiling));
        let err = init(&r, b"pw", &opts, &ConfigOptions::default()).unwrap_err();
        assert!(err.is_code(crate::FILE_TOO_LARGE), "{err}");
        assert_eq!(r.be.list(FileType::Key)?, Vec::<Id>::new());
        assert_eq!(r.be.list(FileType::Config)?, Vec::<Id>::new());
        Ok(())
    }

    #[test]
    fn init_then_open_with_the_password() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (_, config) = init(
            &repo(dir.path()),
            b"pw",
            &KeyOptions::cheap_kdf(),
            &ConfigOptions::default(),
        )
        .unwrap();
        let open = repo(dir.path()).open(&Credentials::password("pw")).unwrap();
        assert_eq!(open.config(), &config);
        Ok(())
    }

    #[test]
    fn write_new_accepts_identical_bytes_and_refuses_others() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let r = repo(dir.path());
        r.be.create().unwrap();
        let id = Id::random()?;
        r.be.write_new(FileType::Config, &id, b"one".to_vec().into())
            .unwrap();
        r.be.write_new(FileType::Config, &id, b"one".to_vec().into())
            .unwrap();
        let err =
            r.be.write_new(FileType::Config, &id, b"two".to_vec().into())
                .unwrap_err();
        assert!(err.is_code(FILE_EXISTS), "{err}");
        assert_eq!(
            &r.be
                .read_full_at_most(FileType::Config, &id, FileType::Config.max_stored())
                .unwrap()[..],
            b"one"
        );
        Ok(())
    }
}
