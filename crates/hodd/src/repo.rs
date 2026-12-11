//! Opening the repository: backend choice, hodd's own existence probe, error mapping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use hodd_repo::backends::LocalBackend;
use hodd_repo::{
    Credentials, Open, OpenStatus, ProgressBars, Repository, RepositoryBackends, RepositoryOptions,
    RusticError, WriteBackend,
};

use crate::exit::Exit;
use crate::rest::{Probe, RestBackend, probe_config, redact};

/// Open the backend selected by the repository location.
pub fn backends(url: &str, options: &BTreeMap<String, String>) -> Result<RepositoryBackends> {
    if let Some(rest) = url.strip_prefix("rest:") {
        let be: Arc<dyn WriteBackend> =
            Arc::new(RestBackend::new(rest, options).map_err(|e| anyhow!(e.display_log()))?);
        return Ok(RepositoryBackends::new(be));
    }
    let local = LocalBackend::new(local_path(url)?, options.clone())
        .map_err(|e| anyhow!(e.display_log()))?;
    Ok(RepositoryBackends::new(Arc::new(local)))
}

/// Repository existence, classified for exit codes (docs/design.md §7).
pub fn probe(url: &str, options: &BTreeMap<String, String>) -> Result<(), (Exit, String)> {
    if let Some(rest) = url.strip_prefix("rest:") {
        return match probe_config(rest, options) {
            Probe::Exists => Ok(()),
            Probe::Missing => Err((
                Exit::RepoMissing,
                format!("repository {} does not exist (404 on config)", redact(rest)),
            )),
            Probe::Denied(s) => Err((Exit::Fatal, format!("repository access denied (HTTP {s})"))),
            Probe::Other(e) => Err((Exit::Fatal, format!("repository probe failed: {e}"))),
        };
    }
    let local = Path::new(local_path(url).map_err(|e| (Exit::Fatal, e.to_string()))?);
    if local.join("config").is_file() {
        Ok(())
    } else {
        Err((
            Exit::RepoMissing,
            format!("repository {} does not exist", local.display()),
        ))
    }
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
    for (id, problem) in keys {
        text.push_str(&format!("\n  key {}: {problem}", id.to_hex().as_str()));
    }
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
            assert_eq!(local_path(path).unwrap(), path);
        }
        assert_eq!(local_path("local:repo:daily").unwrap(), "repo:daily");
    }

    #[test]
    fn unsupported_schemes_are_fatal_in_backend_and_probe() {
        let options = BTreeMap::new();
        for url in ["s3:bucket", "s3:/bucket", "s3://bucket", "repo:daily"] {
            assert!(backends(url, &options).is_err());
            assert!(matches!(probe(url, &options), Err((Exit::Fatal, _))));
        }
    }
}
