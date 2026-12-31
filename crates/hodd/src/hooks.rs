//! Hooks run argv commands in the run directory with a cleared environment. They receive
//! the allowlisted host variables, `HODD_RUN_ID`, `HODD_PHASE` and `HODD_RESULT`. Manifest
//! hooks also receive an absolute `HODD_MANIFEST` path. Before-snapshot hooks get an empty
//! result, and after hooks get the outcome from `exit::Outcome::hook_result`: `ok`,
//! `partial`, `failed`, `timeout` or `interrupted`. It is the backup's ending as settled
//! before the after hooks; nothing that happens during them changes it.
//!
//! Phases. `before-snapshot` runs before VSS and the worker. `after-success` runs only
//! when the backup ended `ok` with a committed snapshot: not on a partial, a timeout, a
//! failure after the commit or a dry run, so a hook that acts on success (deleting a
//! stage, truncating logs) only acts after the required manifests and artifact checks
//! succeeded. A failed manifest hook under `on-failure = "warn"` makes the run partial
//! if it would otherwise finish successfully.
//! `always-after` is the cleanup phase: one pass for every run that reaches its ending,
//! interrupted runs included, within what is left of `max-runtime` and of a console
//! close's grace. An interrupt neither skips nor stops it (see [`runs_on_interrupt`]);
//! the other phases start nothing after one. A run refused before its work (task time
//! limit, run journal not usable, the admission refusals before that) ran no hook and
//! runs none. A hard kill, a repeated interrupt or a panic can prevent or truncate the
//! pass, so a cleanup hook is idempotent, touches only what its run owns, and does not
//! assume the work it cleans up after has stopped (a SQL `BACKUP` handed to the server
//! outlives a killed hook).
//! Keep secrets out of argv, which Windows process auditing can log.
//! Output goes to `<state>/runs/<run_id>/<name>.log`. The process group or job contains
//! child processes, but work already handed to a service can continue after a hook stops.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hodd_source::Roots;
use serde::Deserialize;

use crate::config::{Hook, HookWhen};
use crate::deadline::{Cutoff, Deadline};
use crate::platform::{
    self, ChildGone, ChildOutcome, ChildStop, Launch, OnInterrupt, Reap, Unconfirmed,
};
use crate::protocol::{ARTIFACT_BUDGET, Artifact, MAX_MANIFEST_ARTIFACTS};
use crate::run_id::RunId;
use crate::state::RunDir;
use crate::status::HookStatus;
use crate::step;
use crate::worker::seams;

/// How long a killed hook is waited for. Already a parameter of the wait: `run` hands it
/// to the reap as `Reap::bound`, beside the caller's `reap_ceiling`.
const HOOK_REAP_TIMEOUT: Duration = Duration::from_secs(5);

const ENV_HODD_RUN_ID: &str = "HODD_RUN_ID";
const ENV_HODD_PHASE: &str = "HODD_PHASE";
const ENV_HODD_RESULT: &str = "HODD_RESULT";
const ENV_HODD_MANIFEST: &str = "HODD_MANIFEST";
#[cfg(test)]
const HOOK_CONTEXT_ENV: [&str; 4] = [
    ENV_HODD_RUN_ID,
    ENV_HODD_PHASE,
    ENV_HODD_RESULT,
    ENV_HODD_MANIFEST,
];

// A Windows hook runs as SYSTEM. Keep the host values needed by Windows programs,
// executable discovery, temporary files, PowerShell modules, and the SYSTEM profile;
// clear everything else so supervisor credentials and unrelated settings do not flow
// into hook processes. Unix hooks retain PATH for executable discovery.
#[cfg(any(windows, test))]
const WINDOWS_HOOK_ENV: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMPUTERNAME",
    "COMSPEC",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "LOGONSERVER",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PSModulePath",
    "PUBLIC",
    "SystemDrive",
    "SystemRoot",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERDOMAIN_ROAMINGPROFILE",
    "USERDNSDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "windir",
];

#[cfg(any(windows, test))]
fn inherited_windows_env_name(name: &str) -> bool {
    WINDOWS_HOOK_ENV
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

pub(crate) fn inherited_hook_env_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    #[cfg(windows)]
    {
        inherited_windows_env_name(name)
    }
    #[cfg(not(windows))]
    {
        name == "PATH"
    }
}

/// The host variables a hook inherits: the allowlisted part of an environment, taken
/// once per run so every hook of the run sees the same values and tests can pass their
/// own.
#[derive(Debug, Clone, Default)]
pub struct HookEnv(Vec<(OsString, OsString)>);

impl HookEnv {
    /// The allowlisted part of this process's environment.
    pub fn capture() -> Self {
        Self::allowlisted(std::env::vars_os())
    }

