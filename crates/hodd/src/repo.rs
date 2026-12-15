//! Opening the repository: backend choice, hodd's own existence probe, error mapping.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use hodd_repo::backends::LocalBackend;
use hodd_repo::{
    Credentials, FileType, Open, OpenStatus, ReadBackend, ReadWarningSink, Repository,
    RepositoryOptions, RusticError, WriteBackend,
};
use serde::{Deserialize, Serialize};

use crate::exit::Exit;
use crate::rest::{Budget, Probe, REST_PREFIX, RestBackend, RestTarget, probe_config};

/// The resolved repository target shared by config, the worker job and repository access.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum RepoTarget {
    Rest(RestTarget),
    Local(#[serde(with = "native_path")] PathBuf),
}

impl std::fmt::Display for RepoTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rest(target) => std::fmt::Display::fmt(target, f),
            Self::Local(path) => write!(f, "{}{}", LocalBackend::PREFIX, path.display()),
        }
    }
}

// Serde's PathBuf codec requires Unicode. The worker runs on the same host and
// can carry the operating system's native path representation.
mod native_path {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        path.as_os_str().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        let path = PathBuf::from(OsString::deserialize(deserializer)?);
        if !path.is_absolute() {
            return Err(serde::de::Error::custom(
                "expected a resolved local repository path",
            ));
        }
        Ok(path)
    }
}

impl RepoTarget {
    /// Whether two locations name the same endpoint: REST by scheme, host, effective port
    /// and path with the trailing slash the backend adds (userinfo, query and fragment
    /// ignored, nothing decoded); local by normalized path, or by the resolved directory when
    /// both exist. Endpoints that differ but reach the same storage are not detected.
    pub fn same_endpoint(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Rest(a), Self::Rest(b)) => a.base() == b.base(),
            (Self::Local(a), Self::Local(b)) => {
                // Lexical normalization only decides the comparison, conservatively; the
                // backend still opens the path as written.
                crate::state::normalize(a) == crate::state::normalize(b)
                    || matches!(
                        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
                        (Ok(a), Ok(b)) if a == b
                    )
            }
            _ => false,
        }
    }

    pub fn backend(&self) -> Result<Arc<dyn WriteBackend>> {
        self.backend_with_read_warnings(None, None)
    }

    fn backend_with_read_warnings(
        &self,
        read_warnings: Option<ReadWarningSink>,
        budget: Option<Budget>,
    ) -> Result<Arc<dyn WriteBackend>> {
        let backend: Arc<dyn WriteBackend> = match self {
            Self::Rest(target) => Arc::new(
                RestBackend::new(target, budget)
                    .map_err(|err| anyhow::Error::new(*err))?
                    .with_read_warnings(read_warnings),
            ),
            Self::Local(path) => Arc::new(LocalBackend::new(path)),
        };
        Ok(backend)
    }

    /// Repository existence, classified for exit codes. A `budget`
    /// bounds REST waits; a local repository ignores it.
    pub fn probe(
        &self,
        read_warnings: Option<&ReadWarningSink>,
        budget: Option<&Budget>,
    ) -> Result<(), (Exit, String)> {
        match self {
            Self::Rest(target) => match probe_config(target, read_warnings, budget) {
                Probe::Exists => Ok(()),
                Probe::Missing => Err((
                    Exit::RepoMissing,
                    format!(
                        "repository {} does not exist (404 on config)",
                        target.base()
                    ),
                )),
                Probe::Denied(s) => Err((
                    Exit::Fatal,
                    format!("repository {} access denied (HTTP {s})", target.base()),
                )),
                Probe::Other(e) => Err((
                    Exit::Fatal,
                    format!("repository {} probe failed: {e}", target.base()),
                )),
            },
            Self::Local(path) => {
                let failed = |cause| {
                    (
                        Exit::Fatal,
                        format!("repository {} probe failed: {cause}", path.display()),
                    )
                };
                let backend = LocalBackend::new(path);
                let configs = backend
                    .list(FileType::Config)
                    .map_err(|e| failed(e.display_log()))?;
                if configs.is_empty() {
                    return Err((
                        Exit::RepoMissing,
                        format!("repository {} does not exist", path.display()),
                    ));
                }
                Ok(())
            }
        }
    }
}

pub fn rest_url(location: &str) -> Option<&str> {
    location.strip_prefix(REST_PREFIX)
}

/// A colon before the first path separator introduces a scheme, except in a
/// Windows drive path. `local:` explicitly accepts any path.
pub fn local_path(url: &str) -> Result<&str> {
    if let Some(path) = url.strip_prefix(LocalBackend::PREFIX) {
        return Ok(path);
    }
    let first = url.split(['/', '\\']).next().unwrap_or_default();
    if first.contains(':') && !hodd_vss::path::has_drive_prefix(url.as_bytes()) {
        return Err(anyhow!("unsupported repository scheme"));
    }
    Ok(url)
}

