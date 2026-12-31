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

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context as _, Result, bail};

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

/// The spellings of `path` the filesystem gives now, the fully resolved one last. The
/// earlier ones each stop before an entry that leads elsewhere or is spelled otherwise on
/// disk (a link, a junction, a short name, another case): the resolved directory, that
/// entry, and the rest of the path as written. They keep an entry visible that the final
/// spelling no longer shows. A chain of links is followed in one step, so an entry named
/// only inside a link's target is not among them.
///
/// Names that do not exist yet are appended as written. Anything that leaves the answer
/// open is an error: a link to nothing, a directory that may not be searched, a drive or
/// share that is not there.
fn spellings(path: &Path) -> Result<Vec<PathBuf>> {
    let absent = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    let absolute =
        std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
    let mut out = Vec::new();
    // The existing part, as written and as resolved. Lookups use the written one: on
    // Windows the resolved one is verbatim, which opens names by other rules.
    let (mut written, mut resolved) = (PathBuf::new(), PathBuf::new());
    let mut missing: Vec<&OsStr> = Vec::new();
    let mut rest = absolute.components();
    while let Some(component) = rest.next() {
        match component {
            Component::Prefix(_) => written.push(component),
            Component::CurDir => {}
            Component::ParentDir if missing.pop().is_some() => {}
            Component::Normal(name) if !missing.is_empty() => missing.push(name),
            Component::RootDir | Component::ParentDir | Component::Normal(_) => {
                written.push(component);
                match std::fs::canonicalize(&written) {
                    Ok(found) => {
                        if let Component::Normal(name) = component {
                            let entry = resolved.join(name);
                            if entry != found {
                                out.push(entry.join(rest.as_path()));
                            }
                        }
                        resolved = found;
                    }
                    Err(e) => {
                        let Component::Normal(name) = component else {
                            return Err(e).with_context(|| {
                                format!("cannot tell where {} leads", written.display())
                            });
                        };
                        // A link to nothing is there, and what it names may appear later.
                        let nothing_there = absent(&e)
                            && std::fs::symlink_metadata(&written)
                                .is_err_and(|entry| absent(&entry));
                        if !nothing_there {
                            return Err(e).with_context(|| {
                                format!("cannot tell where {} leads", written.display())
                            });
                        }
                        written.pop();
                        missing.push(name);
                    }
                }
            }
        }
    }
    resolved.extend(missing);
    out.push(resolved);
    Ok(out)
}

/// Whether two paths lead to the same place, existing or not.
pub fn same_place(a: &Path, b: &Path) -> Result<bool> {
    Ok(spellings(a)?.last() == spellings(b)?.last())
}

/// A path and the [`key`]s it is compared by.
struct Place {
    path: PathBuf,
    /// The path as text, then, only in a [`Layout::resolved`], its [`spellings`].
    keys: Vec<Vec<String>>,
}

impl Place {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            keys: vec![key(path)],
        }
    }

    fn resolved(&self) -> Result<Self> {
        let mut place = Self::new(&self.path);
        place
            .keys
            .extend(spellings(&self.path)?.iter().map(|s| key(s)));
        Ok(place)
    }

    fn is_same(&self, other: &Self) -> bool {
        self.keys.iter().any(|a| other.keys.contains(a))
    }

    /// Whether this is `other` or an ancestor of it.
    fn at_or_above(&self, other: &Self) -> bool {
        self.keys
            .iter()
            .any(|a| other.keys.iter().any(|b| b.starts_with(a)))
    }

    /// Whether `other` is, or passes through, an entry of this directory whose name is
    /// reserved.
    fn reserves(&self, other: &Self) -> bool {
        self.keys.iter().any(|dir| {
            other.keys.iter().any(|k| {
                k.starts_with(dir) && k.get(dir.len()).is_some_and(|c| reserved_component(c))
            })
        })
    }
}

/// A path a config names or implies.
struct Slot {
    what: &'static str,
    place: Place,
    /// Nothing else may be at or below it.
    leaf: bool,
    /// Named by the config, not derived from its state directory.
    configured: bool,
}

impl Slot {
    fn new(what: &'static str, path: &Path, leaf: bool, configured: bool) -> Self {
        Self {
            what,
            place: Place::new(path),
            leaf,
            configured,
        }
    }

    fn resolved(&self) -> Result<Self> {
        Ok(Self {
            what: self.what,
            place: self
                .place
                .resolved()
                .with_context(|| format!("{} {}", self.what, self.place.path.display()))?,
            leaf: self.leaf,
            configured: self.configured,
        })
    }

