//! The pinned stock `restic` and `rest-server` releases that prove repositories hodd writes
//! stay restorable by stock restic.
//!
//! The versions come from `scripts/interop-versions.env`, the same file
//! `scripts/fetch-interop-bins.sh` reads, and the binaries from the checkout's gitignored
//! `interop-bin/`. Only Linux x86_64 assets are fetched; on any other host locating a tool is
//! an error, never a silent skip.

use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

/// The pins. The file states its grammar, which a test here enforces for every reader.
const VERSIONS: &str = include_str!("../../../scripts/interop-versions.env");

/// The pinned version for `key` (`RESTIC_VERSION`, `REST_SERVER_VERSION`).
///
/// # Errors
///
/// Returns an error if the pins file does not define `key`.
pub fn release_version(key: &str) -> io::Result<&'static str> {
    VERSIONS
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, version)| (name == key).then_some(version))
        .ok_or_else(|| io::Error::other(format!("interop pins file does not define {key}")))
}

/// The pinned release asset `rel` under the checkout's `interop-bin/`.
///
/// # Errors
///
/// Returns an error off Linux x86_64 (no asset is fetched for it) or if the file is missing.
pub fn tool(rel: &str) -> io::Result<PathBuf> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(io::Error::other(
            "stock restic interop binaries are fetched for Linux x86_64 only",
        ));
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop-bin")
        .join(rel);
    if path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::other(format!(
            "{} missing: run scripts/fetch-interop-bins.sh",
            path.display()
        )))
    }
}

/// The pinned `rest-server` binary.
///
/// # Errors
///
/// As [`tool`].
pub fn rest_server() -> io::Result<PathBuf> {
    tool(&format!(
        "rest-server_{}_linux_amd64/rest-server",
        release_version("REST_SERVER_VERSION")?
    ))
}

/// The pinned stock `restic` binary.
///
/// # Errors
///
/// As [`tool`].
pub fn restic() -> io::Result<PathBuf> {
    tool(&format!(
        "restic_{}_linux_amd64",
        release_version("RESTIC_VERSION")?
    ))
}

/// The pinned stock `restic` binary, run against one repository.
#[derive(Debug, Clone)]
pub struct Restic {
    binary: PathBuf,
    repo: OsString,
    password_file: PathBuf,
    /// The rest-server login, as user name and password.
    login: Option<(String, String)>,
    working_dir: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    as_root: bool,
}

impl Restic {
    /// Stock restic for the repository `repo` (a local directory or a `rest:` URL), opened
    /// with the password in `password_file`.
    ///
    /// # Errors
    ///
    /// As [`tool`].
    pub fn new(repo: impl Into<OsString>, password_file: impl Into<PathBuf>) -> io::Result<Self> {
        Ok(Self {
            binary: restic()?,
            repo: repo.into(),
            password_file: password_file.into(),
            login: None,
            working_dir: None,
            #[cfg(target_os = "linux")]
            as_root: false,
        })
    }

    /// Run restic as root over this user's files ([`crate::namespace::as_root`]).
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn as_root(mut self) -> Self {
        self.as_root = true;
        self
    }

    /// Give restic this rest-server login through its environment.
    #[must_use]
    pub fn login(mut self, user: &str, password: &str) -> Self {
        self.login = Some((user.to_owned(), password.to_owned()));
        self
    }

    /// Run restic in `dir`, where `repair packs` leaves copies of the packs it replaces.
    #[must_use]
    pub fn working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    /// Run `restic <args>` and return its output.
    ///
    /// The environment is cleared but for [`Self::login`], so no inherited `RESTIC_*` setting can redirect the
    /// repository, the password or the features, and `--no-cache` keeps restic from needing a
    /// home directory. For `cat` and `list` the caller must own a quiescent fixture.
    /// These inspections omit the 200 ms lock wait per object. Commands that exercise
    /// locking, including `check`, still take their usual locks.
    /// The time zone is UTC: restic records file times with the local offset,
    /// and hodd records them in UTC. Stdin is closed.
    ///
    /// # Errors
    ///
    /// Returns an error naming the command, exit status, stdout and stderr if restic cannot
    /// be started or exits unsuccessfully.
    pub fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> io::Result<Output> {
        let mut command = Command::new(&self.binary);
        let _ = command.env_clear().env("TZ", "UTC");
        #[cfg(target_os = "linux")]
        if self.as_root {
            let _ = crate::namespace::as_root(&mut command);
        }
        if let Some(dir) = &self.working_dir {
            let _ = command.current_dir(dir);
        }
        if let Some((user, password)) = &self.login {
            let _ = command
                .env("RESTIC_REST_USERNAME", user)
                .env("RESTIC_REST_PASSWORD", password);
        }
        if let Some(first) = args.first()
            && matches!(first.as_ref().to_str(), Some("cat" | "list"))
        {
            let _ = command.arg("--no-lock");
        }
        let output = command
            .arg("--no-cache")
            .arg("-r")
            .arg(&self.repo)
            .arg("--password-file")
            .arg(&self.password_file)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(output)
        } else {
            let args: Vec<_> = args
                .iter()
                .map(|arg| arg.as_ref().to_string_lossy())
                .collect();
            Err(io::Error::other(format!(
                "restic {args:?} exited with {}\nstdout: {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn pins_keep_to_the_grammar_that_every_reader_takes() {
        assert!(VERSIONS.ends_with('\n') && !VERSIONS.contains('\r'));
        let mut pins = BTreeMap::new();
        for line in VERSIONS.lines().filter(|line| !line.starts_with('#')) {
            let (name, value) = line.split_once('=').expect(line);
            assert!(name.starts_with(|c: char| c.is_ascii_uppercase()), "{line}");
            assert!(
                name.bytes()
                    .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_')),
                "{line}"
            );
            assert!(!value.is_empty(), "{line}");
            assert!(
                value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
                "{line}"
            );
            assert_eq!(pins.insert(name, value), None, "{name} is pinned twice");
        }
        for tool in ["RESTIC", "REST_SERVER"] {
            assert!(pins.contains_key(format!("{tool}_VERSION").as_str()));
            for platform in ["LINUX", "WINDOWS"] {
                let digest = pins[format!("{tool}_{platform}_AMD64_SHA256").as_str()];
                assert!(
                    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
                    "{digest}"
                );
            }
        }
        assert!(pins.contains_key("SQL_SERVER_EXPRESS_CHOCOLATEY_VERSION"));
    }
}