/// Maps an open error to an exit code: the one classification for every open, so
/// `snapshots` and `backup` agree. A config that vanishes between the listing and its read
/// is a read error (1), not missing. Creating a repository (`init`) has no table code: a
/// failure to create or resume is 1, and 12 is only a password failing an open.
fn classify(e: &RusticError) -> Exit {
    if e.is_incorrect_password() {
        Exit::WrongPassword
    } else if e.is_repository_config_missing() {
        Exit::RepoMissing
    } else {
        Exit::Fatal
    }
}

/// A repository open failure with its original cause.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("preparing the repository backend failed")]
    Backend(#[source] anyhow::Error),
    #[error("opening the repository failed")]
    Repository(#[source] Box<RusticError>),
}

impl OpenError {
    /// Render the failure at consumers that report an exit code and a message.
    pub fn into_report(self) -> (Exit, String) {
        match self {
            Self::Backend(err) => {
                let message = err
                    .downcast_ref::<RusticError>()
                    .map_or_else(|| format!("{err:#}"), RusticError::display_log);
                (Exit::Fatal, message)
            }
            Self::Repository(err) => (classify(&err), err.display_log()),
        }
    }
}

pub fn open(
    target: &RepoTarget,
    credentials: &Credentials,
    cache_dir: Option<PathBuf>,
    read_warnings: ReadWarningSink,
    budget: Option<Budget>,
) -> Result<Repository<OpenStatus>, (Exit, String)> {
    open_typed(target, credentials, cache_dir, read_warnings, budget)
        .map_err(OpenError::into_report)
}

pub fn open_typed(
    target: &RepoTarget,
    credentials: &Credentials,
    cache_dir: Option<PathBuf>,
    read_warnings: ReadWarningSink,
    budget: Option<Budget>,
) -> Result<Repository<OpenStatus>, OpenError> {
    let be = target
        .backend_with_read_warnings(Some(Arc::clone(&read_warnings)), budget)
        .map_err(OpenError::Backend)?;
    let mut options = RepositoryOptions::default();
    if let Some(dir) = cache_dir {
        options = options.cache_dir(dir);
    }
    Repository::new(&options, be)
        .open_with_read_warnings(credentials, read_warnings)
        .map_err(OpenError::Repository)
}

/// The warning for key files the open passed over, or `None` if it passed over none.
///
/// It names no key to hint: the key that opened is the host's, and the owner restores with
/// a separate key. It reports one open only; an empty list does not
/// mean the key directory is clean.
pub fn passed_over_keys_warning<S: Open>(repo: &Repository<S>) -> Option<String> {
    let keys = repo.passed_over_keys();
    if keys.is_empty() {
        return None;
    }
    let mut text = String::from(
        "opening the repository with this host's password skipped key files. Depending on \
         which files restic reaches and which password is used, an unhinted restic restore \
         can fail. Investigate the listed files; for an owner restore, use `--key-hint` with \
         the full id of a key verified to open this repository with the owner's password.",
    );
    text.push_str(&hodd_repo::format_passed_over_keys(keys));
    Some(text)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::mpsc;
    use std::thread;

    use anyhow::Context;

    use super::*;
    use crate::rest::RestOptions;

    #[expect(
        clippy::disallowed_methods,
        reason = "test server thread: a thread that cannot start fails the test"
    )]
    fn scripted_rest_server(responses: Vec<&'static str>) -> (String, mpsc::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let addr = listener.local_addr().expect("the bound address");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for status in responses {
                let (mut stream, _) = listener.accept().expect("accept a connection");
                let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
                let mut lines = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).expect("read a request line") == 0 {
                        break;
                    }
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    lines.push(line);
                }
                tx.send(lines).expect("the receiver outlives the server");
                let reply =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                stream
                    .write_all(reply.as_bytes())
                    .expect("write the response");
            }
        });
        (format!("rest:http://{addr}/repo/"), rx)
    }

    fn request_lines(rx: &mpsc::Receiver<Vec<String>>) -> Vec<String> {
        rx.try_iter()
            .map(|lines| lines.into_iter().next().unwrap_or_default())
            .collect()
    }

    #[test]
    fn local_repository_paths() -> Result<()> {
        for path in [
            "repo",
            r"C:repo",
            "C:",
            r"C:\repo",
            "C:/repo",
            r"\\server\share\repo",
            "/srv/repo:daily",
            "./repo:daily",
        ] {
            assert_eq!(Path::new(local_path(path)?), Path::new(path));
        }
        assert_eq!(local_path("local:repo:daily")?, "repo:daily");
        Ok(())
    }

    #[test]
    fn unsupported_schemes_are_rejected() {
        for url in ["s3:bucket", "s3:/bucket", "s3://bucket", "repo:daily"] {
            assert!(local_path(url).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_local_path_roundtrips_and_opens() -> Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = hodd_test_fixture::TestDir::new()?;
        let path = root.path().join(OsStr::from_bytes(b"repo-\xff"));
        std::fs::create_dir(&path)?;
        std::fs::write(path.join(FileType::CONFIG_NAME), b"repository config")?;
        let encoded = serde_json::to_vec(&RepoTarget::Local(path.clone()))?;
        let decoded: RepoTarget = serde_json::from_slice(&encoded)?;
        assert!(matches!(&decoded, RepoTarget::Local(decoded_path) if *decoded_path == path));
        assert!(decoded.probe(None, None).is_ok());
        Ok(())
    }

    #[test]
    fn local_probe_distinguishes_missing_config_from_filesystem_errors() -> Result<()> {
        let root = hodd_test_fixture::TestDir::new()?;
        let path = root.path().join("repo");
        let location = RepoTarget::Local(path.clone());

        assert!(matches!(
            location.probe(None, None),
            Err((Exit::RepoMissing, _))
        ));
        #[cfg(unix)]
        {
            std::fs::write(&path, b"not a directory")?;
            assert!(matches!(location.probe(None, None), Err((Exit::Fatal, _))));
            std::fs::remove_file(&path)?;
        }

        let config = path.join(FileType::CONFIG_NAME);
        std::fs::create_dir_all(&config)?;
        assert!(matches!(location.probe(None, None), Err((Exit::Fatal, _))));

        std::fs::remove_dir(&config)?;
        std::fs::write(&config, b"config")?;
        assert!(location.probe(None, None).is_ok());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn local_probe_rejects_a_file_in_the_repository_path_prefix() -> Result<()> {
        let root = hodd_test_fixture::TestDir::new()?;
        let path = root.path().join("repo");
        std::fs::write(&path, b"not a directory")?;
        // The file as the repository itself, and as an ancestor deeper up the path.
        for repo in [path.clone(), path.join("nested").join("repo")] {
            let location = RepoTarget::Local(repo.clone());
            let Err((exit, _)) = location.probe(None, None) else {
                anyhow::bail!(
                    "a file in the repository path prefix of {} was treated as a missing repository",
                    repo.display()
                );
            };
            assert_eq!(exit, Exit::Fatal, "{}", repo.display());
        }
        Ok(())
    }

    #[test]
    fn rest_probe_404_is_repository_missing() -> Result<()> {
        let (url, rx) = scripted_rest_server(vec!["404 Not Found"]);
        let location = RepoTarget::Rest(RestTarget::new(
            rest_url(&url).context("scripted REST URL")?,
            RestOptions {
                retry: 1,
                ..RestOptions::default()
            },
        )?);

        let Err((exit, _)) = location.probe(None, None) else {
            anyhow::bail!("a REST config 404 was treated as an existing repository");
        };
        assert_eq!(exit, Exit::RepoMissing);
        assert_eq!(
            request_lines(&rx),
            vec!["head /repo/config http/1.1".to_owned()]
        );
        Ok(())
    }

    #[test]
    fn rest_probe_then_open_config_404_is_repository_missing() -> Result<()> {
        let (url, rx) = scripted_rest_server(vec!["200 OK", "404 Not Found"]);
        let location = RepoTarget::Rest(RestTarget::new(
            rest_url(&url).context("scripted REST URL")?,
            RestOptions {
                retry: 1,
                ..RestOptions::default()
            },
        )?);
        assert!(location.probe(None, None).is_ok());

        let warnings: ReadWarningSink = std::sync::Arc::new(|_| {});
        let result = open(
            &location,
            &Credentials::password(b"unused"),
            None,
            warnings,
            None,
        );
        let (exit, _) = match result {
            Err(failure) => failure,
            Ok(_) => return Err(anyhow!("repository open unexpectedly succeeded")),
        };
        assert_eq!(exit, Exit::RepoMissing);
        assert_eq!(
            request_lines(&rx),
            vec![
                "head /repo/config http/1.1".to_owned(),
                "head /repo/config http/1.1".to_owned(),
            ]
        );
        Ok(())
    }

    #[test]
    fn rest_config_read_404_after_successful_probe_is_fatal() -> Result<()> {
        let (url, rx) = scripted_rest_server(vec!["200 OK", "200 OK", "404 Not Found"]);
        let location = RepoTarget::Rest(RestTarget::new(
            rest_url(&url).context("scripted REST URL")?,
            RestOptions {
                retry: 1,
                ..RestOptions::default()
            },
        )?);
        assert!(location.probe(None, None).is_ok());

        let warnings: ReadWarningSink = std::sync::Arc::new(|_| {});
        let result = open(
            &location,
            &Credentials::password(b"unused"),
            None,
            warnings,
            None,
        );
        let (exit, _) = match result {
            Err(failure) => failure,
            Ok(_) => return Err(anyhow!("repository open unexpectedly succeeded")),
        };
        assert_eq!(exit, Exit::Fatal);
        assert_eq!(
            request_lines(&rx),
            vec![
                "head /repo/config http/1.1".to_owned(),
                "head /repo/config http/1.1".to_owned(),
                "get /repo/config http/1.1".to_owned(),
            ]
        );
        Ok(())
    }
}
