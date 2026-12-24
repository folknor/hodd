//! The state directory's layout: every name hodd creates inside `[backup] state-dir`,
//! and the rule config load uses to keep configured files clear of them.
//!
//! ```text
//! <state-dir>/
//!   .hodd-run.lock        the run lock, held for a whole backup
//!   runs.jsonl            the run journal
//!   runs/<run-id>/        the run's log (hodd.log), hook logs and manifests, pruned to
//!                         the newest few
//!   cache/                the repository cache (its shape is hodd-repo's)
//!   status.json           the status file, unless `[status] file` names another
//! ```
//!
//! A backup takes every path from the [`StateDir`] its run lock resolved, so one run
//! names one spelling of the directory. Commands that take no lock (`status`,
//! `snapshots`, `check-config`) use the configured spelling.

use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Result, bail};

/// Names beginning with this (compared case-insensitively) are hodd's own in every
/// directory it writes a status, journal or password file into: the run lock
/// (`.hodd-run.lock`), the status lock and temporaries (`.hodd-status.`), the journal's
/// temporaries (`.hodd-journal.`) and the password lock and temporaries
/// (`.hodd-password.`). Only the long name is checked: a Windows 8.3 alias of a reserved
/// entry is not caught.
pub const RESERVED_PREFIX: &str = ".hodd-";
const LOCK: &str = ".hodd-run.lock";
const JOURNAL: &str = "runs.jsonl";
const RUNS: &str = "runs";
const CACHE: &str = "cache";
const STATUS: &str = "status.json";
const RUN_LOG: &str = "hodd.log";

/// Whether `path`'s file name is in the namespace [`RESERVED_PREFIX`] reserves.
#[cfg(test)]
pub fn is_reserved_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(reserved_component)
}

fn reserved_component(name: &str) -> bool {
    name.get(..RESERVED_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(RESERVED_PREFIX))
}

/// A state directory, configured or resolved by the run lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn lock_file(&self) -> PathBuf {
        self.0.join(LOCK)
    }

    pub fn journal(&self) -> PathBuf {
        self.0.join(JOURNAL)
    }

    /// The parent of every run's directory.
    pub fn runs(&self) -> PathBuf {
        self.0.join(RUNS)
    }

    pub fn run(&self, run_id: &str) -> RunDir {
        RunDir(self.runs().join(run_id))
    }

    /// The repository cache's base; hodd-repo owns what is below it.
    pub fn cache(&self) -> PathBuf {
        self.0.join(CACHE)
    }

    /// The status file when `[status] file` is not set.
    pub fn default_status(&self) -> PathBuf {
        self.0.join(STATUS)
    }
}

/// One run's directory: `<state-dir>/runs/<run-id>`, holding its log and its hooks'.
#[derive(Debug, Clone)]
pub struct RunDir(PathBuf);

impl RunDir {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The same directory as an absolute path, which hooks are started in and handed.
    pub fn absolute(&self) -> std::io::Result<Self> {
        std::path::absolute(&self.0).map(Self)
    }

    /// Creates the directory for a fresh run. An existing one is an error: a run id names
    /// one run, and a directory already there (a collision or a planted path) is not reused.
    pub fn create(&self) -> std::io::Result<()> {
        if let Some(runs) = self.0.parent() {
            std::fs::create_dir_all(runs)?;
        }
        std::fs::create_dir(&self.0)
    }

    /// The run's own log, beside its hooks' logs.
    pub fn log(&self) -> PathBuf {
        self.0.join(RUN_LOG)
    }

    /// Whether a hook of this name would write its log over the run log. Hook names are
    /// ASCII and NTFS folds their case, so the comparison ignores ASCII case.
    pub fn reserves_hook_name(name: &str) -> bool {
        RUN_LOG
            .strip_suffix(".log")
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
    }

    pub fn hook_log(&self, hook: &str) -> PathBuf {
        self.0.join(format!("{hook}.log"))
    }

    pub fn hook_manifest(&self, hook: &str) -> PathBuf {
        self.0.join(format!("{hook}.manifest.json"))
    }
}