    /// The allowlisted part of `vars`.
    fn allowlisted(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self(
            vars.into_iter()
                .filter(|(name, _)| inherited_hook_env_name(name))
                .collect(),
        )
    }
}

/// Captures the environment for a worker spawn: the hook runtime allowlist, Unix
/// `TMPDIR`, the TLS root overrides where supported, and in the hodd-test driver the
/// worker seam controls.
pub(crate) fn worker_environment(binary: crate::Binary) -> Vec<(OsString, OsString)> {
    let driver = binary == crate::Binary::Driver;
    std::env::vars_os()
        .filter(|(name, _)| inherited_worker_env_name(name, driver))
        .collect()
}

// On Linux the REST client's system trust reads the installed root bundle and honours
// these overrides. On Windows it asks the platform trust store instead.
// hodd builds only for Windows and Linux (the guard in platform.rs).
const WORKER_USES_NATIVE_CERT_OVERRIDES: bool = cfg!(target_os = "linux");

fn inherited_worker_env_name(name: &OsStr, driver: bool) -> bool {
    if inherited_hook_env_name(name) || (cfg!(unix) && name == "TMPDIR") {
        return true;
    }
    if WORKER_USES_NATIVE_CERT_OVERRIDES && (name == "SSL_CERT_FILE" || name == "SSL_CERT_DIR") {
        return true;
    }
    let listed = |list: &[&str]| {
        list.iter().any(|allowed| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(allowed)
            } else {
                name == *allowed
            }
        })
    };
    // The child runs the same binary. Only hodd-test reads these worker controls.
    // Fake VSS is configured in the supervisor.
    driver
        && listed(&[
            seams::FAKE_WORKER_HANG,
            seams::FAKE_WORKER_MARKER,
            seams::BENCH_WORKER_REPORT,
        ])
}

/// A hook's argv: a non-empty program and its arguments, never a shell string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCommand {
    program: String,
    args: Vec<String>,
}

impl HookCommand {
    /// Refuses an empty program, including for callers outside config loading.
    pub fn new(program: String, args: Vec<String>) -> Result<Self> {
        if program.is_empty() {
            bail!("empty hook command");
        }
        Ok(Self { program, args })
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// The program followed by its arguments.
    pub fn argv(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.program.as_str()).chain(self.args.iter().map(String::as_str))
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: HookStatus,
    pub artifacts: Vec<Artifact>,
    /// The run bound that stopped the hook or the check of its manifest, or left it no time to
    /// start; `None` when the hook ended on its own, failed otherwise, or hit its own
    /// `timeout`. Separate from how its reap went.
    pub cut_by_run: Option<Cutoff>,
    /// The check of the manifest was given up and may still run ([`step::Lost::running`]).
    pub check_running: bool,
}

/// The run's bounds on one hook: it is stopped by `by` (the run bound of its phase), and
/// once killed, reaped within [`HOOK_REAP_TIMEOUT`] but never past `reap_ceiling`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub by: Deadline,
    pub reap_ceiling: Deadline,
}

/// What a manifest hook writes: `{"run_id": ..., "files": [{"path": ..., "size": ...}]}`,
/// nothing more. Unknown fields are refused, so a hook cannot promise something (a
/// database name, a kind) that hodd silently drops. No version field: `run_id` binds
/// the file to the run and the strict decode makes any shape change a loud failure.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    run_id: String,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    path: String,
    size: u64,
}

/// What an interrupt does to a hook of phase `when`. `always-after` is the cleanup phase:
/// an interrupt neither skips nor stops it, so a run cut short still cleans up what its
/// before-snapshot hooks staged. Every other phase starts nothing after an interrupt, and
/// a running hook of it is stopped.
pub fn runs_on_interrupt(when: HookWhen) -> OnInterrupt {
    match when {
        HookWhen::AlwaysAfter => OnInterrupt::RunOn,
        HookWhen::BeforeSnapshot | HookWhen::AfterSuccess => OnInterrupt::Stop,
    }
}