    /// How the two slots conflict, with the one inside the other first.
    fn clash<'a>(&'a self, other: &'a Self) -> Option<(&'a Self, &'static str, &'a Self)> {
        if self.place.is_same(&other.place) {
            Some((self, "is the same path as", other))
        } else if self.leaf && self.place.at_or_above(&other.place) {
            Some((other, "is inside", self))
        } else if other.leaf && other.place.at_or_above(&self.place) {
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
/// The comparison refuses only: components compare lower-cased (Unicode), which
/// over-refuses on a case-sensitive filesystem and is not NTFS's per-volume upcase table.
/// [`Self::check`], which every config load runs, is lexical and reads nothing from disk:
/// aliases (8.3 names, links, junctions, another spelling of a share) within one config are
/// the administrator's to provision. Two configs are compared with each other only by
/// [`Self::check_apart`], when one is derived from the other, and that does resolve them.
pub struct Layout {
    slots: Vec<Slot>,
    /// The directories whose [`RESERVED_PREFIX`] entries are hodd's.
    reserving: Vec<Place>,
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
            reserving: reserving.into_iter().flatten().map(Place::new).collect(),
            repository: None,
        }
    }

    pub fn with_local_repository(mut self, path: &Path) -> Self {
        self.repository = Some(Slot::new("the local repository", path, true, true));
        self
    }

    /// The same layout with every path also compared by its [`spellings`] on disk.
    fn resolved(&self) -> Result<Self> {
        Ok(Self {
            slots: self
                .slots
                .iter()
                .map(Slot::resolved)
                .collect::<Result<_>>()?,
            reserving: self
                .reserving
                .iter()
                .map(Place::resolved)
                .collect::<Result<_>>()?,
            repository: self.repository.as_ref().map(Slot::resolved).transpose()?,
        })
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
                        x.place.path.display(),
                        y.what,
                        y.place.path.display()
                    );
                }
            }
        }
        if let Some((slot, dir)) = self.reserves(self.slots.iter()) {
            bail!(
                "{} {}: names beginning with `{RESERVED_PREFIX}` in {} are reserved for hodd's locks and temporaries",
                slot.what,
                slot.place.path.display(),
                dir.display()
            );
        }
        Ok(())
    }

    /// Refuses a test config whose paths conflict with those of the production config it is
    /// derived from, whichever of the two is in the way. The test may still have a directory
    /// of its own inside production's state directory, which is shared.
    ///
    /// Paths are compared as text and as the filesystem resolves them now, so a path that
    /// reaches the other config's files through a link, a junction or a short name is
    /// refused, and so is one that cannot be resolved. The text still counts: it names what
    /// a link that is removed later would uncover. Not seen are aliases made after the
    /// check, and storage reached under names the filesystem does not resolve to one path: a
    /// local directory and a share exporting it, two overlapping shares, a bind mount.
    /// Mapped drives and folder mounts count only where canonicalization
    /// supplies a common spelling. Do not probe shares or create files to
    /// establish identity here: the test can have different credentials and
    /// its state and repository may not exist yet.
    pub fn check_apart(&self, production: &Self) -> Result<()> {
        let test = &self.resolved().context("the test config")?;
        let production = &production.resolved().context("the production config")?;
        for a in test.slots.iter().chain(&test.repository) {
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
                        x.place.path.display(),
                        y.what,
                        y.place.path.display()
                    );
                }
            }
        }
        for (config, other, owner) in [(test, production, "production"), (production, test, "test")]
        {
            let slots = config.slots.iter().chain(&config.repository);
            if let Some((slot, dir)) = other.reserves(slots) {
                bail!(
                    "{} {}: names beginning with `{RESERVED_PREFIX}` in {} are reserved for the {owner} config's locks and temporaries",
                    slot.what,
                    slot.place.path.display(),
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
            let dir = self.reserving.iter().find(|dir| dir.reserves(&s.place))?;
            Some((s, dir.path.as_path()))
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

    /// A layout in `dir`, with its state directory in `state` below it.
    fn layout_in(dir: &Path) -> Layout {
        Layout::new(
            &StateDir::new(dir.join("state")),
            &dir.join("status.json"),
            &dir.join("password"),
            None,
            &dir.join("hodd.toml"),
        )
    }

    #[cfg(unix)]
    #[test]
    fn aliases_count_between_configs() -> Result<()> {
        use std::os::unix::fs::symlink;
        let fixture = hodd_test_fixture::TestDir::new()?;
        let at = |p: &str| fixture.path().join(p);
        for dir in ["prod/state/cache", "elsewhere/cache", "scratch", "own"] {
            std::fs::create_dir_all(at(dir))?;
        }
        symlink(at("prod"), at("alias"))?;
        symlink(at("prod/state/cache"), at("to-cache"))?;
        symlink(at("own"), at("to-own"))?;
        // Entries of production's that lead out of its directories again.
        symlink(at("scratch"), at("prod/.hodd-ops"))?;
        symlink(at("scratch"), at("prod/state/cache/escape"))?;
        let production = layout_in(&at("prod"));

        for dir in [
            "alias",
            "to-cache",
            "to-cache/x",
            // None of these exists yet.
            "alias/state/runs/x",
            "alias/state/runs.jsonl/x",
            "alias/state/.hodd-journal.x",
            "alias/.hodd-new",
            // The resolved path is clear of production, the entry it passes is not.
            "alias/.hodd-ops/x",
            "alias/state/cache/escape/x",
        ] {
            let test = layout_in(&at(dir));
            assert!(test.check().is_ok(), "{dir}");
            let Err(error) = test.check_apart(&production) else {
                panic!("{dir} is in production's way");
            };
            let error = format!("{error:#}");
            assert!(
                error.contains("of the production config")
                    || error.contains("reserved for the production config"),
                "{dir}: {error}"
            );
            assert!(production.check_apart(&test).is_err(), "{dir}");
        }
        for dir in ["to-own", "to-own/new", "scratch/x", "alias/own-dir"] {
            layout_in(&at(dir)).check_apart(&production)?;
        }

        // Production's own directory is the link.
        std::fs::create_dir_all(at("prod2/state"))?;
        symlink(at("elsewhere/cache"), at("prod2/state/cache"))?;
        let production = layout_in(&at("prod2"));
        for dir in ["elsewhere/cache/x", "prod2/state/cache/x"] {
            assert!(
                layout_in(&at(dir)).check_apart(&production).is_err(),
                "{dir}"
            );
        }
        let test = layout_in(&at("own")).with_local_repository(&at("elsewhere"));
        assert!(test.check_apart(&production).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_resolved_is_refused_between_configs() -> Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let gone = fixture.path().join("gone");
        std::os::unix::fs::symlink(fixture.path().join("nothing"), &gone)?;
        let (own, dangling) = (
            layout_in(&fixture.path().join("own")),
            layout_in(&gone.join("x")),
        );
        for (test, production) in [(&own, &dangling), (&dangling, &own)] {
            let Err(error) = test.check_apart(production) else {
                panic!("accepted a link to nothing");
            };
            let error = format!("{error:#}");
            assert!(error.contains(&gone.display().to_string()), "{error}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dots_resolve_as_the_filesystem_follows_them() -> Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let at = |p: &str| fixture.path().join(p);
        std::fs::create_dir_all(at("a/b"))?;
        std::fs::create_dir(at("c"))?;
        std::os::unix::fs::symlink(at("a/b"), at("c/link"))?;
        assert!(same_place(&at("c/link/../x"), &at("a/x"))?);
        assert!(!same_place(&at("c/link/../x"), &at("c/x"))?);
        assert!(same_place(&at("new/../c/./x"), &at("c/x"))?);
        assert!(same_place(&at("new/sub/../../a/b"), &at("c/link"))?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_counts_between_configs() -> Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let at = |p: &str| fixture.path().join(p);
        std::fs::create_dir_all(at(r"Target\state\cache"))?;
        let status = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/j", "Junction", "Target"])
            .current_dir(fixture.path())
            .status()?;
        anyhow::ensure!(status.success(), "mklink failed: {status}");
        let layout = |dir: &str| layout_in(&at(dir));
        let production = layout("Target");
        for dir in [
            "Junction",
            r"Junction\state\cache\x",
            r"Junction\state\runs\x",
            r"Junction\.hodd-x",
        ] {
            assert!(layout(dir).check_apart(&production).is_err(), "{dir}");
        }
        layout(r"Junction\own").check_apart(&production)?;
        layout("Own").check_apart(&production)
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires 8.3 aliases on the scratch volume"]
    fn short_name_counts_between_configs() -> Result<()> {
        use std::os::windows::process::CommandExt as _;
        let fixture = hodd_test_fixture::TestDir::new()?;
        let dir = fixture.path().join("Long Directory Name");
        std::fs::create_dir(&dir)?;
        // Expand only the fixed ASCII leaf. The scratch path can be non-ASCII.
        let output = std::process::Command::new("cmd.exe")
            .current_dir(fixture.path())
            .args(["/d", "/c"])
            .raw_arg(r#"for %I in ("Long Directory Name") do @echo %~snxI"#)
            .output()?;
        anyhow::ensure!(output.status.success(), "short name lookup failed");
        let short = fixture
            .path()
            .join(std::str::from_utf8(&output.stdout)?.trim());
        assert_ne!(short, dir);
        assert!(same_place(&short, &dir)?);
        assert!(layout_in(&short).check_apart(&layout_in(&dir)).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn substituted_and_absent_drives_between_configs() -> Result<()> {
        use std::process::Command;
        struct Drive(String);
        impl Drop for Drive {
            fn drop(&mut self) {
                _ = Command::new("subst.exe").args([&self.0, "/d"]).status();
            }
        }

        let fixture = hodd_test_fixture::TestDir::new()?;
        let production = layout_in(fixture.path());
        for letter in ('D'..='Z').rev() {
            let drive = format!("{letter}:");
            if !Command::new("subst.exe")
                .arg(&drive)
                .arg(fixture.path())
                .output()?
                .status
                .success()
            {
                continue;
            }
            let mapped = Drive(drive);
            let root = PathBuf::from(format!(r"{}\", mapped.0));
            let alias = layout_in(&root);
            assert!(same_place(&root, fixture.path())?);
            assert!(alias.check_apart(&production).is_err());
            layout_in(&root.join("own")).check_apart(&production)?;
            drop(mapped);
            assert!(spellings(&root).is_err());
            assert!(alias.check_apart(&production).is_err());
            return Ok(());
        }
        bail!("no drive letter for subst")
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
