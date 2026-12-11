//! Opening the repository: backend choice, hodd's own existence probe, error mapping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use hodd_repo::backends::LocalBackend;
use hodd_repo::{
    Credentials, FileType, Open, OpenStatus, ProgressBars, ReadBackend, Repository,
    RepositoryBackends, RepositoryOptions, RusticError, WriteBackend,
};
use reqwest::Url;

use crate::exit::Exit;
use crate::rest::{Probe, RestBackend, probe_config, redact};

/// A validated repository location from configuration or a worker job.
#[derive(Clone)]
pub enum RepoLocation {
    Rest(Url),
    Local(PathBuf),
}

impl std::fmt::Debug for RepoLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rest(_) => f.debug_tuple("Rest").finish_non_exhaustive(),
            Self::Local(path) => f.debug_tuple("Local").field(path).finish(),
        }
    }
}

impl RepoLocation {
    pub fn parse(location: &str) -> Result<Self> {
        if let Some(rest) = location.strip_prefix("rest:") {
            let url = Url::parse(rest).map_err(|e| anyhow!("invalid REST repository URL: {e}"))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(anyhow!("REST repository URL must use HTTP or HTTPS"));
            }
            return Ok(Self::Rest(url));
        }
        Ok(Self::Local(local_path(location)?.into()))
    }

    pub fn backends(&self, options: &BTreeMap<String, String>) -> Result<RepositoryBackends> {
        let backend: Arc<dyn WriteBackend> = match self {
            Self::Rest(url) => Arc::new(
                RestBackend::new(url.as_str(), options).map_err(|e| anyhow!(e.display_log()))?,
            ),
            Self::Local(path) => Arc::new(local_backend(path, options)?),
        };
        Ok(RepositoryBackends::new(backend))
    }

    /// Repository existence, classified for exit codes (docs/design.md §7).
    pub fn probe(&self, options: &BTreeMap<String, String>) -> Result<(), (Exit, String)> {
        match self {
            Self::Rest(url) => match probe_config(url.as_str(), options) {
                Probe::Exists => Ok(()),
                Probe::Missing => Err((
                    Exit::RepoMissing,
                    format!(
                        "repository {} does not exist (404 on config)",
                        redact(url.as_str())
                    ),
                )),
                Probe::Denied(s) => {
                    Err((Exit::Fatal, format!("repository access denied (HTTP {s})")))
                }
                Probe::Other(e) => Err((Exit::Fatal, format!("repository probe failed: {e}"))),
            },
            Self::Local(path) => {
                let backend =
                    local_backend(path, options).map_err(|e| (Exit::Fatal, e.to_string()))?;
                let configs = backend
                    .list(FileType::Config)
                    .map_err(|e| (Exit::Fatal, e.display_log()))?;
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

fn local_backend(path: &Path, options: &BTreeMap<String, String>) -> Result<LocalBackend> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow!("local repository path must be valid UTF-8"))?;
    LocalBackend::new(path, options.clone()).map_err(|e| anyhow!(e.display_log()))
}

pub fn backends(url: &str, options: &BTreeMap<String, String>) -> Result<RepositoryBackends> {
    RepoLocation::parse(url)?.backends(options)
}

/// A colon before the first path separator introduces a scheme, except in an
/// absolute Windows drive path. `local:` explicitly accepts any path.
fn local_path(url: &str) -> Result<&str> {
    if let Some(path) = url.strip_prefix("local:") {
        return Ok(path);
    }
    let first = url.split(['/', '\\']).next().unwrap_or_default();
    if let Some((scheme, _)) = first.split_once(':') {
        let drive = matches!(url.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic());
        if !drive {
            return Err(anyhow!("unsupported repository scheme {scheme:?}"));
        }
    }
    Ok(url)
}

pub fn options(cache_dir: Option<PathBuf>) -> RepositoryOptions {
    match cache_dir {
        Some(d) => RepositoryOptions::default().cache_dir(d),
        None => RepositoryOptions::default().no_cache(true),
    }
}

/// Maps an open error to an exit code.
pub fn classify(e: &RusticError) -> Exit {
    if e.is_incorrect_password() {
        Exit::WrongPassword
    } else {
        Exit::Fatal
    }
}

pub fn open<P: ProgressBars>(
    url: &str,
    options: &BTreeMap<String, String>,
    password: &str,
    cache_dir: Option<PathBuf>,
    pb: P,
) -> Result<Repository<OpenStatus>, (Exit, String)> {
    let be = backends(url, options).map_err(|e| (Exit::Fatal, format!("{e:#}")))?;
    Repository::new_with_progress(&self::options(cache_dir), &be, pb)
        .and_then(|r| r.open(&Credentials::password(password)))
        .map_err(|e| (classify(&e), e.display_log()))
}

/// The warning for key files the open passed over, or `None` if it passed over none.
///
/// It names no key to hint: the key that opened is the host's, and the owner restores with
/// a separate key (docs/design.md §8). It reports one open only; an empty list does not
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
    use super::*;

    #[test]
    fn local_repository_paths() {
        for path in [
            "repo",
            r"C:\repo",
            "C:/repo",
            r"\\server\share\repo",
            "/srv/repo:daily",
            "./repo:daily",
        ] {
            assert!(matches!(
                RepoLocation::parse(path).unwrap(),
                RepoLocation::Local(p) if p == Path::new(path)
            ));
        }
        assert!(matches!(
            RepoLocation::parse("local:repo:daily").unwrap(),
            RepoLocation::Local(p) if p == Path::new("repo:daily")
        ));
    }

    #[test]
    fn unsupported_schemes_are_rejected() {
        let options = BTreeMap::new();
        for url in ["s3:bucket", "s3:/bucket", "s3://bucket", "repo:daily"] {
            assert!(RepoLocation::parse(url).is_err());
            assert!(backends(url, &options).is_err());
        }
    }

    #[test]
    fn rest_locations_require_an_http_url() {
        assert!(matches!(
            RepoLocation::parse("rest:https://example.test/db").unwrap(),
            RepoLocation::Rest(url) if url.path() == "/db"
        ));
        for location in ["rest:", "rest:https://", "rest:ftp://example.test/db"] {
            assert!(RepoLocation::parse(location).is_err());
        }
    }

    #[test]
    fn local_probe_distinguishes_missing_config_from_filesystem_errors() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("repo");
        let location = RepoLocation::Local(path.clone());
        let options = BTreeMap::new();

        assert!(matches!(
            location.probe(&options),
            Err((Exit::RepoMissing, _))
        ));
        #[cfg(unix)]
        {
            std::fs::write(&path, b"not a directory").unwrap();
            assert!(matches!(location.probe(&options), Err((Exit::Fatal, _))));
            std::fs::remove_file(&path).unwrap();
        }

        let config = path.join("config");
        std::fs::create_dir_all(&config).unwrap();
        assert!(matches!(location.probe(&options), Err((Exit::Fatal, _))));

        std::fs::remove_dir(&config).unwrap();
        std::fs::write(&config, b"config").unwrap();
        assert!(location.probe(&options).is_ok());
    }
}