/// Parses a nonempty manifest for this run and requires absolute artifact paths inside a
/// configured root (`roots`), so that every listed file can be in the snapshot. Each
/// path is replaced by its archive key ([`hodd_source::artifact_key`]): the filesystem,
/// not a guessed case rule, decides which root holds it and how it is spelled, so the
/// worker's exact lookup in the committed snapshot uses the spelling the walker records.
/// The worker checks file type and size against the committed snapshot. That the files are
/// this run's is the hook's promise, which nothing here or there can check.
fn read_manifest(path: &Path, run_id: &str, roots: &Roots) -> Result<Vec<Artifact>> {
    let mut text = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("manifest {} not written", path.display()))?
        .take(ARTIFACT_BUDGET as u64 + 1)
        .read_to_end(&mut text)
        .with_context(|| format!("reading manifest {}", path.display()))?;
    if text.len() > ARTIFACT_BUDGET {
        bail!("manifest exceeds {ARTIFACT_BUDGET} bytes");
    }
    let m: Manifest = serde_json::from_slice(&text).context("manifest is not valid JSON")?;
    if m.run_id != run_id {
        bail!(
            "manifest run_id `{}` is not this run (`{run_id}`)",
            m.run_id
        );
    }
    if m.files.is_empty() {
        bail!("manifest must list at least one artifact");
    }
    if m.files.len() > MAX_MANIFEST_ARTIFACTS {
        bail!("manifest exceeds {MAX_MANIFEST_ARTIFACTS} artifacts");
    }
    m.files
        .into_iter()
        .map(|f| {
            if !Path::new(&f.path).is_absolute() {
                bail!("manifest artifact path `{}` must be absolute", f.path);
            }
            let path = hodd_source::artifact_key(&f.path, roots)
                .map_err(|e| anyhow!("manifest artifact path `{}`: {e}", f.path))?;
            Ok(Artifact { path, size: f.size })
        })
        .collect()
}

/// Run directories (run log, hook logs, manifests) kept under `<state-dir>/runs`, the
/// current run's included: every attempt past admission makes one. A count,
/// not a wait: the prune test drives it with a few dozen empty directories, so it stays a
/// fixed value rather than a parameter no caller varies.
pub const KEPT_RUN_DIRS: usize = 30;

/// Keeps the [`KEPT_RUN_DIRS`] run directories with the newest modification time, always
/// including `current`'s when it exists, and removes the rest. Logs and manifests are
/// disposable. Only real directories named by a run id are touched; a `runs` that is
/// itself a link or junction is left alone. Best effort: failures are logged.
///
/// A run prunes at its start, so runs that all end in a console close or a kill keep no more
/// than others. An interrupt stops it, since a removal can use up the time the status needs;
/// what is left goes with a later run. So does the directory too many that is left when
/// `current`'s is only made later, by a hook, because its log could not be.
///
/// Ordered by directory time, not by the journal: compaction drops runs resolved as
/// `not` or partial, so the journal cannot rank the failed runs whose hook logs an
/// operator most needs. Run ids are random and carry no order.
pub fn prune_run_dirs(runs: &Path, current: &str) {
    match std::fs::symlink_metadata(runs) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            log::warn!("not pruning {}: not a plain directory", runs.display());
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            log::warn!("not pruning {}: {e}", runs.display());
            return;
        }
    }
    let entries = match std::fs::read_dir(runs) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("not pruning {}: {e}", runs.display());
            return;
        }
    };
    // A list cut short here removes nothing below: the interrupt stays recorded.
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .take_while(|_| !crate::interrupt::requested())
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            name != OsStr::new(current) && RunId::is_run_dir_name(&name)
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            // `DirEntry::metadata` does not follow links: links and junctions are skipped.
            meta.is_dir()
                .then(|| (meta.modified().unwrap_or(std::time::UNIX_EPOCH), e.path()))
        })
        .collect();
    // The current run takes a slot only when it made a directory (one refused before its
    // run log opened, or whose directory could not be created, has none).
    let own = usize::from(std::fs::symlink_metadata(runs.join(current)).is_ok_and(|m| m.is_dir()));
    let keep = KEPT_RUN_DIRS.saturating_sub(own);
    if dirs.len() <= keep {
        return;
    }
    // Newest first. Equal times fall back to the name, which carries no order of its own
    // but makes the cut the same for the same set of directories.
    dirs.sort_by(|a, b| b.cmp(a));
    for (_, path) in dirs.drain(keep..) {
        if crate::interrupt::requested() {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&path) {
            log::warn!("removing old run directory {}: {e}", path.display());
        }
    }
}

