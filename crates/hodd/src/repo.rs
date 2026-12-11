//! Opening the repository: backend choice, hodd's own existence probe, error mapping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use rustic_backend::BackendOptions;
use rustic_core::{
    Credentials, OpenStatus, ProgressBars, Repository, RepositoryBackends, RepositoryOptions,
    RusticError, WriteBackend,
};

use crate::exit::Exit;
use crate::rest::{Probe, RestBackend, probe_config, redact};

/// `rest:...` goes to hodd's REST backend, anything else to rustic_backend's local one.
pub fn backends(url: &str, options: &BTreeMap<String, String>) -> Result<RepositoryBackends> {
    if let Some(rest) = url.strip_prefix("rest:") {
        let be: Arc<dyn WriteBackend> =
            Arc::new(RestBackend::new(rest, options).map_err(|e| anyhow!(e.display_log()))?);
        return Ok(RepositoryBackends::new(be, None));
    }
    let local = url.strip_prefix("local:").unwrap_or(url);
    BackendOptions::default()
        .repository(local)
        .options(options.clone())
        .to_backends()
        .map_err(|e| anyhow!(e.display_log()))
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
    let local = Path::new(url.strip_prefix("local:").unwrap_or(url));
    if local.join("config").is_file() {
        Ok(())
    } else {
        Err((
            Exit::RepoMissing,
            format!("repository {} does not exist", local.display()),
        ))
    }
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