/// Removes `.` and resolves `..` against the preceding component, without touching the
/// filesystem. Config applies it to the state directory, status and password paths, so
/// the path validated is the path created: `state/runs.jsonl/../secret` would otherwise
/// pass as `state/secret` and then create `runs.jsonl` as a directory. Windows'
/// `std::path::absolute` already does this; a `..` after a symlink names a different
/// directory than the lexical result, and links on these paths are administrator
/// provisioned.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// A path as [`Layout`] compares it: lower-cased components, Windows verbatim
/// prefixes folded into their plain form.
fn key(path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in normalize(path).components() {
        let part = match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", char::from(d)),
                Prefix::UNC(s, h) | Prefix::VerbatimUNC(s, h) => {
                    format!(r"\\{}\{}", s.to_string_lossy(), h.to_string_lossy())
                }
                Prefix::Verbatim(s) => format!("verbatim:{}", s.to_string_lossy()),
                Prefix::DeviceNS(s) => format!(r"\\.\{}", s.to_string_lossy()),
            },
            Component::RootDir => "/".to_owned(),
            Component::Normal(s) => s.to_string_lossy().into_owned(),
            Component::CurDir | Component::ParentDir => continue,
        };
        out.push(part.to_lowercase());
    }
    out
}

/// Whether `a` is `b` or an ancestor of it.
fn at_or_above(a: &[String], b: &[String]) -> bool {
    b.starts_with(a)
}

/// A path a config names or implies.
struct Slot {
    what: &'static str,
    path: PathBuf,
    key: Vec<String>,
    /// Nothing else may be at or below it.
    leaf: bool,
    /// Named by the config, not derived from its state directory.
    configured: bool,
}

impl Slot {
    fn new(what: &'static str, path: &Path, leaf: bool, configured: bool) -> Self {
        Self {
            what,
            path: path.to_path_buf(),
            key: key(path),
            leaf,
            configured,
        }
    }

    /// How the two slots conflict, with the one inside the other first.
    fn clash<'a>(&'a self, other: &'a Self) -> Option<(&'a Self, &'static str, &'a Self)> {
        if self.key == other.key {
            Some((self, "is the same path as", other))
        } else if self.leaf && at_or_above(&self.key, &other.key) {
            Some((other, "is inside", self))
        } else if other.leaf && at_or_above(&other.key, &self.key) {
            Some((self, "is inside", other))
        } else {
            None
        }
    }
}

/// Every path one config names or implies, checked so that its files and the state layout
/// do not overwrite, delete or turn into directories each other's paths. Each path is a
/// slot. The state directory is shared: operator files may sit in it. Every other slot is
/// a leaf: a file, or a directory hodd owns whole (`runs`, `cache`), with nothing else at
/// or below it. Two slots conflict when they are the same path or one is at or below a
/// leaf. The state directory and the status and password files' directories also reserve
/// their [`RESERVED_PREFIX`] entries, so no configured path may pass through or be one.
///
/// The comparison is lexical and refuses only: components compare lower-cased (Unicode),
/// which over-refuses on a case-sensitive filesystem and is not NTFS's per-volume upcase
/// table. Aliases (8.3 names, links, junctions, another spelling of a share) are not
/// resolved; they are the administrator's to provision. Two configs are compared with each
/// other only by [`Self::check_apart`], when one is derived from the other.
pub struct Layout {
    slots: Vec<Slot>,
    /// The directories whose [`RESERVED_PREFIX`] entries are hodd's.
    reserving: Vec<PathBuf>,
    /// A local repository. [`Self::check`] leaves it out: configs with paths of their own
    /// inside their own repository have always loaded.
    repository: Option<Slot>,
}