/// Runs one hook within its timeout and the run bound in `limits`, plus a bounded wait
/// for its exit after a kill. `manifest_roots` are the run's validated backup roots, which
/// bound the manifest's artifact paths: present for the before-snapshot phase, the only one
/// config lets declare a manifest, and absent for the after phases, which can run on an
/// ending reached before the roots were validated. A manifest hook given none fails before
/// it starts, so it can do no work and no empty manifest can pass. `env` the host
/// variables it inherits. `None` when an interrupt came before the hook's start was begun:
/// the hook was skipped, not failed. The start itself counts as part of the hook's run.
pub fn run(
    hook: &Hook,
    run_id: &str,
    run_dir: &RunDir,
    result: &str,
    limits: Limits,
    manifest_roots: Option<&Roots>,
    env: &HookEnv,
) -> Option<Outcome> {
    let start = Instant::now();
    // The hook's own timeout first, so it names a wait that both bounds end at once.
    let stop = Deadline::after(start, hook.timeout).min(limits.by);
    let reap = Reap {
        bound: HOOK_REAP_TIMEOUT,
        ceiling: limits.reap_ceiling,
    };
    // Set once the output file exists, so status never names a log that was not made.
    let mut log: Option<String> = None;
    let mut cut_by_run = None;
    let mut check_running = false;
    let no_time = |cutoff: Cutoff, cut_by_run: &mut Option<Cutoff>| {
        if cutoff != Cutoff::Own {
            *cut_by_run = Some(cutoff);
        }
        anyhow!("no time left to start hook ({cutoff} has passed)")
    };
    let on_interrupt = runs_on_interrupt(hook.when);
    let r = (|| -> Result<Vec<Artifact>> {
        let manifest_roots = match (hook.manifest, manifest_roots) {
            (true, None) => {
                bail!("declares a manifest outside before-snapshot, where no validated roots exist")
            }
            (true, Some(roots)) => Some(roots),
            (false, _) => None,
        };
        // Live:a console close already recorded leaves a hook no time to start.
        if let Err(cutoff) = stop.live().remaining(start) {
            return Err(no_time(cutoff, &mut cut_by_run));
        }
        let (program, args) = (hook.command.program(), hook.command.args());
        let run_dir = run_dir
            .absolute()
            .with_context(|| format!("resolving hook directory {}", run_dir.path().display()))?;
        let log_path = run_dir.hook_log(&hook.name);
        let manifest: Option<(PathBuf, &Roots)> =
            manifest_roots.map(|roots| (run_dir.hook_manifest(&hook.name), roots));
        let manifest_path = manifest.as_ref().map(|(m, _)| m);
        let run_dir = run_dir.path();
        std::fs::create_dir_all(run_dir)
            .with_context(|| format!("creating hook directory {}", run_dir.display()))?;
        if let Some(m) = &manifest_path {
            // Require a clean manifest path so a successful hook cannot hand us a
            // leftover file. The manifest's run id alone cannot prove who wrote it.
            match std::fs::remove_file(m) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("removing stale manifest {}", m.display()));
                }
            }
        }
        // The hook writes its log directly, with no byte cap: a cap needs a pipe and a
        // copier whose end of file waits on every descendant holding the handle, a new
        // way to hang, for output of a program the operator configured. Old logs go with
        // their run directory (`prune_run_dirs`).
        let output = std::fs::File::create(&log_path)
            .with_context(|| format!("creating hook output file {}", log_path.display()))?;
        log = Some(log_path.display().to_string());
        let stdout = output.try_clone().context("duplicating hook output file")?;
        // The inherited names are allowlisted, and none of the hook's own is among them.
        let mut env = env.0.clone();
        for (name, value) in [
            (ENV_HODD_RUN_ID, run_id),
            (ENV_HODD_PHASE, hook.when.as_str()),
            (ENV_HODD_RESULT, result),
        ] {
            env.push((name.into(), value.into()));
        }
        if let Some(m) = &manifest_path {
            env.push((ENV_HODD_MANIFEST.into(), m.into()));
        }
        let mut launch = Launch::new(program.into(), env);
        launch.args = args.iter().map(Into::into).collect();
        launch.cwd = Some(run_dir.to_path_buf());
        launch.stdout = stdout.into();
        launch.stderr = output.into();
        #[cfg(windows)]
        {
            launch.no_console = true;
        }
        // Checked first: an interrupt observed before the spawn is a skip, not a failed
        // hook, even when the budget also ran out meanwhile. An always-after hook is
        // started anyway: it is the cleanup an interrupted run still owes.
        if on_interrupt == OnInterrupt::Stop && crate::interrupt::requested() {
            return Err(anyhow::Error::new(NotStarted));
        }
        if let Err(cutoff) = stop.live().remaining(Instant::now()) {
            return Err(no_time(cutoff, &mut cut_by_run));
        }
        // The hook's process tree is killed when it ends or is stopped. Work it handed to
        // a service, such as a SQL Server BACKUP, is not cancelled.
        let child = platform::spawn(launch).with_context(|| format!("starting `{program}`"))?;
        // A console close stops the hook here. The shared reap path cuts the reap at the
        // close deadline, just as it does for the worker.
        let status = match child.supervise(stop, &reap, None, on_interrupt, || Ok(())) {
            ChildOutcome::Exited(status, _) => status,
            ChildOutcome::NotStarted(error, gone) => {
                let error = anyhow!(error).context(format!("starting `{program}`"));
                return Err(stop_error(error, gone));
            }
            ChildOutcome::Stopped {
                reason,
                gone,
                starting,
            } => {
                // Says where to look: the program or a `PATH` directory did not answer.
                let phase = if starting {
                    format!(" while starting `{program}`")
                } else {
                    String::new()
                };
                let error = match reason {
                    ChildStop::Deadline(cutoff) => {
                        if cutoff != Cutoff::Own {
                            cut_by_run = Some(cutoff);
                        }
                        anyhow!(
                            "timed out at {cutoff} after {:.1}s{phase}",
                            start.elapsed().as_secs_f64()
                        )
                    }
                    ChildStop::Interrupt => anyhow!("interrupted{phase}"),
                    ChildStop::WaitFailed(e) => anyhow!(e).context("waiting for hook process"),
                };
                return Err(stop_error(error, gone));
            }
        };
        if !status.success() {
            bail!("exited with {status}");
        }
        let Some((path, roots)) = manifest else {
            return Ok(Vec::new());
        };
        // A step, since the check looks the artifacts up below the roots. The hook is over, so
        // its own timeout no longer counts. Only a phase that an interrupt stops has manifests.
        let what = format!("checking manifest {}", path.display());
        let (run_id, roots) = (run_id.to_string(), roots.clone());
        step::wait_for(limits.by, move || read_manifest(&path, &run_id, &roots))
            .unwrap_or_else(|lost| {
                check_running = lost.running;
                Err(match lost.why {
                    step::Why::Interrupt => anyhow!("interrupted"),
                    step::Why::Cutoff(cutoff) => {
                        cut_by_run = Some(cutoff);
                        anyhow!("not finished by {cutoff}")
                    }
                    step::Why::Failed(e) => anyhow!(e),
                })
            })
            .context(what)
    })();
    let secs = start.elapsed().as_secs();
    Some(match r {
        Err(e) if e.is::<NotStarted>() => return None,
        Ok(artifacts) => Outcome {
            status: HookStatus {
                name: hook.name.clone(),
                ok: true,
                secs,
                error: None,
                log,
            },
            artifacts,
            cut_by_run,
            check_running,
        },
        // Not logged here: the caller logs it at the severity the phase and policy give.
        // The run id and log path are fields of the report, not part of this text.
        Err(e) => Outcome {
            status: HookStatus {
                name: hook.name.clone(),
                ok: false,
                secs,
                error: Some(format!("{e:#}")),
                log,
            },
            artifacts: Vec::new(),
            cut_by_run,
            check_running,
        },
    })
}