impl Layout {
    pub fn new(
        state: &StateDir,
        status: &Path,
        password: &Path,
        http_password: Option<&Path>,
        config: &Path,
    ) -> Self {
        let mut slots = vec![
            Slot::new("[backup] state-dir", state.path(), false, true),
            Slot::new("the run lock", &state.lock_file(), true, false),
            Slot::new("the run journal", &state.journal(), true, false),
            Slot::new("the hook run directories", &state.runs(), true, false),
            Slot::new("the repository cache", &state.cache(), true, false),
            Slot::new("[status] file", status, true, true),
            Slot::new("[repository] password-file", password, true, true),
            Slot::new("the config file", config, true, true),
        ];
        if let Some(file) = http_password {
            slots.push(Slot::new(
                "[repository] http-password-file",
                file,
                true,
                true,
            ));
        }
        let reserving = [
            Some(state.path()),
            status.parent(),
            password.parent(),
            http_password.and_then(Path::parent),
        ];
        Self {
            slots,
            reserving: reserving
                .into_iter()
                .flatten()
                .map(Path::to_path_buf)
                .collect(),
            repository: None,
        }
    }

    pub fn with_local_repository(mut self, path: &Path) -> Self {
        self.repository = Some(Slot::new("the local repository", path, true, true));
        self
    }

    /// Refuses a config whose own paths conflict.
    pub fn check(&self) -> Result<()> {
        for (i, a) in self.slots.iter().enumerate() {
            for b in self.slots.iter().skip(i + 1) {
                if (a.configured || b.configured)
                    && let Some((x, how, y)) = a.clash(b)
                {
                    bail!(
                        "{} {} {how} {} {}",
                        x.what,
                        x.path.display(),
                        y.what,
                        y.path.display()
                    );
                }
            }
        }
        if let Some((slot, dir)) = self.reserves(self.slots.iter()) {
            bail!(
                "{} {}: names beginning with `{RESERVED_PREFIX}` in {} are reserved for hodd's locks and temporaries",
                slot.what,
                slot.path.display(),
                dir.display()
            );
        }
        Ok(())
    }

    /// Refuses a test config whose paths conflict with those of the production config it is
    /// derived from, whichever of the two is in the way. The test may still have a directory
    /// of its own inside production's state directory, which is shared.
    pub fn check_apart(&self, production: &Self) -> Result<()> {
        for a in self.slots.iter().chain(&self.repository) {
            for b in production.slots.iter().chain(&production.repository) {
                if let Some((x, how, y)) = a.clash(b) {
                    let (of_x, of_y) = if std::ptr::eq(x, a) {
                        ("test", "production")
                    } else {
                        ("production", "test")
                    };
                    bail!(
                        "{} {} of the {of_x} config {how} {} {} of the {of_y} config",
                        x.what,
                        x.path.display(),
                        y.what,
                        y.path.display()
                    );
                }
            }
        }
        for (config, other, owner) in [(self, production, "production"), (production, self, "test")]
        {
            let slots = config.slots.iter().chain(&config.repository);
            if let Some((slot, dir)) = other.reserves(slots) {
                bail!(
                    "{} {}: names beginning with `{RESERVED_PREFIX}` in {} are reserved for the {owner} config's locks and temporaries",
                    slot.what,
                    slot.path.display(),
                    dir.display()
                );
            }
        }
        Ok(())
    }