/// An interrupt seen before the hook's start was begun.
#[derive(Debug)]
struct NotStarted;

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted before the hook started")
    }
}

impl std::error::Error for NotStarted {}

fn stop_error(error: anyhow::Error, gone: Result<ChildGone, Unconfirmed>) -> anyhow::Error {
    match gone {
        Ok(_) => error,
        Err(unconfirmed) => error.context(format!("hook {unconfirmed}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OnFailure;
    use std::collections::BTreeSet;

    /// Roots for test manifests: artifacts must lie under `/s`.
    #[cfg(unix)]
    fn roots() -> Result<Roots> {
        Ok(Roots::parse(&["/s"])?)
    }

    /// A run bound `left` from now, as before-snapshot hooks get it, reaped within the hook
    /// bound alone.
    fn limits(left: Duration) -> Limits {
        Limits {
            by: Deadline::at(Instant::now() + left, Cutoff::Soft),
            reap_ceiling: Deadline::never(),
        }
    }

    #[cfg(unix)]
    fn hook(name: &str, script: &str, manifest: bool, timeout: u64) -> Hook {
        Hook {
            name: name.into(),
            when: HookWhen::BeforeSnapshot,
            command: HookCommand {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            },
            timeout: Duration::from_secs(timeout),
            on_failure: OnFailure::Abort,
            manifest,
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture mtimes")]
    fn old_run_dirs_are_pruned_keeping_the_current_one() -> Result<()> {
        fn set_mtime(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
                };
                options
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
            options.read(true).open(path)?.set_modified(time)
        }

        let d = hodd_test_fixture::TestDir::new()?;
        let runs = crate::state::StateDir::new(d.path().into()).runs();
        let current = RunId::random()?.to_string();
        std::fs::create_dir_all(runs.join(&current))?;
        set_mtime(&runs.join(&current), std::time::UNIX_EPOCH)?;
        let mut ids = Vec::new();
        for n in 0..KEPT_RUN_DIRS + 3 {
            let id = RunId::random()?.to_string();
            let dir = runs.join(&id);
            std::fs::create_dir(&dir)?;
            std::fs::write(dir.join("h.log"), b"x")?;
            let age = std::time::Duration::from_secs(1000 - u64::try_from(n)?);
            set_mtime(&dir, std::time::SystemTime::now() - age)?;
            ids.push(id);
        }
        std::fs::create_dir(runs.join("not-a-run"))?;
        prune_run_dirs(&runs, &current);
        assert!(runs.join(&current).is_dir());
        assert!(runs.join("not-a-run").is_dir());
        // The oldest four go; the newest KEPT_RUN_DIRS - 1 stay beside the current run.
        for (n, id) in ids.iter().enumerate() {
            assert_eq!(runs.join(id).exists(), n >= 4, "{n}");
        }
        // A run that made no directory takes no slot: the remaining KEPT_RUN_DIRS stay.
        std::fs::remove_dir(runs.join(&current))?;
        prune_run_dirs(&runs, &RunId::random()?.to_string());
        for (n, id) in ids.iter().enumerate() {
            assert_eq!(runs.join(id).exists(), n >= 4, "{n}");
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn manifest_over_byte_limit_is_refused_before_parsing() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let path = d.path().join("manifest.json");
        std::fs::File::create(&path)?.set_len(ARTIFACT_BUDGET as u64 + 1)?;
        let Err(err) = read_manifest(&path, "r1", &roots()?) else {
            anyhow::bail!("oversized manifest was accepted");
        };
        assert!(err.to_string().contains("manifest exceeds"));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn manifest_checked() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let script = r#"
test "$HODD_RUN_ID" = r1 &&
test "$HODD_PHASE" = before-snapshot &&
test -z "$HODD_RESULT" &&
test -n "$HODD_MANIFEST" &&
printf '{"run_id":"%s","files":[{"path":"/s/x.bak","size":3}]}' "$HODD_RUN_ID" > "$HODD_MANIFEST"
"#;
        let ok = hook("m", script, true, 10);
        let o = run(
            &ok,
            "r1",
            &RunDir::new(d.path().into()),
            // Before-snapshot hooks get an empty result, as the supervisor passes.
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(o.status.ok, "{:?}", o.status);
        assert_eq!(
            o.status.log.as_deref(),
            Some(d.path().join("m.log").display().to_string().as_str())
        );
        assert_eq!(
            o.artifacts,
            vec![Artifact {
                path: "/s/x.bak".into(),
                size: 3
            }]
        );
        // A field hodd does not read is refused, not dropped.
        let labelled = hook(
            "k",
            r#"printf '{"run_id":"r1","files":[{"path":"/s/x.bak","size":3,"db":"x"}]}' > "$HODD_MANIFEST""#,
            true,
            10,
        );
        let o = run(
            &labelled,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!o.status.ok);
        assert!(
            o.status
                .error
                .context("hook has an error")?
                .contains("unknown field")
        );
        let wrong = hook(
            "w",
            r#"printf '{"run_id":"other","files":[]}' > "$HODD_MANIFEST""#,
            true,
            10,
        );
        assert!(
            !run(
                &wrong,
                "r1",
                &RunDir::new(d.path().into()),
                "",
                limits(Duration::from_secs(10)),
                Some(&roots()?),
                &HookEnv::capture()
            )
            .context("hook was interrupted")?
            .status
            .ok
        );
        let missing = hook("n", "true", true, 10);
        assert!(
            !run(
                &missing,
                "r1",
                &RunDir::new(d.path().into()),
                "",
                limits(Duration::from_secs(10)),
                Some(&roots()?),
                &HookEnv::capture()
            )
            .context("hook was interrupted")?
            .status
            .ok
        );
        let outside = hook(
            "o",
            r#"printf '{"run_id":"r1","files":[{"path":"/t/x.bak","size":3}]}' > "$HODD_MANIFEST""#,
            true,
            10,
        );
        let o = run(
            &outside,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!o.status.ok);
        assert!(
            o.status
                .error
                .context("hook has an error")?
                .contains("outside every configured root")
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn empty_manifest_fails_the_hook() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let empty = hook(
            "empty",
            r#"printf '{"run_id":"r1","files":[]}' > "$HODD_MANIFEST""#,
            true,
            10,
        );
        let outcome = run(
            &empty,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!outcome.status.ok);
        assert!(outcome.artifacts.is_empty());
        assert!(
            outcome
                .status
                .error
                .context("hook has an error")?
                .contains("manifest must list at least one artifact")
        );
        Ok(())
    }

    #[test]
    fn artifact_paths_must_lie_under_a_root() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let path = |suffix: &str| {
            format!("{}{suffix}", dir.path().display()).replace('/', std::path::MAIN_SEPARATOR_STR)
        };
        let roots = Roots::parse(&[&path("/s"), &path("/data/db")])?;
        let within = |p: &str| hodd_source::artifact_key(&path(p), &roots).is_ok();
        assert!(within("/s/x.bak"));
        assert!(within("/data/db/a/b.bak"));
        assert!(!within("/data/dbx/b.bak"));
        assert!(!within("/s/../etc/passwd"));
        assert!(!within("/s/./x.bak"));
        assert!(!within("/t/x.bak"));
        Ok(())
    }

    /// Only before-snapshot hooks get roots. A manifest hook without them (a config rule
    /// broken) fails before it starts, so even an empty manifest cannot pass.
    #[test]
    fn a_manifest_hook_without_roots_fails_before_it_starts() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let hook = Hook {
            name: "m".into(),
            when: HookWhen::BeforeSnapshot,
            command: HookCommand::new("unused".into(), Vec::new())?,
            timeout: Duration::from_secs(10),
            on_failure: OnFailure::Abort,
            manifest: true,
        };
        let o = run(
            &hook,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            None,
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!o.status.ok);
        assert!(
            o.status
                .error
                .context("hook has an error")?
                .contains("no validated roots exist")
        );
        assert_eq!(o.status.log, None);
        assert!(!d.path().join("m.log").exists());
        Ok(())
    }

    /// Waits for `pid` to disappear. A killed orphan is reaped by init, briefly a zombie.
    #[cfg(unix)]
    fn gone(pid: u32) -> std::io::Result<bool> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            let probe = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("kill -0 {pid}")])
                .stderr(std::process::Stdio::null())
                .status()?;
            if !probe.success() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(false)
    }

    #[cfg(unix)]
    fn background_pid(dir: &Path) -> Result<u32> {
        let text = std::fs::read_to_string(dir.join("bg.pid"))?;
        Ok(text.trim().parse()?)
    }

    #[test]
    #[cfg(unix)]
    fn descendants_die_with_the_hook() -> Result<()> {
        // Stopped at the deadline: the background sleep is in the hook's group.
        let d = hodd_test_fixture::TestDir::new()?;
        let t = run(
            &hook("t", "sleep 30 & echo $! > bg.pid; wait", false, 10),
            "r",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_millis(500)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(
            t.status
                .error
                .context("hook has an error")?
                .contains("timed out")
        );
        assert!(gone(background_pid(d.path())?)?);
        // Exited first: what it left running is killed too.
        let d = hodd_test_fixture::TestDir::new()?;
        let o = run(
            &hook("o", "sleep 30 & echo $! > bg.pid", false, 10),
            "r",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(o.status.ok, "{:?}", o.status);
        assert!(gone(background_pid(d.path())?)?);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn failure_and_timeout() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        assert!(
            !run(
                &hook("f", "exit 2", false, 10),
                "r",
                &RunDir::new(d.path().into()),
                "",
                limits(Duration::from_secs(10)),
                Some(&roots()?),
                &HookEnv::capture(),
            )
            .context("hook was interrupted")?
            .status
            .ok
        );
        let t = run(
            &hook("t", "sleep 5", false, 10),
            "r",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_millis(300)),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!t.status.ok);
        assert!(
            t.status
                .error
                .context("hook has an error")?
                .contains("timed out at the run's soft deadline")
        );
        assert_eq!(t.cut_by_run, Some(Cutoff::Soft));
        // No time left at all: not started, and the run bound says why.
        let n = run(
            &hook("n", "true", false, 10),
            "r",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::ZERO),
            Some(&roots()?),
            &HookEnv::capture(),
        )
        .context("hook was interrupted")?;
        assert!(!n.status.ok);
        assert_eq!(n.cut_by_run, Some(Cutoff::Soft));
        // Never started, so no output file was made and none is named.
        assert_eq!(n.status.log, None);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn hook_environment_is_allowlisted() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let mut env_hook = hook("env", "", false, 10);
        env_hook.command = HookCommand {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
        };
        // A host environment holding a secret and a forged run context: only PATH passes
        // the allowlist, and the run context is hodd's own.
        let host = HookEnv::allowlisted(
            [
                ("PATH", "/hook/bin"),
                ("RESTIC_PASSWORD", "secret"),
                ("HODD_PASSWORD", "secret"),
                ("HODD_RUN_ID", "forged"),
                ("HOME", "/root"),
            ]
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let outcome = run(
            &env_hook,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            Some(&roots()?),
            &host,
        )
        .context("hook was interrupted")?;
        assert!(outcome.status.ok, "{:?}", outcome.status);

        let output = std::fs::read_to_string(d.path().join("env.log"))?;
        let actual: BTreeSet<&str> = output.lines().collect();
        let expected = BTreeSet::from([
            "PATH=/hook/bin",
            "HODD_RUN_ID=r1",
            "HODD_PHASE=before-snapshot",
            "HODD_RESULT=",
        ]);
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn hook_context_names_match_power_shell_hooks() -> Result<()> {
        let hooks_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../hooks");
        let mut referenced = BTreeSet::new();
        for entry in std::fs::read_dir(hooks_dir)? {
            let path = entry?.path();
            if path.extension().and_then(OsStr::to_str) != Some("ps1") {
                continue;
            }
            let script = std::fs::read_to_string(&path)?;
            let mut remaining = script.as_str();
            while let Some(start) = remaining.find("$env:HODD_") {
                let suffix = &remaining[start + "$env:".len()..];
                let name_len = suffix
                    .chars()
                    .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
                    .count();
                let name = &suffix[..name_len];
                assert!(
                    HOOK_CONTEXT_ENV.contains(&name),
                    "{} references undeclared hook variable {name}",
                    path.display()
                );
                referenced.insert(name.to_owned());
                remaining = &suffix[name_len..];
            }
        }
        assert!(referenced.contains(ENV_HODD_RUN_ID));
        assert!(referenced.contains(ENV_HODD_MANIFEST));
        Ok(())
    }

    #[test]
    fn windows_hook_environment_keeps_runtime_requirements_only() {
        for required in [
            "SystemRoot",
            "windir",
            "PATH",
            "PATHEXT",
            "TEMP",
            "TMP",
            "ComputerName",
            "ProgramData",
            "ProgramFiles",
        ] {
            assert!(inherited_windows_env_name(required));
        }
        for excluded in ["RESTIC_PASSWORD", "Hodd_Password", "HODD_RUN_ID"] {
            assert!(!inherited_windows_env_name(excluded));
        }
    }

    #[test]
    #[cfg(windows)]
    fn windows_hook_child_receives_allowlisted_environment() -> Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let system_root = std::env::var_os("SystemRoot").context("missing SystemRoot")?;
        let program = PathBuf::from(&system_root).join(r"System32\cmd.exe");
        let hook = Hook {
            name: "env".into(),
            when: HookWhen::BeforeSnapshot,
            command: HookCommand::new(
                program
                    .to_str()
                    .context("cmd.exe path is not Unicode")?
                    .into(),
                ["/d", "/c", "set"].map(str::to_owned).into(),
            )?,
            timeout: Duration::from_secs(10),
            on_failure: OnFailure::Abort,
            manifest: false,
        };
        let host = HookEnv::allowlisted(
            [
                ("pAtH", r"C:\hook-test"),
                ("RESTIC_PASSWORD", "secret"),
                ("Hodd_Password", "secret"),
                ("HODD_RUN_ID", "forged"),
            ]
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .into_iter()
            .chain([(OsString::from("SystemRoot"), system_root)]),
        );
        let outcome = run(
            &hook,
            "r1",
            &RunDir::new(d.path().into()),
            "",
            limits(Duration::from_secs(10)),
            None,
            &host,
        )
        .context("hook was interrupted")?;
        assert!(outcome.status.ok, "{:?}", outcome.status);

        let bytes = std::fs::read(d.path().join("env.log"))?;
        let output = String::from_utf8_lossy(&bytes);
        let lines: BTreeSet<_> = output.lines().map(str::to_ascii_uppercase).collect();
        for expected in [
            r"PATH=C:\HOOK-TEST",
            "HODD_RUN_ID=R1",
            "HODD_PHASE=BEFORE-SNAPSHOT",
        ] {
            assert!(lines.contains(expected), "{output}");
        }
        for excluded in ["RESTIC_PASSWORD=", "HODD_PASSWORD=", "HODD_RUN_ID=FORGED"] {
            assert!(
                !lines.iter().any(|line| line.starts_with(excluded)),
                "{output}"
            );
        }
        Ok(())
    }

    #[test]
    fn worker_environment_keeps_runtime_and_driver_inputs_only() {
        let inherits = |name, driver| inherited_worker_env_name(OsStr::new(name), driver);
        assert!(inherits("PATH", false));
        assert_eq!(inherits("path", false), cfg!(windows));
        assert_eq!(inherits("SystemRoot", false), cfg!(windows));
        assert_eq!(inherits("TMPDIR", false), cfg!(unix));
        // REST requests never use a proxy, and these can carry credentials.
        assert!(!inherits("HTTPS_PROXY", true));
        assert!(!inherits("https_proxy", true));
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            assert_eq!(inherits(name, false), WORKER_USES_NATIVE_CERT_OVERRIDES);
            assert!(!inherited_hook_env_name(OsStr::new(name)));
        }
        assert!(!inherits("ssl_cert_file", true));
        for name in [
            seams::FAKE_WORKER_HANG,
            seams::FAKE_WORKER_MARKER,
            seams::BENCH_WORKER_REPORT,
        ] {
            assert!(inherits(name, true));
            assert!(!inherits(name, false));
        }
        for name in [
            seams::FAKE_VSS,
            seams::FAKE_VSS_LOG,
            seams::FAKE_CONSOLE_CLOSE,
            "HODD_PASSWORD",
            "RESTIC_PASSWORD",
            "RUST_LOG",
            "RUST_BACKTRACE",
            "LLVM_PROFILE_FILE",
            "SSLKEYLOGFILE",
            ENV_HODD_RUN_ID,
        ] {
            assert!(!inherits(name, true));
        }
    }
}