    /// The first configured path of `slots` that is, or passes through, a name this config
    /// reserves, and the directory it is reserved in.
    fn reserves<'a>(
        &'a self,
        slots: impl Iterator<Item = &'a Slot>,
    ) -> Option<(&'a Slot, &'a Path)> {
        slots.filter(|s| s.configured).find_map(|s| {
            let dir = self.reserving.iter().find(|dir| {
                let kd = key(dir);
                s.key.starts_with(&kd) && s.key.get(kd.len()).is_some_and(|c| reserved_component(c))
            })?;
            Some((s, dir.as_path()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_are_case_insensitive() {
        assert!(is_reserved_name(Path::new("dir/.hodd-status.lock")));
        assert!(is_reserved_name(Path::new(".HODD-Status.json")));
        assert!(is_reserved_name(Path::new("dir/.hodd-password.lock")));
        assert!(!is_reserved_name(Path::new("dir/status.json")));
        assert!(!is_reserved_name(Path::new(".hodd")));
        assert!(is_reserved_name(&StateDir::new("s".into()).lock_file()));
    }

    #[test]
    fn normalize_resolves_dots_lexically() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), Path::new("/a/c"));
        assert_eq!(normalize(Path::new("/../a")), Path::new("/a"));
        assert_eq!(
            normalize(Path::new("/s/runs.jsonl/../secret")),
            Path::new("/s/secret")
        );
    }

    fn check(state: &str, status: &str, password: &str) -> Result<(), String> {
        let root = Path::new("/srv");
        Layout::new(
            &StateDir::new(root.join(state)),
            &root.join(status),
            &root.join(password),
            None,
            &root.join("hodd.toml"),
        )
        .check()
        .map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn configured_files_stay_clear_of_the_layout() {
        // The README layout: everything in one directory beside the config.
        assert_eq!(check(".", "status.json", "repo-password.dpapi"), Ok(()));
        assert_eq!(check("state", "reports/status.json", "secret"), Ok(()));
        // A `.hodd-` directory nothing reserves is the operator's.
        assert_eq!(
            check(
                ".hodd-ops/state",
                ".hodd-ops/state/status.json",
                "secrets/p"
            ),
            Ok(())
        );
        for (state, status, password) in [
            ("state", "state/runs.jsonl", "p"),
            ("state", "state/RUNS.JSONL", "p"),
            ("state", "status.json", "state/runs.jsonl/secret"),
            ("state", "status.json", "state/.hodd-run.lock/secret"),
            ("state", "state/runs/x/status.json", "p"),
            ("state", "state/cache", "p"),
            ("state", "state/Cache/x", "p"),
            ("state", "s.json", "s.json"),
            ("state", "reports", "reports/secret"),
            ("state", "hodd.toml", "p"),
            ("state/status.json/x", "state/status.json", "p"),
            ("state", "reports/status.json", "reports/.hodd-status.lock"),
            (
                "reports/.hodd-status.lock/state",
                "reports/status.json",
                "p",
            ),
            ("state", "x/.HODD-STATUS.tmp-x", "p"),
            ("state", "status.json", "state/.hodd-journal.tmp-x"),
        ] {
            assert!(
                check(state, status, password).is_err(),
                "{state} {status} {password}"
            );
        }
    }

    #[test]
    fn a_local_repository_counts_only_between_configs() {
        let layout = |dir: &str, repository: &str| {
            let dir = Path::new(dir);
            Layout::new(
                &StateDir::new(dir.join("state")),
                &dir.join("status.json"),
                &dir.join("password"),
                None,
                &dir.join("hodd.toml"),
            )
            .with_local_repository(Path::new(repository))
        };
        // Everything production has is inside its own repository.
        let production = layout("/srv/prod", "/srv");
        assert!(production.check().is_ok());
        let test = layout("/test", "/test-repo");
        assert!(test.check_apart(&production).is_ok());

        let production = layout("/srv/prod", "/srv/repo");
        for (dir, repository) in [
            ("/srv/repo/test", "/test-repo"),
            ("/test", "/srv/repo/nested"),
            ("/test", "/srv"),
            ("/test", "/srv/prod/state/cache/repo"),
            ("/test", "/srv/prod/state/.hodd-journal.x/repo"),
        ] {
            let test = layout(dir, repository);
            assert!(test.check().is_ok(), "{dir} {repository}");
            assert!(test.check_apart(&production).is_err(), "{dir} {repository}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_spellings_compare_as_plain_ones() -> Result<()> {
        use anyhow::Context as _;
        let plain: Vec<u16> = r"C:\hodd\state".encode_utf16().collect();
        let verbatim = hodd_vss::path::verbatim_disk_path(&plain).context("a disk path")?;
        let r = Layout::new(
            &StateDir::new(String::from_utf16(&verbatim)?.into()),
            Path::new(r"c:\hodd\state\runs.jsonl"),
            Path::new(r"C:\hodd\p"),
            None,
            Path::new(r"C:\hodd\hodd.toml"),
        )
        .check();
        assert!(r.is_err());
        Ok(())
    }
}
