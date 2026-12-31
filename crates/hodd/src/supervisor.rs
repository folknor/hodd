//! `hodd backup`, the supervisor.
//!
//! Owns the run lock, the journal, hooks, the deadline and the single status writer. The
//! archive runs in a `hodd worker` child that it can kill on the soft deadline without
//! losing the ability to clean up and report. Ending the source iterator early would
//! look like ordinary EOF to the archiver and could publish an incomplete tree as complete.
//!
//! Before starting the worker, bind the journal to the opened repository, lock the repository,
//! reconcile outstanding runs and do the upkeep of the state directory: the end of a run may be cut
//! short, and what fails there can no longer reach the status. Run the before-snapshot hooks,
//! then create VSS if configured. Leave cleanup time by stopping the worker at the soft
//! deadline. Confirm its exit, then that the repository was locked all along, before releasing
//! VSS, record the outcome in the journal, then
//! unlock the repository, run eligible after hooks and publish the final status.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use hodd_repo::jiff::{Timestamp, tz::TimeZone};
use hodd_repo::repofile::{LockFile, LockId, SnapshotFile};
use hodd_repo::{LockError, LockOwner, LockWaits, OpenStatus, Repository, SnapshotListing};
use hodd_source::ValidatedExcludes;
use hodd_vss::WriterFinding;

use crate::config::{Config, HookWhen, OnFailure, ValidatedRoots, VssMode};
use crate::deadline::{Cutoff, Deadline};
use crate::evidence::Evidence;
use crate::exit::Exit;
use crate::hooks;
use crate::interrupt;
use crate::journal::{self, Entry, Journal, Quality, State, UnsupportedFormat};
use crate::lock;
use crate::platform::{
    ChildGone, ChildOutcome, ChildStop, Launch, OnInterrupt, Reap, Stdio, Unconfirmed, Wake,
};
use crate::protocol::tags::{ARTIFACT_CHECKS_TAG, HODD_TAG, MANIFEST_FAILURE_TAG, run_tag};
use crate::protocol::{self, Artifact, Counts, FRAME_MAX, Job, Msg, ResolverSpec, WorkerResult};
use crate::repo::RepoTarget;
use crate::repo_lock::{self, Keeper, Pace};
use crate::rest::Budget;
use crate::run_id::RunId;
use crate::state::StateDir;
use crate::status::limits::{MESSAGE_BYTES, bounded, shorten};
use crate::status::{self, Cleanup, Commit, LastSuccess, Status, Vss, VssRelease, WriterStatus};
use crate::step::{self, NotifyOnDrop};
use crate::vss::{self, Finish, Finished, Release, ShadowSet, Start};

use diagnostics::{Diagnostics, RepositoryWarnings};

/// How long a killed worker may take to actually exit, never past `max-runtime`. Not made
/// configurable for tests: no test process can refuse a kill, so a shorter bound would
/// exercise nothing; `settle`'s unit tests cover the unconfirmed-exit outcomes.
const REAP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the confirmation of the repository lock, and its release, may each take. Room for a
/// second try if one request gets no answer. See [`Run::lock_wait`].
const LOCK_TIMEOUT: Duration = Duration::from_secs(45);
const LOCK_LOST: &str = "the repository lock was removed while the backup ran, so it was stopped";
/// Decoded worker messages queued between the reader and the supervisor. With
/// [`FRAME_MAX`] this bounds what the queue can hold at about 256 MiB of wire payload.
const QUEUE: usize = 8;

/// A missing or malformed greeting leaves a live child subject to the normal soft
/// deadline. Check the bound here too: supervise calls its drain before checking time.
fn take_worker_job<T>(
    pending: &mut Option<T>,
    greeting: &Receiver<String>,
    expected: &str,
    stop_at: Deadline,
) -> io::Result<Option<T>> {
    if pending.is_none() || stop_at.remaining(Instant::now()).is_err() || interrupt::requested() {
        return Ok(None);
    }
    let Ok(received) = greeting.try_recv() else {
        return Ok(None);
    };
    if received != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker build greeting does not match the supervisor",
        ));
    }
    Ok(pending.take())
}

/// Reads the worker's newline-delimited messages into `tx` until end of file. Returns
/// whether every line was read and decoded: only then can the absence of `started` prove
/// the worker never reached the archive. A line over [`FRAME_MAX`] is skipped up to its
/// own newline, so the next line is still read.
fn read_worker_output(mut r: impl BufRead, mut send: impl FnMut(Msg) -> bool) -> bool {
    let mut clean = true;
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut over = false;
        let mut eof = false;
        loop {
            let avail = match r.fill_buf() {
                Ok(avail) => avail,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    // Reaches status as a worker warning; the run outcome still depends
                    // on what the worker reported before this.
                    _ = send(Msg::Warning {
                        message: format!(
                            "reading worker output failed: {e}; its report is incomplete"
                        ),
                    });
                    return false;
                }
            };
            if avail.is_empty() {
                eof = true;
                break;
            }
            let newline = avail.iter().position(|&b| b == b'\n');
            let end = newline.unwrap_or(avail.len());
            if !over {
                if line.len() + end > FRAME_MAX {
                    over = true;
                    line.clear();
                    line.shrink_to_fit();
                } else {
                    line.extend_from_slice(&avail[..end]);
                }
            }
            r.consume(end + usize::from(newline.is_some()));
            if newline.is_some() {
                break;
            }
        }
        // A discarded line reaches status as a worker warning, so a report left
        // incomplete says why. Its text is not echoed: serde_json's message can quote it.
        let discarded = if over {
            Some(format!(
                "worker wrote a line over {FRAME_MAX} bytes; discarded, its report is incomplete"
            ))
        } else if !(eof && line.is_empty()) {
            let text = line.strip_suffix(b"\r").unwrap_or(&line);
            match serde_json::from_slice::<Msg>(text) {
                Ok(m) => {
                    if !send(m) {
                        return false;
                    }
                    None
                }
                Err(e) => Some(format!(
                    "worker wrote an unreadable line ({:?} error at column {}, {} bytes); discarded, its report is incomplete",
                    e.classify(),
                    e.column(),
                    text.len()
                )),
            }
        } else {
            None
        };
        if let Some(message) = discarded {
            clean = false;
            if !send(Msg::Warning { message }) {
                return false;
            }
        }
        if eof {
            return clean;
        }
    }
}

#[derive(Debug, Clone)]
pub struct Args {
    pub dry_run: bool,
    pub no_vss: bool,
    /// The registered task's `ExecutionTimeLimit` from its command line; `None` for a
    /// manual run, which is not checked.
    pub task_time_limit_minutes: Option<u64>,
    /// The `-v` count, handed to the worker in its job.
    pub verbosity: u8,
    /// Read and checked at process start, so a bad seam refused the run before its lock.
    pub vss_seams: crate::worker::seams::VssSeams,
    /// The seam that lets SIGTERM stand for a console close.
    // Refused on Windows, which has real console closes.
    #[cfg_attr(windows, allow(dead_code))]
    pub close_on_sigterm: bool,
    /// The running binary, which decides what environment the worker child inherits.
    /// No default: a driver run that lost it would start workers without their seams.
    pub binary: crate::Binary,
}

/// Task Scheduler's outer backstop for a run of `max_runtime`, in whole
/// minutes rounded up. `check-config --task-time-limit` prints it for register-task.ps1,
/// which puts it both in the task's `ExecutionTimeLimit` and on its command line, and a
/// run started with a smaller value refuses before any work.
///
/// The margin is outer slack, not a sum of what it covers. Few waits can run past
/// `max-runtime`, none grows with the configuration, and together they take well under a
/// minute: the reap of one hook (hooks run one after another, and those left once
/// `max-runtime` has passed fail before their start, however many are configured), the
/// status lock and the log flushes. The rest is synchronous work that cannot be cut and so
/// has no bound to add up: COM calls, and journal and status publication.
pub fn task_time_limit_minutes(max_runtime: Duration) -> u64 {
    const BACKSTOP_MARGIN_MINUTES: u64 = 30;
    max_runtime.as_secs().div_ceil(60) + BACKSTOP_MARGIN_MINUTES
}

/// A settled outcome the journal did not take.
struct Unrecorded {
    entry: Entry,
    error: anyhow::Error,
}

/// Mutable state of one run, turned into `status.json` at the end.
struct Run<'a> {
    cfg: &'a Config,
    /// The host variables every hook of this run inherits, read once at its start.
    hook_env: hooks::HookEnv,
    args: Args,
    run_id: String,
    log: Option<String>,
    /// The snapshot host, resolved once after the journal records the start so a lookup
    /// failure ends the run through `finish` like any other; `None` when it failed.
    host: Option<String>,
    started: Timestamp,
    start: Instant,
    deadline: Instant,
    /// The state directory as the run lock resolved it.
    state: StateDir,
    journal: Journal<'a>,
    commit: Commit,
    quality: Option<Quality>,
    cleanup: Cleanup,
    snapshot_id: Option<String>,
    vss: Vss,
    /// What the archive did, from the first message that says so.
    counts: Option<Counts>,
    result: Option<WorkerResult>,
    /// The latest of the worker's counted warnings, and whether they are its final ones.
    worker_notes: (Vec<String>, bool),
    diagnostics: Diagnostics,
    hooks: Vec<crate::status::HookStatus>,
    artifacts: Vec<Artifact>,
    manifest_failed: bool,
    entries: Vec<Entry>,
    /// Indices in journal order. Entries are updated in place or appended, never reordered.
    undecided: Vec<(usize, &'static str)>,
    /// The history read and every append of this run succeeded, so compaction may run and
    /// undecided runs may be closed.
    journal_intact: bool,
    /// The journal's repository bindings, as read with `entries` (normally none or one).
    repositories: Vec<String>,
    /// The history read succeeded with no unreadable line, so a journal without a
    /// binding really holds none (no damaged binding line was skipped).
    history_clean: bool,
    /// Snapshot set held through worker exit confirmation.
    vss_set: Option<Box<dyn ShadowSet>>,
    vss_release: Option<VssRelease>,
    writers: WriterSample,
    /// Whether a worker process may still read through the snapshot set.
    worker: Worker,
    /// The run's lock in the repository, until it is released.
    lock: Option<Keeper>,
    /// The repository was locked, and that the lock outlived the worker is not confirmed.
    lock_unproven: bool,
    /// A step before the worker gave no result ([`step::Lost::running`]), so its thread may
    /// still run when the process ends.
    step_lost: &'a mut bool,
}

/// The worker's liveness, as far as the set's release is concerned. It turns
/// [`Worker::Unconfirmed`] before the spawn is attempted and leaves that state only with a
/// [`ChildGone`] proof, so any path that returns without one leaves the set alone.
#[derive(Debug)]
enum Worker {
    NotSpawned,
    Gone(ChildGone),
    Unconfirmed,
}

impl From<Result<ChildGone, Unconfirmed>> for Worker {
    fn from(gone: Result<ChildGone, Unconfirmed>) -> Self {
        match gone {
            Ok(gone) => Self::Gone(gone),
            Err(_) => Self::Unconfirmed,
        }
    }
}

/// What the supervisor knows once the worker is gone or given up on.
#[derive(Debug, Clone, Copy, Default)]
struct WorkerOutcome<'a> {
    /// The supervisor stopped it (deadline, Ctrl-C).
    stop: Option<Stop>,
    /// Ctrl-C was seen by the end of supervision.
    interrupted: bool,
    dry_run: bool,
    /// `started` was received.
    started: bool,
    /// `committed` (or a result naming a snapshot) was received.
    committed: bool,
    /// The worker was never given its job, without which it cannot commit.
    job_withheld: bool,
    /// The worker's whole output was read and decoded up to end of file.
    report_complete: bool,
    /// A `fatal` message was received.
    fatal: bool,
    result: Option<&'a WorkerResult>,
}

/// How a run ends after the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Stopped(Stop),
    Failed(Exit),
    NoReport(Exit),
    /// The final result decides the exit.
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Settled<'a> {
    commit: Commit,
    ending: Ending,
    /// The final result, the only thing that decides quality here, on every ending. Without
    /// one a committed run has no quality, and the next run looks its snapshot up: how the
    /// worker ended says nothing about what the snapshot holds.
    report: Option<&'a WorkerResult>,
}

/// The one commit rule: a received snapshot id is
/// `committed`; `not` needs proof that no snapshot can exist, which is a dry run, a worker
/// that never got its job, or a whole, decoded report without `started` (the worker sends it
/// before the archive and stops if it cannot); everything else is `unknown`.
fn settle<'a>(o: &WorkerOutcome<'a>) -> Settled<'a> {
    let commit = if o.committed {
        Commit::Committed
    } else if o.dry_run || o.job_withheld || (!o.started && o.report_complete) {
        Commit::Not
    } else {
        Commit::Unknown
    };
    let committed = commit == Commit::Committed;
    // The worker can receive a console close first. Only classify a missing report
    // as an interrupt if our own handler has observed one by now. A worker exit
    // code alone cannot distinguish a scheduler stop from an unrelated loss.
    let stop = o
        .stop
        .or((o.interrupted && o.result.is_none()).then_some(Stop::Interrupt));
    // The final result carries the summary and artifact checks that determine
    // quality. A damaged stream can lose diagnostics or commit evidence, so
    // report integrity is diagnosed separately and still limits proof of no commit.
    let report = o.result.filter(|_| !o.fatal);
    let unproven = if committed {
        Exit::Partial
    } else {
        Exit::Fatal
    };
    let ending = if let Some(stop) = stop {
        Ending::Stopped(stop)
    } else if o.fatal {
        Ending::Failed(unproven)
    } else if report.is_some() {
        Ending::Reported
    } else {
        Ending::NoReport(unproven)
    };
    Settled {
        commit,
        ending,
        report,
    }
}

/// How to release a live snapshot set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseAction {
    /// Neither complete nor abort: the set is left for process exit.
    Leave(LeaveReason),
    Complete,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaveReason {
    WorkerUnconfirmed,
    ConsoleClosing,
}

/// The release rule: never while the worker may still read,
/// not once a console close has left no time (`close` at or before `now`), `complete()`
/// only for a committed snapshot, else `abort()`.
fn release_action(
    worker_unconfirmed: bool,
    close: Option<Instant>,
    now: Instant,
    commit: Commit,
) -> ReleaseAction {
    if worker_unconfirmed {
        ReleaseAction::Leave(LeaveReason::WorkerUnconfirmed)
    } else if close.is_some_and(|c| c <= now) {
        ReleaseAction::Leave(LeaveReason::ConsoleClosing)
    } else if commit == Commit::Committed {
        ReleaseAction::Complete
    } else {
        ReleaseAction::Abort
    }
}

/// How the before-snapshot hooks ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hooks {
    Done,
    /// An `on-failure = "abort"` hook failed: exit 21.
    Abort,
    /// An `on-failure = "abort"` hook was stopped by, or had no time left before, the
    /// run's deadline (named): exit 20.
    Deadline(String),
}

/// Why the supervisor stopped the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Deadline,
    Interrupt,
    /// The repository lock was removed under the run.
    LockLost,
}

/// Longest wait for the worker's stderr to end after its exit was confirmed. Its group is
/// gone by then, so end of file is immediate unless something outside the group holds
/// the pipe; the wait must not eat the time kept for VSS release and after hooks.
const RELAY_TAIL: Duration = Duration::from_secs(2);

/// The thread copying the worker's stderr into the log.
struct Relay {
    live: Arc<AtomicBool>,
    done: Receiver<io::Result<()>>,
}

impl Relay {
    /// Waits up to [`RELAY_TAIL`] (never past `by`) for the relay to reach end of file,
    /// then switches it off. An error says why the log may miss worker lines.
    fn finish(self, by: Deadline) -> Result<(), String> {
        let wait = by
            .live()
            .remaining(Instant::now())
            .map_or(Duration::ZERO, |left| left.min(RELAY_TAIL));
        match self.done.recv_timeout(wait) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!(
                "reading the worker's log output failed: {e}; the run log misses its last lines"
            )),
            Err(_) => Err(
                "the worker's log output did not end with it; the run log may miss its last lines"
                    .into(),
            ),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // A relay still running (a pipe held open past the worker, or a stalled log) adds
        // no more lines, so none can follow the loss that status reports.
        crate::logging::revoke(&self.live);
    }
}

/// Losing worker log lines must not fail the backup: without a relay the pipe closes and
/// the worker's writes to it fail, which its logger ignores.
fn start_relay(stderr: Option<impl io::Read + Send + 'static>) -> Result<Relay, String> {
    let lost =
        |e| format!("starting the worker log relay: {e}; the run log misses the worker's lines");
    let stderr = stderr.ok_or_else(|| lost(io::Error::other("worker stderr was not piped")))?;
    let live = Arc::new(AtomicBool::new(true));
    let (tx, done) = mpsc::channel();
    let flag = Arc::clone(&live);
    thread::Builder::new()
        .spawn(move || {
            _ = tx.send(crate::logging::relay(stderr, &flag));
        })
        .map_err(lost)?;
    Ok(Relay { live, done })
}

/// What the steps before the worker share.
struct Preflight {
    budget: crate::rest::Budget,
    /// Collected in place rather than queued: the run takes the batch only once a step is
    /// over, so a queue would hold every retry of the whole budget.
    warnings: Arc<Mutex<RepositoryWarnings>>,
}

impl Preflight {
    fn new(deadline: Instant) -> Self {
        Self {
            budget: crate::rest::Budget::new(deadline),
            warnings: Arc::default(),
        }
    }

    fn sink(&self) -> hodd_repo::ReadWarningSink {
        let warnings = Arc::clone(&self.warnings);
        Arc::new(move |warning| {
            warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .record(warning);
        })
    }
}

enum OpenLog {
    /// The run directory existed: the run must not proceed in it.
    Taken(io::Error),
    /// No log file; the run goes on without one, with this status warning.
    Failed(String),
}

/// Creates the run's directory and its log, and copies the logger's lines into it.
fn open_run_log(state: &StateDir, run_id: &str) -> Result<String, OpenLog> {
    let dir = state.run(run_id);
    match dir.create() {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(OpenLog::Taken(e)),
        Err(e) => {
            return Err(OpenLog::Failed(format!(
                "no run log: creating {}: {e}",
                dir.path().display()
            )));
        }
    }
    let path = dir.log();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| OpenLog::Failed(format!("no run log: creating {}: {e}", path.display())))?;
    crate::logging::attach_file(file).map_err(|e| {
        OpenLog::Failed(format!(
            "no run log: starting the writer of {}: {e}",
            path.display()
        ))
    })?;
    Ok(path.display().to_string())
}

pub fn backup(cfg: &Config, args: Args) -> Exit {
    // Supervision must never wait on a log, so there is no fallback to direct writes.
    let log = match crate::logging::deliver() {
        Ok(log) => log,
        Err(e) => {
            return refuse(
                cfg,
                Exit::Fatal,
                None,
                &format!("starting the log writer: {e}"),
            );
        }
    };
    #[cfg(target_os = "linux")]
    if args.close_on_sigterm {
        interrupt::close_on_sigterm();
    }
    interrupt::install();
    let mut step_lost = false;
    let exit = backup_inner(cfg, args, &mut step_lost);
    let left_behind = step_lost || crate::platform::start_left_behind();
    if left_behind {
        log::info!(
            "a step or the start of a program is not over: ending the process without its thread"
        );
    }
    // The run lock is released by now, on purpose. A thread stuck in a call that the system
    // cannot cancel can keep the process from going away. If that kept the lock too, every
    // later run would be refused with the old status left in place, instead of reporting that
    // it got no answer either. The `step` module says why the thread may overlap the next run.
    // Before `take`: a closing console ends the process once it returns.
    log.flush();
    if left_behind {
        // Everything the run has to say is written. The ordinary end of a process on Windows
        // can block on the thread, which may be anywhere in a system library. Before `take`
        // too, so that a closing console cannot replace the exit code.
        crate::platform::end_process(exit.code());
    }
    interrupt::take();
    exit
}

/// Refusals before journal admission preserve the previous report. The event is
/// independent of the state directory and can report failures opening it.
fn refuse(cfg: &Config, exit: Exit, run_id: Option<&str>, reason: &str) -> Exit {
    log::error!("{reason}");
    if cfg.event_log
        && let Err(err) = crate::eventlog::write_refusal(exit, run_id, reason)
    {
        log::error!("writing the event log entry: {err}");
    }
    exit
}

/// The run reads its ambient inputs (run id, wall clock, `Instant`, the FNTB registry and
/// machine folders, `current_exe`, the VSS provider, interrupt state) where it acts on them, not through an
/// injected context: every `Run` step is interleaved with repository, worker, hook and
/// filesystem effects, so a context of those reads alone would make no step unit-testable.
/// Instead each decision is a pure function over the facts observed (`settle`,
/// `release_action`, `task_time_limit_minutes`, `TimeWindow::intersects`) with unit tests,
/// and the wiring is tested end to end with the environment-selected fakes.
/// A new decision follows the same rule.
///
/// Sets `step_lost` if the thread of a step before the worker may still run
/// ([`Run::step_lost`]).
fn backup_inner(cfg: &Config, args: Args, step_lost: &mut bool) -> Exit {
    // A held lock or a maintenance-window refusal leaves the journal and last status
    // untouched. Admissions beyond this point need a synced started record.
    let mut lock = match lock::acquire(&cfg.state) {
        Ok(Some(l)) => l,
        Ok(None) => {
            return refuse(
                cfg,
                Exit::Locked,
                None,
                &format!("another hodd run holds {}", cfg.state.lock_file().display()),
            );
        }
        Err(e) => {
            return refuse(cfg, Exit::Fatal, None, &format!("{e:#}"));
        }
    };
    let run_id = match RunId::random() {
        Ok(id) => id.to_string(),
        Err(err) => {
            return refuse(
                cfg,
                Exit::Fatal,
                None,
                &format!("could not generate a run ID: {err}"),
            );
        }
    };
    // From here every line carries the run, the refusals before the run log included.
    crate::logging::tag_run(&run_id);
    // Start the monotonic budget before sampling the wall clock for admission, so
    // opening the run log and writing the journal cannot move the deadline later.
    let start = Instant::now();
    let Some(deadline) = start.checked_add(cfg.max_runtime) else {
        return refuse(
            cfg,
            Exit::Fatal,
            Some(&run_id),
            "max-runtime exceeds the supported monotonic deadline",
        );
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "admission and status use the run's wall-clock start"
    )]
    let started = Timestamp::now();
    if let Some(w) = cfg.no_start_after {
        let zone = match TimeZone::try_system() {
            Ok(zone) => zone,
            Err(e) => {
                return refuse(
                    cfg,
                    Exit::MaintenanceWindow,
                    Some(&run_id),
                    &format!(
                        "refusing to start: cannot evaluate no-start-after without the system time zone: {e}"
                    ),
                );
            }
        };
        let now = started.to_zoned_datetime(zone);
        // Reserve the same cleanup slack for manual and scheduled runs. The allowance
        // is an admission estimate, since synchronous work can outlast the deadline. What
        // keeps restic from pruning under a backup is the lock in the repository. The window
        // keeps a backup from blocking maintenance, or from losing its server to it.
        let allowance = Duration::from_secs(task_time_limit_minutes(cfg.max_runtime) * 60);
        log::info!("evaluating no-start-after at {now}");
        if w.intersects(&now, allowance) {
            return refuse(
                cfg,
                Exit::MaintenanceWindow,
                Some(&run_id),
                &format!(
                    "refusing to start at {now}: the {allowance:?} allowance reaches the maintenance window ({w})"
                ),
            );
        }
    }
    // Every state path of the run comes from the lock's resolved directory.
    let state = lock.state().clone();
    // Open the run log before journal admission so it also covers refusals that publish
    // status. A log creation failure is reported with the run's other warnings.
    let (log, log_warning) = match open_run_log(&state, &run_id) {
        Ok(path) => (Some(path), None),
        Err(OpenLog::Taken(e)) => {
            return refuse(
                cfg,
                Exit::Fatal,
                Some(&run_id),
                &format!("run directory already exists, not reusing it: {e}"),
            );
        }
        Err(OpenLog::Failed(warning)) => (None, Some(warning)),
    };
    let mut journal = Journal::new(&mut lock);
    // Read before the first append, which must not touch a journal of another format. The
    // status file is left alone then too: the hodd that wrote the journal wrote it.
    //
    // Reading before any step that can fail also means every status this run
    // writes keeps `last_success` and `unresolved_runs`: a repository that cannot be
    // reached says nothing about earlier runs. Reconciliation and parent selection
    // still wait for a usable snapshot listing.
    let (mut history, read_error) = match journal.latest() {
        Ok(read) => (read, None),
        Err(e) if e.is::<UnsupportedFormat>() => {
            return refuse(cfg, Exit::Fatal, Some(&run_id), &format!("{e:#}"));
        }
        Err(e) => (
            journal::JournalRead::default(),
            Some(format!(
                "cannot read the run journal; run history is unavailable: {e:#}"
            )),
        ),
    };
    let history_clean = read_error.is_none() && !history.damaged();
    // An unread journal may be of another format, so nothing is appended to it.
    let start_error = read_error.or_else(|| {
        let started = Entry::new(&run_id, State::Started);
        match journal.append(&started) {
            Ok(()) => {
                log::info!("started");
                history.entries.push(started);
                None
            }
            Err(e) => Some(format!("cannot write the run journal: {e:#}")),
        }
    });
    // Admission against the registered task limit, before the host lookup
    // and the roots are touched: a refused run does nothing but publish its status.
    let refusal = args.task_time_limit_minutes.and_then(|registered| {
        let needed = task_time_limit_minutes(cfg.max_runtime);
        (needed > registered).then(|| {
            format!(
                "refusing to start: max-runtime {}s needs a task time limit of at least {needed} min, but the task was registered with {registered} min; re-run register-task.ps1",
                cfg.max_runtime.as_secs()
            )
        })
    });
    let refused = start_error.is_some() || refusal.is_some();
    let host = if refused {
        Ok(None)
    } else {
        cfg.snapshot_host().map(Some)
    };
    let mut run = Run {
        cfg,
        args,
        run_id,
        log,
        host: host.as_ref().ok().cloned().flatten(),
        started,
        start,
        deadline,
        hook_env: hooks::HookEnv::capture(),
        state,
        journal,
        commit: Commit::Not,
        quality: None,
        cleanup: Cleanup::Ok,
        snapshot_id: None,
        vss: Vss::Off,
        counts: None,
        result: None,
        worker_notes: Default::default(),
        diagnostics: Diagnostics::default(),
        hooks: Vec::new(),
        artifacts: Vec::new(),
        manifest_failed: false,
        entries: history.entries,
        undecided: Vec::new(),
        journal_intact: start_error.is_none(),
        repositories: history.repositories,
        history_clean,
        vss_set: None,
        vss_release: None,
        writers: WriterSample::default(),
        worker: Worker::NotSpawned,
        lock: None,
        lock_unproven: false,
        step_lost,
    };
    for warning in log_warning.into_iter().chain(history.warnings) {
        run.diagnostics.warn(warning);
    }
    run.diagnostics
        .journal_lines_omitted(history.omitted_warnings);
    // For a refused run too: it has made a directory as well.
    hooks::prune_run_dirs(&run.state.runs(), &run.run_id);
    if let Some(err) = start_error {
        run.diagnostics.error(err);
        return run.publish_status(Exit::Fatal, None);
    }
    if let Some(refusal) = refusal {
        // No after hooks: they are budgeted to the max-runtime the task cannot hold.
        run.diagnostics.error(refusal);
        let unrecorded = run.record_outcome();
        return run.publish(Exit::Fatal, unrecorded);
    }
    if let Err(e) = host {
        run.diagnostics.error(format!("{e:#}"));
        return run.finish(Exit::Fatal);
    }
    // The exit says how the backup ended. An interrupt arriving after `main()` returns
    // (during the release or the after hooks) does not rewrite it: a committed run stays
    // 0/3 with `commit` and `snapshot_id` to match. It only stops further hooks other
    // than always-after ones.
    let exit = run.main();
    if matches!(run.worker, Worker::Unconfirmed) {
        run.cleanup = run.cleanup.max(Cleanup::WorkerStuck);
    }
    // Settle VSS ownership before the after hooks.
    run.release_vss();
    run.finish(exit)
}

/// Keep the status schema unchanged. Limits apply after policy evaluation,
/// across all phases, and omissions reach the report even if warnings are full.
#[derive(Default)]
struct WriterSample {
    rows: Vec<WriterStatus>,
    findings: Vec<String>,
    omitted_rows: usize,
    omitted_findings: usize,
}

impl WriterSample {
    fn record(&mut self, rows: &[hodd_vss::WriterStatus]) {
        let keep = rows
            .len()
            .min(status::limits::MAX_WRITERS - self.rows.len());
        self.rows
            .extend(rows[..keep].iter().map(WriterStatus::from));
        self.omitted_rows += rows.len() - keep;
    }

    fn findings(&mut self, findings: &[WriterFinding]) {
        let keep = findings
            .len()
            .min(status::limits::MAX_WRITER_FINDINGS - self.findings.len());
        self.findings.extend(
            findings[..keep]
                .iter()
                .map(|f| bounded(f.to_string(), MESSAGE_BYTES)),
        );
        self.omitted_findings += findings.len() - keep;
    }

    fn publish(self, status: &mut Status, diagnostics: &mut Diagnostics) {
        status.writers = self.rows;
        status.writer_findings = self.findings;
        if self.omitted_rows != 0 || self.omitted_findings != 0 {
            diagnostics.notice(format!(
                "VSS report omitted {} writer status row(s) and {} writer finding(s)",
                self.omitted_rows, self.omitted_findings
            ));
        }
    }
}

fn unresolved_run_sample(entries: &[Entry], current: &str) -> (Vec<String>, usize) {
    use status::limits::{MAX_UNRESOLVED_RUNS, UNRESOLVED_RUN_ID_BYTES};

    let mut unresolved = entries
        .iter()
        .filter(|e| e.is_unresolved() && e.run_id != current);
    let sample = unresolved
        .by_ref()
        .take(MAX_UNRESOLVED_RUNS)
        .map(|e| {
            if e.run_id.len() <= UNRESOLVED_RUN_ID_BYTES {
                e.run_id.clone()
            } else {
                let end = e.run_id.floor_char_boundary(UNRESOLVED_RUN_ID_BYTES - 3);
                format!("{}...", &e.run_id[..end])
            }
        })
        .collect();
    (sample, unresolved.count())
}

fn hex_id(snapshot: &SnapshotFile) -> String {
    snapshot.id.to_hex().as_str().to_string()
}

/// The snapshot run `id` published, from the snapshots that carry its run tag; `Ok(None)`
/// if there are none, `Err` with the reason if they do not settle it.
///
/// The tag alone proves little: restic's `tag`, `rewrite` and `repair snapshots` keep it
/// on snapshots that lost hodd's error counts or some of their content, and any client
/// with the repository key can write it. A run publishes one snapshot, without
/// `original`. So exactly one such claimant must exist, and every rewritten claimant must
/// name another claimant as its predecessor. One that names a missing snapshot may be
/// all that is left of the real one. An id is the hash of a content that includes the
/// predecessor's id, so predecessors cannot form a cycle: if all of them are claimants,
/// every rewritten one descends from the one that is not.
///
/// Claimants on another host count as evidence (`rewrite --new-host` makes them, and so
/// does a changed `host` setting) but are never the run's snapshot.
///
/// A complete listing only describes the present. If the original was forgotten,
/// we can mistake the run for one that never committed or accept a sole matching
/// forgery even for parent selection. Rest-server has no independent record tying
/// a run to the published id. Prefer the journal's id whenever we have it.
fn published_snapshot<'a>(
    listing: &'a SnapshotListing,
    host: &str,
    id: &str,
) -> Result<Option<&'a SnapshotFile>, &'static str> {
    if !listing.is_complete() {
        return Err("the snapshot listing is incomplete");
    }
    let tag = run_tag(id);
    let claimants: Vec<&SnapshotFile> = listing
        .snapshots
        .iter()
        .filter(|s| s.tags.contains(&tag))
        .collect();
    if claimants.is_empty() {
        return Ok(None);
    }
    let mut untouched = claimants.iter().filter(|s| s.original.is_none());
    let Some(found) = untouched.next() else {
        return Err("only rewritten copies of its snapshot are left");
    };
    if untouched.next().is_some() {
        return Err("several snapshots carry its run tag");
    }
    let unexplained = claimants
        .iter()
        .filter_map(|s| s.original)
        .any(|original| claimants.iter().all(|s| s.id != original));
    if unexplained {
        return Err("a rewritten snapshot with its run tag names a missing original");
    }
    if found.hostname != host {
        return Err("the snapshot with its run tag is from another host");
    }
    Ok(Some(found))
}

/// What `listing` shows about the unresolved run `open`, or `Err` with the reason if it does
/// not settle it.
///
/// A run that recorded its snapshot's id is looked up by that id alone: neither its tag nor
/// its host has to say whose it is, and other files may be unreadable. If the snapshot is
/// gone, the run still committed. It then stays without a quality, since copies that restic
/// rewrote cannot show one, and is closed by `snapshot_missing`.
fn reconciled_entry(
    listing: &SnapshotListing,
    host: &str,
    open: &Entry,
) -> Result<Entry, &'static str> {
    let committed = open.state == State::Committed;
    let found = match open.snapshot_id.as_deref().filter(|_| committed) {
        Some(id) => {
            let found = listing.snapshots.iter().find(|s| hex_id(s) == id);
            if found.is_none() && !listing.is_complete() {
                return Err("the snapshot listing is incomplete");
            }
            found
        }
        None => published_snapshot(listing, host, &open.run_id)?,
    };
    let mut e = match found {
        Some(s) => {
            // Freshness uses the snapshot time even if we discover it much later.
            let mut e = Entry::at(&open.run_id, State::Committed, s.time.timestamp());
            e.snapshot_id = Some(hex_id(s));
            // Without proof that the backup is complete it does not count as one. Under a lock
            // that may have been lost, its data can have been pruned, which it cannot show.
            e.quality = Some(match Evidence::of(s) {
                Evidence::Complete if !open.unproven => Quality::Complete,
                Evidence::Complete | Evidence::Partial | Evidence::Unknown => Quality::Partial,
            });
            e
        }
        None if committed => Entry {
            snapshot_missing: true,
            ..open.clone()
        },
        None => Entry::new(&open.run_id, State::Not),
    };
    e.reconciled = true;
    e.unproven = open.unproven;
    Ok(e)
}

/// Selects the newest snapshot that the journal records, by exact id, as the result of a
/// committed-complete run, with the same host and recorded paths. The archiver reuses a
/// parent's content references where the metadata matches (inode zero matches any), so a
/// parent from another producer could carry wrong content into the backup. The run tag is
/// no provenance: copies and forgeries carry it too. A rewritten snapshot is refused even
/// if recorded, since no run publishes one. Changing the recorded spelling of a root
/// starts a new lineage. Of two with the same time the one with the larger id is taken, as
/// in retention.
fn select_parent(
    entries: &[Entry],
    snaps: &[SnapshotFile],
    host: &str,
    paths: &BTreeSet<String>,
) -> Option<String> {
    let good: BTreeSet<&str> = entries
        .iter()
        .filter(|e| e.is_good())
        .filter_map(|e| e.snapshot_id.as_deref())
        .collect();
    snaps
        .iter()
        .filter(|s| s.original.is_none() && s.hostname == host)
        .filter(|s| good.contains(s.id.to_hex().as_str()))
        .filter(|s| s.paths.iter().eq(paths))
        .max_by_key(|s| (s.time.timestamp(), s.id))
        .map(hex_id)
}

impl Run<'_> {
    fn soft_deadline(&self) -> Instant {
        self.deadline - self.cfg.cleanup_budget
    }

    /// `max-runtime`, as a bound on a wait.
    fn run_bound(&self) -> Deadline {
        Deadline::at(self.deadline, Cutoff::Run)
    }

    /// The soft deadline, as a bound on a wait.
    fn soft_bound(&self) -> Deadline {
        Deadline::at(self.soft_deadline(), Cutoff::Soft)
    }

    /// The worker's reap: [`REAP_TIMEOUT`], never past `max-runtime`.
    fn worker_reap(&self) -> Reap {
        Reap {
            bound: REAP_TIMEOUT,
            ceiling: self.run_bound(),
        }
    }

    fn deadline_before(&mut self, step: &str) -> Exit {
        self.diagnostics.error(format!(
            "worker deadline expired before {step} ({}s max-runtime with {}s reserved for cleanup)",
            self.cfg.max_runtime.as_secs(),
            self.cfg.cleanup_budget.as_secs()
        ));
        Exit::Timeout
    }

    /// Between the repository steps before the worker: exit 130 on Ctrl-C, exit 20 when the soft
    /// deadline passed or a request gave up for it. `error` (if any) is kept as a warning.
    fn preflight_stopped(
        &mut self,
        budget: &crate::rest::Budget,
        step: &str,
        error: &str,
    ) -> Option<Exit> {
        let interrupted = interrupt::requested();
        if !interrupted && !budget.exhausted() && Instant::now() < self.soft_deadline() {
            return None;
        }
        if !error.is_empty() {
            self.diagnostics.warn(format!("{step}: {error}"));
        }
        Some(if interrupted {
            self.interrupted()
        } else {
            self.deadline_before(step)
        })
    }

    fn absorb(&mut self, preflight: &Preflight) {
        self.diagnostics.absorb(
            &mut preflight
                .warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// Runs one step before the worker through [`step::wait_for`]. `Err` is the run's exit:
    /// the step was not started, given up, or lost. Otherwise the caller takes over the
    /// warnings the step collected.
    fn step<T: Send + 'static>(
        &mut self,
        preflight: &Preflight,
        name: &str,
        step: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Exit> {
        step::wait_for(self.soft_bound(), step).map_err(|lost| {
            if lost.running {
                preflight.budget.abandon();
                *self.step_lost = true;
                self.diagnostics
                    .warn(format!("{name}: still running, not waited for"));
            }
            self.absorb(preflight);
            match lost.why {
                step::Why::Interrupt => self.interrupted(),
                // As everywhere, an interrupt seen by now goes before the deadline.
                step::Why::Cutoff(_) if interrupt::requested() => self.interrupted(),
                step::Why::Cutoff(_) => self.deadline_before(name),
                step::Why::Failed(err) => {
                    self.diagnostics.error(format!("{name}: {err}"));
                    Exit::Fatal
                }
            }
        })
    }

    fn main(&mut self) -> Exit {
        let cfg = self.cfg;
        // The waits before the worker end at the soft deadline or on an interrupt.
        let preflight = Preflight::new(self.soft_deadline());
        // The same root validation `check-config` and `vss-test` run: canonical spelling,
        // then the aliases the lexical check at config time could not see. Incomplete
        // identity checks stay visible as warnings even if no overlap could be proven. They
        // come once every root was looked at, so a check still blocked on one has none to lose.
        let configured = cfg.roots.clone();
        let checked = self.step(&preflight, "the check of the backup paths", move || {
            let mut warnings = Vec::new();
            let roots = ValidatedRoots::new(&configured, |warning| warnings.push(warning));
            (roots, warnings)
        });
        let roots = match checked {
            Ok((roots, warnings)) => {
                for warning in warnings {
                    self.diagnostics.warn(warning);
                }
                roots
            }
            Err(exit) => return exit,
        };
        let roots = match roots {
            Ok(roots) => roots,
            Err(e) => {
                self.diagnostics.error(e.to_string());
                return Exit::Fatal;
            }
        };
        let roots = &roots;
        let repository = cfg.repository.clone();
        let unlocked = self.step(&preflight, "the read of the password files", move || {
            repository.unlock()
        });
        // The one target of the run: the probe, the open and the worker's job all use it.
        let crate::config::Unlocked { target, password } = match unlocked {
            Ok(Ok(unlocked)) => unlocked,
            Ok(Err(e)) => {
                self.diagnostics.error(format!("{e:#}"));
                return Exit::Fatal;
            }
            Err(exit) => return exit,
        };
        const PROBE: &str = "the repository probe";
        let probed = {
            let (target, sink, budget) =
                (target.clone(), preflight.sink(), preflight.budget.clone());
            self.step(&preflight, PROBE, move || {
                target.probe(Some(&sink), Some(&budget))
            })
        };
        self.absorb(&preflight);
        match probed {
            Ok(Ok(())) => {}
            Ok(Err((code, msg))) => {
                if let Some(exit) = self.preflight_stopped(&preflight.budget, PROBE, &msg) {
                    return exit;
                }
                self.diagnostics.error(msg);
                return code;
            }
            Err(exit) => return exit,
        }

        // This is the run's only password open: the worker opens with the master key it
        // recovers, so every key derivation of the run happens here (one per candidate key
        // file the search tries) and passed-over keys are reported once.
        const OPEN: &str = "the repository open";
        let opened = {
            let (target, sink, budget) =
                (target.clone(), preflight.sink(), preflight.budget.clone());
            let cache = self.state.cache();
            self.step(&preflight, OPEN, move || {
                crate::repo::open(
                    &target,
                    &hodd_repo::Credentials::password(&*password),
                    Some(cache),
                    sink,
                    Some(budget),
                )
            })
        };
        let repo = match opened {
            Ok(Ok(repo)) => repo,
            Ok(Err((code, msg))) => {
                self.absorb(&preflight);
                if let Some(exit) = self.preflight_stopped(&preflight.budget, OPEN, &msg) {
                    return exit;
                }
                self.diagnostics.error(msg);
                return code;
            }
            Err(exit) => return exit,
        };
        // Taken before anything else can fail, and before the open's retries can fill the cap.
        if let Some(warning) = crate::repo::passed_over_keys_warning(&repo) {
            self.diagnostics.warn(warning);
        }
        self.absorb(&preflight);
        // Before the listing: nothing of another repository is read as this one's. A refusal
        // is decided already; a pending deadline must not hide its ids.
        let id = repo.config().id.to_hex();
        if let Some(refusal) = self.binding_refusal(id.as_str()) {
            self.diagnostics.error(refusal);
            return Exit::Fatal;
        }
        // The rewrite or sync of the journal cannot be given up, so it is not begun late.
        if let Some(exit) = self.preflight_stopped(&preflight.budget, "the journal binding", "") {
            return exit;
        }
        if let Err(err) = self.settle_binding(id.as_str()) {
            self.diagnostics.error(err);
            return Exit::Fatal;
        }
        // Taken before the listing, so a failed listing still runs without a parent.
        let master_key = repo.master_key();
        // Before the listing: the parent and the index the worker loads must not be pruned
        // while this run builds on them. A dry run stores nothing that could.
        if !self.args.dry_run
            && let Err(exit) = self.lock_repository(&preflight, &repo, &target)
        {
            return exit;
        }
        // Reuse the reconciliation listing for parent selection.
        const LISTING: &str = "the snapshot listing";
        let listed = match self.step(&preflight, LISTING, move || repo.get_all_snapshots()) {
            Ok(listed) => listed,
            Err(exit) => return exit,
        };
        self.absorb(&preflight);
        // Checked before the outcome: a listing cut short by the budget is not evidence.
        let cut = match &listed {
            Err(e) => e.display_log(),
            Ok(_) => String::new(),
        };
        if let Some(exit) = self.preflight_stopped(&preflight.budget, LISTING, &cut) {
            return exit;
        }
        let snaps = match listed {
            Ok(s) => {
                for (id, e) in &s.unreadable {
                    self.diagnostics.warn(format!(
                        "snapshot file {} is unreadable, left out of the listing: {}",
                        id.to_hex().as_str(),
                        e.display_log()
                    ));
                }
                if s.omitted_unreadable != 0 {
                    self.diagnostics.warn(format!(
                        "{} additional snapshot file(s) unreadable",
                        s.omitted_unreadable
                    ));
                }
                Some(s)
            }
            Err(e) => {
                self.diagnostics
                    .warn(format!("listing snapshots failed: {}", e.display_log()));
                None
            }
        };
        let mut all_listed: Option<BTreeSet<String>> = None;
        if let Some(snaps) = &snaps {
            self.reconcile(snaps);
            if snaps.is_complete() {
                let listed = snaps.snapshots.iter().map(hex_id).collect();
                self.check_presence(&listed);
                all_listed = Some(listed);
            }
        }
        // A closing console can cut every run short after the commit. Finish
        // deferred closures before starting another backup, in journal order.
        if !self.undecided.is_empty()
            && let Some((index, snapshot)) =
                journal::last_commit(&self.entries, all_listed.as_ref())
        {
            self.close_undecided(index, &snapshot);
        }
        let parent = snaps
            .as_ref()
            .zip(self.host.as_deref())
            .and_then(|(s, host)| {
                select_parent(
                    &self.entries,
                    &s.snapshots,
                    host,
                    &Self::root_strings(roots),
                )
            });
        match &parent {
            Some(p) => log::info!("parent snapshot {p}"),
            None => log::info!("no hodd parent: reading all files"),
        }
        if let Err(err) = self.compact_journal(all_listed.as_ref()) {
            self.diagnostics.error(err);
            return Exit::Fatal;
        }

        if interrupt::requested() {
            return self.interrupted();
        }
        let excludes = match self.excludes() {
            Ok(excludes) => excludes,
            Err(exit) => return exit,
        };

        // Before-snapshot hooks must publish their artifacts before creating VSS.
        // Keep HODD_RESULT set to an empty string for before-snapshot hook scripts.
        let hooks = self.run_hooks(HookWhen::BeforeSnapshot, "", Some(roots));
        if interrupt::requested() {
            return self.interrupted();
        }
        match hooks {
            Hooks::Done => {}
            Hooks::Abort => return Exit::HookAbort,
            Hooks::Deadline(name) => {
                self.diagnostics.error(format!(
                    "worker deadline expired during before-snapshot hook {name} ({}s max-runtime with {}s reserved for cleanup)",
                    self.cfg.max_runtime.as_secs(),
                    self.cfg.cleanup_budget.as_secs()
                ));
                return Exit::Timeout;
            }
        }

        let resolver = match self.start_vss(roots) {
            Ok(r) => r,
            Err(exit) => return exit,
        };
        if interrupt::requested() {
            return self.interrupted();
        }

        let mut tags = vec![HODD_TAG.to_string(), run_tag(&self.run_id)];
        if self.manifest_failed {
            tags.push(MANIFEST_FAILURE_TAG.to_string());
        }
        if !self.artifacts.is_empty() {
            tags.push(ARTIFACT_CHECKS_TAG.to_string());
        }
        // Config validation refuses reserved tags through `protocol::tags::is_reserved`;
        // this filter only keeps `hodd` from being listed twice.
        tags.extend(cfg.tags.iter().filter(|t| *t != HODD_TAG).cloned());
        // `backup_inner` finishes the run before `main` when the host lookup failed.
        let Some(host) = self.host.clone() else {
            self.diagnostics
                .error("the snapshot host is unknown".to_string());
            return Exit::Fatal;
        };
        let job = Job {
            verbosity: self.args.verbosity,
            run_id: self.run_id.clone(),
            repository: target,
            // `settle_binding` passed, so the journal names exactly this one.
            repository_id: self.repositories.concat(),
            master_key: {
                let mut bytes = zeroize::Zeroizing::new([0; hodd_repo::MASTER_KEY_LEN]);
                master_key.copy_bytes_to(&mut bytes);
                drop(master_key);
                protocol::MasterKey::new(bytes)
            },
            cache_dir: self.state.cache(),
            roots: roots.roots().clone(),
            resolver,
            excludes,
            host,
            tags,
            parent,
            artifacts: self.artifacts.clone(),
            dry_run: self.args.dry_run,
        };
        if interrupt::requested() {
            return self.interrupted();
        }
        self.run_worker(job)
    }

    /// Takes the run's lock in the repository. `Err` is the run's exit.
    ///
    /// The journal says so before anything else is done: a run that ends without a word from
    /// here on may have lost the lock.
    fn lock_repository(
        &mut self,
        preflight: &Preflight,
        repo: &Repository<OpenStatus>,
        target: &RepoTarget,
    ) -> Result<(), Exit> {
        const LOCK: &str = "the repository lock";
        let keeper = Keeper::start(Pace::default()).map_err(|err| {
            self.diagnostics.error(format!("{LOCK}: {err}"));
            Exit::Fatal
        })?;
        // The machine's own name, whatever `host` says: restic on a machine of the same name
        // looks for the process.
        let hostname = crate::platform::machine_host_name()
            .map(|name| name.trim().to_owned())
            .unwrap_or_default();
        // The step itself hands the lock over. If the run gives the step up, the release at its
        // end still finds the lock, or removes it as soon as it arrives.
        let keep = keeper.keep();
        self.lock = Some(keeper);
        let taken = {
            let (repo, target) = (repo.clone(), target.clone());
            // Of its own: the lock is refreshed and released past the soft deadline.
            let budget = Budget::new(self.deadline);
            let owner = LockOwner {
                hostname: hostname.clone(),
                username: run_tag(&self.run_id),
                pid: std::process::id(),
            };
            self.step(preflight, LOCK, move || {
                let be = target
                    .lock_backend(budget)
                    .map_err(|err| (Exit::Fatal, format!("{LOCK}: {err:#}")))?;
                let (lock, others) =
                    repo.lock(be, owner, LockWaits::default())
                        .map_err(|err| match err {
                            LockError::Exclusive(..) => {
                                (Exit::RepositoryLocked, repo_lock::describe(&err))
                            }
                            LockError::Lost | LockError::Failed(_) => (
                                Exit::Fatal,
                                format!("{LOCK}: {}", repo_lock::describe(&err)),
                            ),
                        })?;
                keep(lock);
                Ok(others)
            })
        };
        let others = match taken {
            Ok(Ok(taken)) => taken,
            Ok(Err((exit, message))) => {
                self.lock = None;
                self.absorb(preflight);
                if exit != Exit::RepositoryLocked
                    && let Some(exit) = self.preflight_stopped(&preflight.budget, LOCK, &message)
                {
                    return Err(exit);
                }
                self.diagnostics.error(message);
                return Err(exit);
            }
            Err(exit) => return Err(exit),
        };
        self.absorb(preflight);
        log::info!("repository locked");
        self.lock_unproven = true;
        self.report_abandoned_locks(&hostname, &others);
        let locked = Entry {
            unproven: true,
            ..Entry::new(&self.run_id, State::Started)
        };
        self.journal.append(&locked).map_err(|err| {
            self.journal_intact = false;
            self.diagnostics
                .error(format!("recording the repository lock: {err:#}"));
            Exit::Fatal
        })
    }

    /// Warns about locks of this machine that nobody has refreshed for long: they block
    /// maintenance until someone removes them.
    ///
    /// They are not removed here. This run knows neither that their holder cannot go on, which
    /// may be the original of a copied machine, nor that its last requests are over.
    fn report_abandoned_locks(&mut self, hostname: &str, others: &[(LockId, LockFile)]) {
        for (id, lock) in others.iter().filter(|(_, lock)| lock.hostname == hostname) {
            let age = self.started.duration_since(lock.time.timestamp());
            if age.unsigned_abs() > repo_lock::STALE {
                self.diagnostics.warn(format!(
                    "the repository still has a lock of {lock}, which seems to have ended without removing it. Restic refuses to check or prune until it is removed; see \"Restic reports a repository lock\" in the maintenance guide. Lock {}",
                    id.to_hex().as_str()
                ));
            }
        }
    }

    /// A wait for the repository lock. It takes half of what is left of `max-runtime` at most,
    /// so that a server that is gone leaves time to release the VSS snapshot set.
    fn lock_wait(&self) -> Deadline {
        let now = Instant::now();
        let half = self.deadline.saturating_duration_since(now) / 2;
        Deadline::after(now, LOCK_TIMEOUT.min(half))
    }

    /// Asks, after the worker's last write, whether the repository was locked all along.
    fn confirm_lock(&mut self) {
        let Some(keeper) = &self.lock else {
            return;
        };
        let by = self.lock_wait();
        let Err(why) = keeper.confirm(by) else {
            self.lock_unproven = false;
            return;
        };
        let snapshot = if self.commit == Commit::Committed {
            "the snapshot may lack data and does not count as complete"
        } else {
            "a snapshot of this run would not count as complete"
        };
        self.diagnostics.error(format!(
            "the repository may not have been locked during the whole backup: {why}. If restic pruned it meanwhile, {snapshot}, and the index can name data that is gone. Check the repository before the next maintenance"
        ));
    }

    /// Has the repository lock removed, unless the worker may still write. Only a closing
    /// console does not wait for it: the status comes first then.
    fn release_lock(&mut self) {
        let Some(keeper) = self.lock.take() else {
            return;
        };
        if matches!(self.worker, Worker::Unconfirmed) {
            self.cleanup = self.cleanup.max(Cleanup::Warnings);
            self.diagnostics.warn(
                "the repository lock is left in place, since the worker may still write. Restic refuses to check or prune until it is removed".into(),
            );
            return;
        }
        keeper.release();
        if interrupt::close_deadline().is_some() {
            self.lock = Some(keeper);
            return;
        }
        let by = self.lock_wait();
        let problems = keeper.released(by).unwrap_or_else(|| {
            *self.step_lost = true;
            vec!["removing it is not over and was not waited for".into()]
        });
        for problem in &problems {
            self.cleanup = self.cleanup.max(Cleanup::Warnings);
            self.diagnostics.warn(format!(
                "the repository lock may be left behind, and restic then refuses to check or prune until it is removed: {problem}"
            ));
        }
    }

    fn interrupted(&mut self) -> Exit {
        self.diagnostics.error("interrupted".into());
        Exit::Interrupted
    }

    /// The job's exclude rules: the config's, plus (with the `windows-system` preset, on
    /// Windows) the host's `FilesNotToBackup` entries. Unusable registry entries and
    /// unavailable host anchors are skipped with one warning each. The full job rules are
    /// validated here, before handoff; a failure stops the run.
    fn excludes(&mut self) -> Result<ValidatedExcludes, Exit> {
        let mut rules = self.cfg.excludes.rules().clone();
        rules.host_paths =
            crate::platform::exclude_host_paths(|warning| self.diagnostics.warn(warning));
        let mut warnings = Vec::new();
        if rules
            .presets
            .iter()
            .any(|p| p == hodd_source::WINDOWS_SYSTEM_PRESET)
        {
            warnings = self.add_files_not_to_backup(&mut rules);
        }
        let (excludes, host_warnings) = ValidatedExcludes::for_host(rules).map_err(|e| {
            self.diagnostics.error(format!("job exclusions: {e}"));
            Exit::Fatal
        })?;
        for warning in host_warnings {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        // Off Windows there are no host directories, so rejected anchors are expected.
        if cfg!(windows) {
            for warning in warnings {
                self.diagnostics.warn(warning);
            }
        }
        Ok(excludes)
    }

    /// Appends the host's `FilesNotToBackup` globs to `rules` and returns the skipped
    /// entries. Globs that do not compile are dropped later by `ValidatedExcludes::for_host`.
    fn add_files_not_to_backup(&mut self, rules: &mut hodd_source::ExcludeRules) -> Vec<String> {
        use hodd_source::excludes::FILES_NOT_TO_BACKUP;
        let values = match crate::platform::files_not_to_backup(|warning| {
            self.diagnostics.warn(warning);
        }) {
            Ok(v) => v,
            Err(e) => return vec![format!("reading {FILES_NOT_TO_BACKUP} failed: {e}")],
        };
        // Machine variables come from the host's records, not this process's environment.
        let machine = crate::platform::machine_folders(rules.host_paths.system_root.as_deref());
        let (globs, skipped) = hodd_source::fntb::to_globs(&values, &rules.host_paths, &machine);
        rules.system_globs.extend(globs);
        skipped
    }

    /// Creates VSS if enabled. `Ok(resolver)` for the worker; `Err(exit)` when `required` cannot be met.
    fn start_vss(&mut self, roots: &ValidatedRoots) -> Result<ResolverSpec, Exit> {
        let cfg = self.cfg;
        let mode = if self.args.no_vss {
            VssMode::Off
        } else {
            cfg.vss
        };
        let provider = vss::system(&self.args.vss_seams);
        let writers = vss::writer_policy(&cfg.vss_writers);
        let deadline = self.soft_bound();
        if deadline.remaining(Instant::now()).is_err() {
            return Err(self.deadline_before("VSS"));
        }
        let opts = vss::Options { writers, deadline };
        match vss::start(mode, &*provider, roots, &opts) {
            Start::Off => {
                self.vss = Vss::Off;
                Ok(ResolverSpec::Live)
            }
            // The run's own bounds cut the create, whatever the VSS mode.
            Start::Fallback(f) | Start::Failed(f) if let vss::Failure::Cut { cutoff, .. } = f => {
                self.vss_failure_details(&f);
                Err(match cutoff {
                    Cutoff::Close => self.interrupted(),
                    _ => self.deadline_before("the end of the VSS create"),
                })
            }
            Start::Fallback(f) => {
                self.vss = Vss::Fallback;
                self.diagnostics
                    .warn(format!("VSS snapshot set failed, reading live files: {f}"));
                self.vss_failure_details(&f);
                Ok(ResolverSpec::Live)
            }
            Start::Failed(f) => {
                self.vss_release = Some(VssRelease::Failed);
                self.diagnostics
                    .error(format!("VSS snapshot set failed: {f}"));
                self.vss_failure_details(&f);
                Err(Exit::VssFailed)
            }
            Start::Shadow(set) => {
                let c = set.created();
                self.vss = Vss::Used;
                self.writers.record(&c.writers);
                let label = c.label();
                self.accept_findings(&label, &c.findings);
                for warning in c.details() {
                    self.diagnostics.warn(format!("{label}: {warning}"));
                }
                let resolver = set.resolver();
                self.vss_set = Some(set);
                Ok(resolver)
            }
        }
    }

    /// Records findings that change nothing about the run. They are not `warnings`: a writer
    /// that is always unhealthy brings one with every run.
    fn accept_findings(&mut self, label: &str, findings: &[WriterFinding]) {
        for finding in findings {
            log::warn!("{label}: {finding}");
        }
        self.writers.findings(findings);
    }

    /// Records what a failed create reported besides its cause.
    fn vss_failure_details(&mut self, failure: &vss::Failure) {
        self.writers.findings(failure.findings());
        for detail in failure.details() {
            self.diagnostics.warn(format!("VSS create: {detail}"));
        }
    }

    /// Calls `complete()` if the worker reported a committed snapshot, else `abort()`,
    /// waiting at most `vss-cleanup-timeout` and never past `max-runtime`. Release requires
    /// proof that any worker that could read the set has exited. `completed` is recorded
    /// only when BackupComplete was confirmed delivered: a completion that could not
    /// deliver it (an expired deadline, a failed or ambiguous notification) is
    /// `complete-unconfirmed`, since the writers may have been told the backup aborted.
    fn release_vss(&mut self) {
        let Some(set) = self.vss_set.take() else {
            return;
        };
        let label = set.created().label();
        let committed = match release_action(
            matches!(self.worker, Worker::Unconfirmed),
            interrupt::close_deadline(),
            Instant::now(),
            self.commit,
        ) {
            ReleaseAction::Leave(why) => {
                // Keep the shadow alive until process exit: a worker that may still be
                // reading must not have it deleted under it (abort and drop both tear the
                // set down), and a closing console leaves no time to wait for either. On
                // Windows, closing the worker job handle requests termination, and process
                // exit releases the auto-release snapshot set.
                set.leave();
                self.vss_release = Some(VssRelease::Left);
                self.diagnostics.warn(format!(
                    "{label} not released: {}",
                    match why {
                        LeaveReason::WorkerUnconfirmed => "the worker did not exit",
                        LeaveReason::ConsoleClosing => "the console is closing",
                    }
                ));
                return;
            }
            ReleaseAction::Complete => true,
            ReleaseAction::Abort => false,
        };
        // Never past max-runtime: the task's margin beyond it is outer slack. The
        // configured timeout comes first, so it names a wait both bounds end at once.
        let wait =
            Deadline::after(Instant::now(), self.cfg.vss_cleanup_timeout).min(self.run_bound());
        let finish = if committed {
            // Bounded: the run bound is.
            Finish::Complete {
                by: wait.instant().unwrap_or(self.deadline),
            }
        } else {
            Finish::Abort
        };
        match vss::release(set, finish, wait) {
            Release::Finished(f) => {
                self.vss_release = Some(match &f {
                    Finished::Completed(c) if c.notify.is_ok() => VssRelease::Completed,
                    Finished::Completed(_) => VssRelease::CompleteUnconfirmed,
                    Finished::Aborted(_) => VssRelease::Aborted,
                    // Nobody can say that either call was made.
                    Finished::Lost(_) => VssRelease::Unfinished,
                });
                self.cleanup = self.cleanup.max(match &f {
                    Finished::Lost(_) => Cleanup::VssUnfinished,
                    _ if f.ok() => Cleanup::Ok,
                    _ => Cleanup::Warnings,
                });
                self.writers.record(f.writers());
                self.accept_findings(&label, &f.findings());
                // Also for a release that is ok: the writers' status may be unknown.
                for message in f.messages() {
                    self.diagnostics.warn(format!("{label}: {message}"));
                }
            }
            Release::Unfinished { completing, cutoff } => {
                self.vss_release = Some(VssRelease::Unfinished);
                self.cleanup = self.cleanup.max(Cleanup::VssUnfinished);
                self.diagnostics.warn(format!(
                    "{label}: {} did not return within {}; process exit releases the set",
                    if completing { "complete" } else { "abort" },
                    vss::release_bound(cutoff, self.cfg.vss_cleanup_timeout),
                ));
            }
        }
    }

    /// Why the state directory cannot serve repository `id`, if it cannot. It serves the one
    /// its journal is bound to, and an unbound journal any. Fails closed: a
    /// journal that could not be read, or that skipped a line and carries no binding,
    /// may have lost another repository's binding, so it serves none.
    fn binding_refusal(&self, id: &str) -> Option<String> {
        let journal = self.journal.path().display();
        match self.repositories.as_slice() {
            [bound] if bound == id => None,
            [bound] => Some(format!(
                "journal {journal} belongs to repository {bound}, but the configured repository is {id}; give this repository its own state directory, or clear this one if the repository was deliberately re-created"
            )),
            [] if !self.history_clean => Some(format!(
                "journal {journal} could not be read in full and names no repository, so it may belong to another one; repair or clear it before backing up to repository {id}"
            )),
            [] => None,
            many => Some(format!(
                "journal {journal} names several repositories ({}); its history cannot be attributed, clear it",
                many.join(", ")
            )),
        }
    }

    /// Binds an unbound journal to repository `id`, or confirms the binding it has, once
    /// [`Self::binding_refusal`] found nothing against it.
    ///
    /// Not a [`step`], although an interrupt or a console close then waits for the disk of the
    /// state directory: a rewrite left behind on a thread could replace the journal after this
    /// run appended its outcome, and lose it.
    fn settle_binding(&mut self, id: &str) -> Result<(), String> {
        if self.repositories.is_empty() {
            self.journal.bind(id).map_err(|err| {
                self.journal_intact = false;
                format!("binding the journal to repository {id}: {err:#}")
            })?;
            log::info!("state directory bound to repository {id}");
            self.repositories.push(id.to_string());
            return Ok(());
        }
        // A previous rewrite may be visible without being durable; confirm it before
        // anything relies on it.
        self.journal.confirm_binding().map_err(|err| {
            self.journal_intact = false;
            format!("confirming the journal's binding to repository {id}: {err:#}")
        })
    }

    /// Every unresolved run ([`Entry::is_unresolved`]) is looked up, by the snapshot id it
    /// recorded or else by its run tag (see [`published_snapshot`]). A run whose snapshot
    /// cannot be told for certain stays
    /// unresolved, and a later run tries again. A run no snapshot claims is recorded as
    /// `not` with `reconciled` set, which says what this listing held and no more. An upload
    /// can still finish after it, so later listings look such a run up again (see
    /// [`journal::rechecked_runs`]) and it stays `not` until one settles it as committed.
    /// A run left unresolved is closed once a newer commit is known (see
    /// [`Self::close_undecided`]), and looked up again the same way. If
    /// the snapshot was forgotten, or lost its run tag, before the lookup, nothing in the
    /// repository shows that the run committed. `record_outcome` keeps that rare by
    /// recording an outcome as soon as the snapshot set is released. A match supplies
    /// the snapshot timestamp and what [`Evidence`] finds in it. The run's artifacts are
    /// not read back again: the summary says whether they are in the snapshot.
    fn reconcile(&mut self, listing: &SnapshotListing) {
        let Some(host) = self.host.as_deref() else {
            log::info!("open runs left unresolved: the backup host name is unknown");
            return;
        };
        let rechecked = journal::rechecked_runs(&self.entries);
        let open: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.is_unresolved() || rechecked.contains(e.run_id.as_str()))
            .filter(|(_, e)| e.run_id != self.run_id)
            .map(|(index, _)| index)
            .collect();
        for index in open {
            let run = &self.entries[index];
            let id = &run.run_id;
            let e = match reconciled_entry(listing, host, run) {
                // Still absent, as recorded.
                Ok(e) if e.state == State::Not && run.state == State::Not => continue,
                Ok(e) => e,
                Err(reason) => {
                    if run.is_unresolved() {
                        log::info!("run {id} left unresolved: {reason}");
                        self.undecided.push((index, reason));
                    }
                    continue;
                }
            };
            if let Err(err) = self.journal.append(&e) {
                self.journal_intact = false;
                self.diagnostics
                    .warn(format!("recording reconciliation for run {id}: {err:#}"));
                continue;
            }
            log::info!(
                "run {id} reconciled as {}, quality {}",
                e.state,
                Quality::label(e.quality)
            );
            self.entries[index] = e;
        }
    }

    /// Compacts the journal if it has grown enough ([`Journal::compact`]). `listed` holds the
    /// repository's snapshots if the listing was complete.
    ///
    /// A run that ends before its listing does not get here. It adds a line or two, and a
    /// later run drops them, once a listing has settled those that need one.
    ///
    /// A failure is a warning if the journal is then confirmed durable all the same, and
    /// otherwise ends the run, as it would have in [`Self::settle_binding`].
    fn compact_journal(&mut self, listed: Option<&BTreeSet<String>>) -> Result<(), String> {
        if !self.journal_intact || interrupt::requested() {
            return Ok(());
        }
        let Err(err) = self.journal.compact(listed, &self.run_id) else {
            return Ok(());
        };
        self.diagnostics.notice(format!(
            "compacting the journal failed; check the disk of the state directory: {err:#}"
        ));
        self.journal.confirm_binding().map_err(|err| {
            self.journal_intact = false;
            format!("confirming the journal after a failed compaction: {err:#}")
        })
    }

    /// Close only runs before the newer commit. A run after it may still be
    /// the last backup there is. The first journal failure or a closing console
    /// leaves the rest for another listing.
    fn close_undecided(&mut self, before: usize, newer: &str) {
        let count = self.undecided.partition_point(|(index, _)| *index < before);
        for (index, reason) in self.undecided.drain(..count) {
            if !self.journal_intact || interrupt::close_deadline().is_some() {
                return;
            }
            let slot = &mut self.entries[index];
            let id = slot.run_id.clone();
            let closed = slot.closed();
            if let Err(err) = self.journal.append(&closed) {
                self.journal_intact = false;
                self.diagnostics
                    .warn(format!("closing the unresolved run {id}: {err:#}"));
                return;
            }
            *slot = closed;
            self.diagnostics.warn(format!(
                "run {id} ended without a recorded result, and the repository does not show whether it left a complete backup ({reason}). It is no longer listed as unresolved, since snapshot {newer} is newer"
            ));
        }
    }

    /// Records which of the newest complete backups are gone from the repository, so that
    /// `last_success` names one that a complete listing held, also in the status of a later
    /// run that fails before it lists anything. A backup forgotten after the listing is
    /// noticed by the next run that lists. A copy restic rewrote does not stand in for its
    /// original, since it cannot show that the backup was complete.
    fn check_presence(&mut self, listed: &BTreeSet<String>) {
        for e in journal::presence_changes(&self.entries, listed) {
            // After a failure the rest is only kept in memory; `presence_changes` says why.
            if self.journal_intact
                && let Err(err) = self.journal.append(&e)
            {
                self.journal_intact = false;
                self.diagnostics.warn(format!(
                    "recording whether the snapshot of run {} still exists: {err:#}",
                    e.run_id
                ));
            }
            if let Some(slot) = self.entries.iter_mut().find(|x| x.run_id == e.run_id) {
                *slot = e;
            }
        }
        let newest = self.entries.iter().rev().find(|e| e.is_good());
        if let Some(gone) = newest.filter(|e| e.snapshot_missing) {
            let left = match journal::last_success(&self.entries) {
                Some(e) => format!("the newest one left is from {}", e.time),
                None => "none is left".into(),
            };
            self.diagnostics.warn(format!(
                "the last complete backup, snapshot {} from {}, is no longer in the repository; {left}",
                gone.snapshot_id.as_deref().unwrap_or("-"),
                gone.time
            ));
        }
    }

    /// Paths as recorded in `snapshot.paths` (the worker's `ReadSource::roots()` are
    /// these labels, unchanged).
    fn root_strings(roots: &ValidatedRoots) -> BTreeSet<String> {
        roots
            .as_paths()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    /// Runs the hooks of one phase. Before-snapshot hooks are stopped at the soft
    /// deadline and reaped by `max-runtime`; after hooks are stopped at `max-runtime` and
    /// reaped within the hook reap bound alone (outer slack, see
    /// [`task_time_limit_minutes`]).
    /// `roots` bound manifest artifacts: the run's validated roots for before-snapshot,
    /// `None` for the after phases (see [`hooks::run`]).
    fn run_hooks(&mut self, when: HookWhen, result: &str, roots: Option<&ValidatedRoots>) -> Hooks {
        let cfg = self.cfg;
        let run_dir = self.state.run(&self.run_id);
        let mut artifact_budget = protocol::ARTIFACT_BUDGET;
        for h in cfg.hooks.iter().filter(|h| h.when == when) {
            // An interrupt (a console close is one too) starts no further before-snapshot
            // or after-success hook. One that arrives after the backup's ending is settled
            // skips those still to come but leaves the exit as it is. Always-after hooks
            // run regardless, within the bounds below cut by any console close.
            // Both skip paths require a latched interrupt. For before-snapshot hooks,
            // main checks that flag again before starting VSS or the worker, so a
            // skipped manifest cannot reach commit.
            let skipped = |me: &mut Self| {
                let why = if interrupt::close_deadline().is_some() {
                    "the console is closing"
                } else {
                    "interrupted"
                };
                me.diagnostics
                    .warn(format!("hook {} not run: {why}", h.name));
            };
            if hooks::runs_on_interrupt(when) == OnInterrupt::Stop && interrupt::requested() {
                skipped(self);
                continue;
            }
            let limits = match when {
                HookWhen::BeforeSnapshot => hooks::Limits {
                    by: self.soft_bound(),
                    reap_ceiling: self.run_bound(),
                },
                _ => hooks::Limits {
                    by: self.run_bound(),
                    reap_ceiling: Deadline::never(),
                },
            };
            log::info!("hook {} ({})", h.name, when);
            let Some(mut o) = hooks::run(
                h,
                &self.run_id,
                &run_dir,
                result,
                limits,
                roots.map(ValidatedRoots::roots),
                &self.hook_env,
            ) else {
                skipped(self);
                continue;
            };
            *self.step_lost |= o.check_running;
            // Admit the whole manifest or fail the hook under its configured policy.
            match o
                .artifacts
                .iter()
                .try_fold(artifact_budget, |left, artifact| {
                    left.checked_sub(protocol::artifact_charge(artifact))
                }) {
                Some(left) => artifact_budget = left,
                None => {
                    o.artifacts.clear();
                    o.status.ok = false;
                    o.status.error = Some(format!(
                        "manifest exceeds the remaining worker report budget ({artifact_budget} bytes)"
                    ));
                }
            }
            let ok = o.status.ok;
            if let Some(e) = &mut o.status.error {
                // The hook runner does not log failures; the phase and policy choose
                // the severity, and recording logs it.
                let msg = format!("hook {}: {e}", h.name);
                if when == HookWhen::BeforeSnapshot && h.on_failure == OnFailure::Abort {
                    self.diagnostics.error(msg);
                } else {
                    self.diagnostics.warn(msg);
                }
                shorten(e, MESSAGE_BYTES);
            }
            self.artifacts.extend(o.artifacts);
            self.hooks.push(o.status);
            if !ok {
                if when != HookWhen::BeforeSnapshot {
                    self.cleanup = self.cleanup.max(Cleanup::Warnings);
                } else if h.on_failure == OnFailure::Abort {
                    // The run's deadline, not the hook, ended it: that is exit 20.
                    return if o.cut_by_run.is_some() {
                        Hooks::Deadline(h.name.clone())
                    } else {
                        Hooks::Abort
                    };
                } else if h.manifest {
                    // No artifacts reach the worker for a failed required manifest.
                    self.manifest_failed = true;
                }
            }
        }
        Hooks::Done
    }

    fn run_worker(&mut self, job: Job) -> Exit {
        if Instant::now() >= self.soft_deadline() {
            return self.deadline_before("worker start");
        }
        let dry_run = job.dry_run;
        let encoded = protocol::encode_job(&job);
        drop(job);
        let output = match Wake::new() {
            Ok(wake) => Arc::new(wake),
            Err(err) => {
                self.diagnostics
                    .error(format!("creating worker output notification: {err}"));
                return Exit::Fatal;
            }
        };
        let reap = self.worker_reap();
        let binary = self.args.binary;
        let spawn = || {
            let encoded = encoded.map_err(|e| (io::Error::other(e), Worker::NotSpawned))?;
            let exe = std::env::current_exe().map_err(|e| (e, Worker::NotSpawned))?;
            let mut launch = Launch::new(exe.into(), crate::hooks::worker_environment(binary));
            launch.args = vec!["worker".into()];
            launch.stdin = Stdio::Piped;
            launch.stdout = Stdio::Piped;
            launch.stderr = Stdio::Piped;
            let mut child = crate::platform::spawn(launch).map_err(|e| (e, Worker::NotSpawned))?;
            let Some(stdin) = child.take_stdin() else {
                return Err((
                    io::Error::other("worker stdin was not piped"),
                    Worker::from(child.stop(&reap)),
                ));
            };
            let Some(stdout) = child.take_stdout() else {
                return Err((
                    io::Error::other("worker stdout was not piped"),
                    Worker::from(child.stop(&reap)),
                ));
            };
            Ok((child, stdin, stdout, encoded))
        };
        // Fail closed: only evidence moves this on.
        self.worker = Worker::Unconfirmed;
        let start_io = || {
            let (mut child, stdin, stdout, encoded) = spawn()?;
            // Start the stderr relay and stdout reader before sending the job. The
            // worker needs the job to commit, so reader startup can still fail safely.
            let relay = start_relay(child.take_stderr());
            // Bounded: a full queue stops the reader, which stops the worker at its next write.
            let (tx, rx) = mpsc::sync_channel(QUEUE);
            let (finished_tx, finished_rx) = mpsc::channel();
            let (greeting_tx, greeting) = mpsc::channel();
            let (accept_report, accepted) = mpsc::channel();
            let reader_output = Arc::clone(&output);
            let reader = match thread::Builder::new().spawn(move || {
                // The completion sender also drops before the wakeup if the reader panics.
                let wake = NotifyOnDrop(reader_output);
                let finished_tx = finished_tx;
                let mut stdout = BufReader::new(stdout);
                let Some(received) = protocol::read_greeting(&mut stdout) else {
                    _ = finished_tx.send(false);
                    return;
                };
                let sent = greeting_tx.send(received).is_ok();
                wake.0.notify();
                let clean = sent
                    && accepted.recv().is_ok()
                    && read_worker_output(stdout, |msg| {
                        let sent = tx.send(msg).is_ok();
                        wake.0.notify();
                        sent
                    });
                _ = finished_tx.send(clean);
            }) {
                Ok(reader) => reader,
                Err(e) => {
                    let error = io::Error::new(e.kind(), format!("starting output reader: {e}"));
                    return Err((error, Worker::from(child.stop(&reap))));
                }
            };

            Ok((
                child,
                (stdin, encoded, accept_report),
                greeting,
                relay,
                rx,
                finished_rx,
                reader,
            ))
        };
        let (child, job, greeting, relay, rx, finished_rx, reader) = match start_io() {
            Ok(started) => started,
            Err((e, worker)) => {
                self.diagnostics.error(format!("starting worker: {e}"));
                if let Worker::Unconfirmed = worker {
                    self.diagnostics
                        .error("worker exit unconfirmed after a failed start".into());
                }
                self.worker = worker;
                return Exit::Fatal;
            }
        };

        let mut started = false;
        let mut fatal = false;
        // Supervision kills the worker's process group (anything left in it) before it
        // returns, whether the worker exited or was stopped.
        let stop_at = self.soft_bound();
        let (handoff_tx, handoff) = mpsc::channel();
        let mut pending = Some((job, handoff_tx));
        let mut job_withheld = true;
        let lock_lost = self.lock.as_ref().map(|keeper| keeper.watch(&output));
        let lock_lost = || lock_lost.as_ref().is_some_and(|lost| lost());
        let outcome = child.supervise(stop_at, &reap, Some(&output), OnInterrupt::Stop, || {
            // Before the job is handed over, too: the hooks may have run for hours.
            if lock_lost() {
                return Err(io::Error::other(LOCK_LOST));
            }
            if let Some(((stdin, encoded, accept_report), tx)) =
                take_worker_job(&mut pending, &greeting, crate::worker::greeting(), stop_at)?
            {
                let wake = Arc::clone(&output);
                // Killing the worker releases a blocked write. Only this sender owns
                // stdin and the job bytes, so the supervisor never blocks on either.
                thread::Builder::new()
                    .spawn(move || {
                        let result = protocol::write_job(stdin, encoded);
                        _ = tx.send(result);
                        wake.notify();
                    })
                    .map_err(|e| io::Error::new(e.kind(), format!("starting job writer: {e}")))?;
                job_withheld = false;
                _ = accept_report.send(());
            }
            self.drain(&rx, &mut started, &mut fatal);
            if let Ok(Err(err)) = handoff.try_recv() {
                return Err(io::Error::new(
                    err.kind(),
                    format!("sending worker job: {err}"),
                ));
            }
            Ok(())
        });
        // Release the withheld job and tell the reader to discard any unaccepted report.
        drop(pending);
        let mut exit_status = None;
        let mut stop = None;
        let mut start_error = None;
        let mut never_started = false;
        let gone = match outcome {
            ChildOutcome::Exited(status, gone) => {
                exit_status = Some(status);
                Ok(gone)
            }
            ChildOutcome::NotStarted(error, gone) => {
                never_started = true;
                start_error = Some(error);
                if let Err(unconfirmed) = &gone {
                    self.diagnostics.error(format!("worker {unconfirmed}"));
                }
                gone
            }
            ChildOutcome::Stopped {
                reason,
                gone,
                starting,
            } => {
                never_started = starting;
                match reason {
                    ChildStop::Deadline(_) => stop = Some(Stop::Deadline),
                    ChildStop::Interrupt => stop = Some(Stop::Interrupt),
                    ChildStop::WaitFailed(_) if lock_lost() => {
                        stop = Some(Stop::LockLost);
                        self.diagnostics.error(LOCK_LOST.into());
                    }
                    ChildStop::WaitFailed(e) => {
                        self.diagnostics.error(format!("waiting for worker: {e}"));
                    }
                }
                if let Err(unconfirmed) = &gone {
                    self.diagnostics.error(format!("worker {unconfirmed}"));
                }
                gone
            }
        };
        // Joining the reader waits for the worker's stdout to close, so only after a
        // confirmed exit, and never past `max-runtime` or a console close's grace: a
        // direct child's exit does not prove end of file. Without it the report stays
        // incomplete, and what was already queued is still drained below.
        // The wait drains too: a reader blocked on a full queue would never finish.
        // Without a job there is no report to wait for, and on Windows the thread of a start
        // that was given up can hold the other end open.
        let mut report_complete = false;
        let join_by = self.run_bound();
        if job_withheld {
            // The reader ends by itself: nothing it could still read is accepted.
        } else if gone.is_ok() {
            loop {
                self.drain(&rx, &mut started, &mut fatal);
                match finished_rx.try_recv() {
                    Ok(clean) => {
                        report_complete = reader.join().is_ok() && clean;
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.diagnostics.warn(
                            "the worker output reader ended early; its report is incomplete".into(),
                        );
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                let Ok(remaining) = join_by.live().remaining(Instant::now()) else {
                    self.diagnostics.warn(
                        "the worker's output did not end by its deadline; its report is incomplete"
                            .into(),
                    );
                    break;
                };
                if let Err(err) = crate::platform::wait_for_output(&output, remaining) {
                    self.diagnostics.error(format!(
                        "waiting for worker output: {err}; its report is incomplete"
                    ));
                    break;
                }
            }
        } else {
            self.diagnostics
                .warn("worker exit was unconfirmed; its report is incomplete".into());
        }
        // After a join the queue has no producer and holds at most `QUEUE` messages, so
        // this empties it. Otherwise the reader may still be running: what it has not
        // queued is lost, `report_complete` stays false, and dropping the receiver makes
        // a send it is blocked in fail so it exits.
        self.drain(&rx, &mut started, &mut fatal);
        drop(rx);
        // Worker log lines are diagnostics, not the report: a relay that has not ended
        // shortly after a confirmed exit is switched off with a warning. After an
        // unconfirmed exit it is switched off without waiting.
        // One that never started wrote no lines.
        let relayed = relay.and_then(|relay| {
            if never_started {
                Ok(())
            } else if gone.is_ok() {
                relay.finish(join_by)
            } else {
                Err(
                    "the worker's log output was cut off; the run log may miss its last lines"
                        .into(),
                )
            }
        });
        if let Err(gap) = relayed {
            self.diagnostics.notice(gap);
        }
        self.worker = Worker::from(gone);
        if let Some(error) = start_error {
            self.diagnostics.error(format!("starting worker: {error}"));
            return Exit::Fatal;
        }
        if never_started {
            self.diagnostics
                .warn("the worker was still starting when it was given up".into());
        }
        // Nothing was written without a job, and a worker that may live can still write.
        if job_withheld {
            self.lock_unproven = false;
        } else if matches!(self.worker, Worker::Gone(_)) {
            self.confirm_lock();
        }
        let (notes, last) = std::mem::take(&mut self.worker_notes);
        self.diagnostics.worker_notes(notes);
        if started && !last {
            self.diagnostics.notice(
                "the worker ended before its last warning counts: those shown here can be too low, and others can be missing"
                    .into(),
            );
        }

        let Settled {
            commit,
            ending,
            report,
        } = settle(&WorkerOutcome {
            stop,
            interrupted: interrupt::requested(),
            dry_run,
            started,
            job_withheld,
            committed: self.commit == Commit::Committed,
            report_complete,
            fatal,
            result: self.result.as_ref(),
        });
        self.commit = commit;
        let report = report.cloned();
        // Under a stop too: the result still says what the snapshot holds.
        let reported = report.map(|report| self.judge(&report));
        match ending {
            Ending::Stopped(Stop::Deadline) => {
                self.diagnostics.error(format!(
                    "worker stopped after {}s when the deadline expired ({}s max-runtime with {}s reserved for cleanup)",
                    self.start.elapsed().as_secs(),
                    self.cfg.max_runtime.as_secs(),
                    self.cfg.cleanup_budget.as_secs()
                ));
                Exit::Timeout
            }
            Ending::Stopped(Stop::Interrupt) => self.interrupted(),
            Ending::Stopped(Stop::LockLost) if commit == Commit::Committed => Exit::Partial,
            Ending::Stopped(Stop::LockLost) => Exit::Fatal,
            // The worker's message was recorded when it arrived.
            Ending::Failed(exit) => exit,
            Ending::NoReport(exit) => {
                let outcome = match exit_status {
                    Some(status) => status.to_string(),
                    None => "no exit status available".into(),
                };
                let after = if commit == Commit::Committed {
                    " after commit"
                } else {
                    ""
                };
                self.diagnostics
                    .error(format!("worker ended{after} without a report ({outcome})"));
                exit
            }
            Ending::Reported => reported.unwrap_or(Exit::Fatal),
        }
    }

    /// Takes over the worker's final result, sets the quality of a committed snapshot from
    /// it, and returns the exit it stands for.
    fn judge(&mut self, r: &WorkerResult) -> Exit {
        let summary = &r.counts.summary;
        let unrepaired = summary.unrepaired_trees;
        if unrepaired > 0 {
            self.diagnostics.error(format!(
                "{unrepaired} tree references could not be repaired (snapshot tag {})",
                hodd_repo::UNREPAIRED_TREES_TAG
            ));
        }
        let mut partial =
            self.manifest_failed || summary.error_count > 0 || unrepaired > 0 || self.lock_unproven;
        if self.args.dry_run {
            return if partial { Exit::Partial } else { Exit::Ok };
        }
        for a in &r.artifacts {
            if !a.in_snapshot {
                partial = true;
                self.diagnostics.error(format!(
                    "artifact {} {}",
                    a.path,
                    a.problem.as_deref().unwrap_or("could not be verified")
                ));
            }
        }
        if r.artifacts.len() != self.artifacts.len() {
            partial = true;
            self.diagnostics
                .error("worker did not check every manifest artifact".into());
        }
        self.quality = Some(if partial {
            Quality::Partial
        } else {
            Quality::Complete
        });
        if partial { Exit::Partial } else { Exit::Ok }
    }

    /// Handles at most [`QUEUE`] queued messages, so a worker writing as fast as this
    /// consumes cannot keep supervision from checking the clock and interrupts.
    fn drain(&mut self, rx: &Receiver<Msg>, started: &mut bool, fatal: &mut bool) {
        for m in rx.try_iter().take(QUEUE) {
            match m {
                Msg::Started {} => *started = true,
                Msg::Warning { message } => self.diagnostics.warn(message),
                Msg::Notes { warnings, last } => self.worker_notes = (warnings, last),
                Msg::RepositoryWarning { warning } => self.diagnostics.repository_warning(warning),
                Msg::Committed { snapshot_id } => {
                    log::info!("snapshot {snapshot_id} saved");
                    self.commit = Commit::Committed;
                    self.snapshot_id = Some(snapshot_id);
                }
                Msg::Counts(counts) => self.counts = Some(counts),
                Msg::Result(r) => {
                    // The result names the published snapshot too, so a lost `committed`
                    // line does not hide the commit.
                    if let Some(id) = &r.snapshot_id
                        && self.commit != Commit::Committed
                    {
                        self.commit = Commit::Committed;
                        self.snapshot_id = Some(id.clone());
                    }
                    self.counts = Some(r.counts.clone());
                    self.result = Some(r);
                }
                // Recorded on receipt, so a stop that settles the exit still keeps the
                // worker's explanation. The worker does not log what it sends.
                Msg::Fatal { message } => {
                    if !*fatal {
                        self.diagnostics.error(message);
                    }
                    *fatal = true;
                }
            }
        }
    }

    /// Records the outcome, runs after hooks, then publishes the status. `exit` is the
    /// backup's settled ending and the hooks' `HODD_RESULT`; nothing after it changes
    /// either. `after-success` needs a complete committed snapshot (a dry run commits
    /// nothing); `always-after` runs on every ending, an interrupt included (the phase
    /// contract is in the `hooks` module doc).
    fn finish(mut self, exit: Exit) -> Exit {
        let unrecorded = self.record_outcome();
        // After the outcome is on disk, which says whether the lock was confirmed.
        self.release_lock();
        let result = exit.outcome().hook_result();
        if exit == Exit::Ok && self.commit == Commit::Committed {
            _ = self.run_hooks(HookWhen::AfterSuccess, result, None);
        }
        // No roots: the ending may come before they were validated, and config allows a
        // manifest only on before-snapshot hooks.
        _ = self.run_hooks(HookWhen::AlwaysAfter, result, None);
        self.publish(exit, unrecorded)
    }

    /// Appends the settled outcome to the journal, and returns what failed, if it did.
    ///
    /// Nothing after the worker changes the outcome, so it is recorded before the after
    /// hooks: a run killed during them has not lost its result. It waits for the snapshot
    /// set's release, so that a stalled state disk cannot hold up the VSS writers.
    fn record_outcome(&mut self) -> Option<Unrecorded> {
        let mut e = Entry::new(
            &self.run_id,
            match self.commit {
                Commit::Committed => State::Committed,
                Commit::Not => State::Not,
                Commit::Unknown => State::Unknown,
            },
        );
        e.snapshot_id.clone_from(&self.snapshot_id);
        e.quality = self.quality;
        e.unproven = self.lock_unproven && self.commit != Commit::Not;
        let appended = self.journal.append(&e);
        if let Some(slot) = self.entries.iter_mut().find(|x| x.run_id == self.run_id) {
            *slot = e.clone();
        } else {
            self.entries.push(e.clone());
        }
        let error = appended.err()?;
        self.journal_intact = false;
        log::warn!("recording the outcome in the journal failed, trying again later: {error:#}");
        Some(Unrecorded { entry: e, error })
    }

    /// Tries once more to record an outcome `record_outcome` could not, then publishes
    /// status and event. `finish` ends here, and so does a run refused before any of its
    /// work. The same entry twice is harmless: the last line of a run wins.
    ///
    /// If that fails too, status still reports this run's success, also as `last_success`:
    /// it is first-hand, and hiding a backup that exists would raise a false alarm. Unless
    /// only the sync failed and the entry is there after all, the journal then disagrees
    /// until a later run looks the snapshot up by its run tag, and that may find it partial
    /// or gone.
    ///
    /// It does not change the exit either. The exit says how the backup ended, the after
    /// hooks have already been told, and 1 would claim that nothing is known to be
    /// committed. The error is in the report. A journal that stays unwritable fails the
    /// next run at its `started` line. A status write that fails does change the exit,
    /// because then the exit is the only report left.
    ///
    /// If the second try works, status still warns: a state disk that fails a write needs
    /// someone to look at it. Closing undecided runs then waits for the next one.
    ///
    /// In a closing console the second try comes after the status, which then reports the
    /// first failure: a journal that stalls must not use up the time the status needs. The
    /// status is not written again if the second try works, for the same reason, so it says
    /// that there is still one to come.
    fn publish(mut self, exit: Exit, unrecorded: Option<Unrecorded>) -> Exit {
        let mut late = None;
        if let Some(Unrecorded { entry, error }) = unrecorded {
            if interrupt::close_deadline().is_some() {
                late = Some(entry);
                self.diagnostics.error(format!(
                    "the first try to write this run's outcome to the journal failed. Because the console is closing, the second comes after the status. If the outcome stays unresolved, a later run may have to look it up in the repository, and may not find it complete: {error:#}"
                ));
            } else if let Err(error) = self.journal.append(&entry) {
                self.diagnostics.error(format!(
                    "cannot confirm this run's outcome in the journal; a later run may have to look it up in the repository, and may not find it complete: {error:#}"
                ));
            } else {
                self.diagnostics.notice(format!(
                    "writing this run's outcome to the journal failed at first and worked on the second try; check the disk of the state directory: {error:#}"
                ));
            }
        }
        if self.commit == Commit::Committed
            && let Some(snapshot) = self.snapshot_id.clone()
        {
            self.close_undecided(self.entries.len(), &snapshot);
        }
        self.publish_status(exit, late.as_ref())
    }

    /// `late` is an outcome still to be journaled once the status is written.
    fn publish_status(mut self, mut exit: Exit, late: Option<&Entry>) -> Exit {
        // History is attributed only to a single binding, or to a clean unbound journal
        // (runs that never reached an open). Several bindings, or none beside a skipped
        // line that may have been the binding, leave nothing that can be attributed.
        let attributable = match self.repositories.len() {
            0 => self.history_clean,
            n => n == 1,
        };
        if !attributable {
            self.entries.clear();
        }

        let last_success = journal::last_success(&self.entries).map(|e| LastSuccess {
            time: e.time,
            snapshot_id: e.snapshot_id.clone(),
        });
        let (unresolved_runs, omitted_unresolved_runs) =
            unresolved_run_sample(&self.entries, &self.run_id);
        // Zeros without a report: see `Status`.
        let counts = self.counts.take().unwrap_or_default();
        // Only failures before this point can reach status; later lines (the final record)
        // are written after it.
        if let Some(loss) = crate::logging::loss() {
            self.diagnostics.notice(loss);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "status reports the run's wall-clock finish"
        )]
        let mut st = Status::new(
            self.host.clone(),
            self.run_id.clone(),
            self.started.to_string(),
            Timestamp::now().to_string(),
            exit.code(),
            self.commit,
        );
        st.log = self.log;
        st.quality = self.quality;
        st.cleanup = self.cleanup;
        st.snapshot_id = self.snapshot_id;
        st.parent_id = counts.parent_id;
        st.vss = self.vss;
        st.vss_release = self.vss_release;
        self.writers.publish(&mut st, &mut self.diagnostics);
        st.summary = counts.summary;
        let mut tail = self
            .diagnostics
            .write_status(&mut st, counts.errors, counts.omitted_errors);
        st.hooks = self.hooks;
        st.artifacts = self.result.map(|r| r.artifacts).unwrap_or_default();
        st.unresolved_runs = unresolved_runs;
        st.omitted_unresolved_runs = omitted_unresolved_runs;
        st.last_success = last_success;
        st.repository_id = match self.repositories.as_slice() {
            [id] => Some(id.clone()),
            _ => None,
        };
        // A failed status write leaves the run without its report. Log it as an error
        // and include it in the event even though it cannot reach the status file.
        let json = match status::write(&self.cfg.status_file(&self.state), &st) {
            Ok(json) => {
                log::debug!("status written");
                self.cfg.event_log.then_some(Ok(json))
            }
            Err(err) => {
                let message = format!("writing status: {err:#}");
                log::error!("{message}");
                if exit == Exit::Ok {
                    exit = Exit::Fatal;
                }
                // After hooks already saw the earlier result. Serialize the updated
                // status so the event agrees with the final process exit.
                st.exit_code = exit.code();
                st.errors.push(bounded(message, MESSAGE_BYTES));
                tail.status_failed = true;
                self.cfg
                    .event_log
                    .then(|| serde_json::to_string_pretty(&st))
            }
        };
        // Before the event. If it stalls until Windows ends the process, the event is lost,
        // which is the run's only report if the status write failed. But last_success and the
        // parent of later backups build on this entry, and what a lookup in the repository
        // finds instead can be less than the run knew.
        if let Some(entry) = late {
            match self.journal.append(entry) {
                Ok(()) => log::info!("the outcome is in the journal after all"),
                Err(err) => log::error!("recording the outcome in the journal: {err:#}"),
            }
        }
        if let Some(json) = json {
            match json {
                Ok(json) => {
                    if let Err(err) = crate::eventlog::write(
                        exit,
                        &json,
                        &self.cfg.status_file(&self.state),
                        tail,
                    ) {
                        log::error!("writing the event log entry: {err}");
                    }
                }
                Err(err) => {
                    log::error!("serializing status for the event log: {err}");
                }
            }
        }
        if let Some(keeper) = self.lock.take() {
            // The console is closing. Whatever is left of its grace may go into this.
            match keeper.released(Deadline::after(Instant::now(), LOCK_TIMEOUT)) {
                Some(problems) if problems.is_empty() => {}
                _ => {
                    *self.step_lost = true;
                    log::warn!("the repository lock may be left behind");
                }
            }
        }
        log::info!(
            "finished: exit {}, commit {}, quality {}",
            exit.code(),
            self.commit,
            Quality::label(self.quality)
        );
        exit
    }
}

/// The run's errors and warnings bound for `status.json`, logged as they are recorded.
/// Terminal output of the commands is `commands::report`, a different channel.
mod diagnostics {
    use hodd_repo::RepositoryWarning;

    use crate::eventlog::Tail;
    use crate::status::Status;
    use crate::status::limits::{MAX_ERRORS, MAX_WARNINGS, MESSAGE_BYTES, bounded};

    #[derive(Default)]
    pub(super) struct Diagnostics {
        errors: Vec<String>,
        omitted_errors: u64,
        warnings: Vec<String>,
        omitted_warnings: u64,
        omitted_journal_lines: u64,
        notices: Vec<String>,
        worker_notes: Vec<String>,
        cache_write_failures: u64,
        rest_retries: u64,
    }

    /// Repository warnings gathered while a preflight call runs, before the run can take
    /// them: counts for the counted kinds and a capped sample of the rest, so a call that
    /// retries or fails cache writes for its whole budget holds no more than this.
    #[derive(Default)]
    pub(super) struct RepositoryWarnings {
        messages: Vec<String>,
        omitted: u64,
        cache_write_failures: u64,
        rest_retries: u64,
    }

    impl RepositoryWarnings {
        pub(super) fn record(&mut self, warning: RepositoryWarning) {
            match warning {
                RepositoryWarning::RecoveredRead { message }
                | RepositoryWarning::CacheInitFailed { message }
                | RepositoryWarning::CacheMaintenanceFailed { message } => {
                    log::warn!("{message}");
                    if self.messages.len() < MAX_WARNINGS {
                        self.messages.push(bounded(message, MESSAGE_BYTES));
                    } else {
                        self.omitted += 1;
                    }
                }
                // Counted kinds: the detail goes to the log, the count to status.
                RepositoryWarning::CacheWriteFailed { message } => {
                    log::warn!("{message}");
                    self.cache_write_failures += 1;
                }
                RepositoryWarning::RestRetry { message } => {
                    log::warn!("{message}");
                    self.rest_retries += 1;
                }
            }
        }
    }

    impl Diagnostics {
        pub(super) fn error(&mut self, message: String) {
            log::error!("{message}");
            if self.errors.len() < MAX_ERRORS {
                self.errors.push(bounded(message, MESSAGE_BYTES));
            } else {
                self.omitted_errors += 1;
            }
        }

        pub(super) fn warn(&mut self, message: String) {
            log::warn!("{message}");
            if self.warnings.len() < MAX_WARNINGS {
                self.warnings.push(bounded(message, MESSAGE_BYTES));
            } else {
                self.omitted_warnings += 1;
            }
        }

        pub(super) fn repository_warning(&mut self, warning: RepositoryWarning) {
            match warning {
                RepositoryWarning::RecoveredRead { message }
                | RepositoryWarning::CacheInitFailed { message }
                | RepositoryWarning::CacheMaintenanceFailed { message } => self.warn(message),
                // Counted kinds: the detail goes to the log, the count to status.
                RepositoryWarning::CacheWriteFailed { message } => {
                    log::warn!("{message}");
                    self.cache_write_failures += 1;
                }
                RepositoryWarning::RestRetry { message } => {
                    log::warn!("{message}");
                    self.rest_retries += 1;
                }
            }
        }

        /// A short warning about the report itself, the run log or the journal. A run has a
        /// few at most, and they are kept outside the warning cap: status sends the reader
        /// to the run log for whatever the cap left out.
        pub(super) fn notice(&mut self, message: String) {
            log::warn!("{message}");
            self.notices.push(bounded(message, MESSAGE_BYTES));
        }

        /// The worker's counted warnings, one per kind, so few enough to need no cap. They come
        /// first in status, where the event log shortens last. The worker does not log them.
        pub(super) fn worker_notes(&mut self, warnings: Vec<String>) {
            for warning in warnings {
                log::warn!("{warning}");
                self.worker_notes.push(bounded(warning, MESSAGE_BYTES));
            }
        }

        /// Unreadable journal lines the read counted without describing. Reported on a
        /// line of its own, outside the warning cap, so the count always reaches status.
        pub(super) fn journal_lines_omitted(&mut self, count: usize) {
            if count > 0 {
                log::warn!("{count} more unreadable journal lines not described");
                self.omitted_journal_lines += u64::try_from(count).unwrap_or(u64::MAX);
            }
        }

        /// Takes in what a [`RepositoryWarnings`] collected. Its messages were logged as
        /// they arrived, so they are only stored here, under the run-wide cap.
        pub(super) fn absorb(&mut self, batch: &mut RepositoryWarnings) {
            let batch = std::mem::take(batch);
            for message in batch.messages {
                if self.warnings.len() < MAX_WARNINGS {
                    self.warnings.push(message);
                } else {
                    self.omitted_warnings += 1;
                }
            }
            self.omitted_warnings += batch.omitted;
            self.cache_write_failures += batch.cache_write_failures;
            self.rest_retries += batch.rest_retries;
        }

        /// Returns how many counter and notice lines it appended after the samples, so the
        /// event log can keep them when it shortens without recognising their wording.
        pub(super) fn write_status(
            mut self,
            status: &mut Status,
            worker_errors: Vec<String>,
            omitted_errors: u64,
        ) -> Tail {
            let details = if status.log.is_some() {
                "See the run log for details."
            } else {
                "See stderr for details."
            };
            status.errors = self.errors;
            // The worker owns logging individual file errors, including those omitted
            // here. Their log level is set at the source in the worker.
            status.errors.extend(worker_errors);
            if omitted_errors > 0 {
                let message = format!("{omitted_errors} more file errors not shown. {details}");
                log::error!("{message}");
                status.errors.push(message);
            }
            if self.omitted_errors > 0 {
                status.errors.push(format!(
                    "{} more supervisor errors not shown. {details}",
                    self.omitted_errors
                ));
            }
            let samples = self.warnings.len();
            if self.omitted_warnings > 0 {
                self.warnings.push(format!(
                    "{} more warnings not shown. {details}",
                    self.omitted_warnings
                ));
            }
            if self.omitted_journal_lines > 0 {
                self.warnings.push(format!(
                    "{} more unreadable journal lines not described.",
                    self.omitted_journal_lines
                ));
            }
            self.warnings.append(&mut self.notices);
            if self.cache_write_failures > 0 {
                self.warnings.push(format!(
                    "Repository cache write failures: {}. {details}",
                    self.cache_write_failures
                ));
            }
            if self.rest_retries > 0 {
                self.warnings.push(format!(
                    "Repository REST retries scheduled: {}. {details}",
                    self.rest_retries
                ));
            }
            let tail = Tail {
                errors: usize::from(omitted_errors > 0) + usize::from(self.omitted_errors > 0),
                warnings: self.warnings.len() - samples,
                status_failed: false,
            };
            status.warnings = self.worker_notes;
            status.warnings.append(&mut self.warnings);
            tail
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    mod greeting {
        use super::*;
        use std::io::Read;

        const JOB: &[u8] = b"job bytes";

        fn supervise_greeting(
            greeting: &str,
            expected: &str,
            budget: Duration,
        ) -> anyhow::Result<(ChildOutcome, bool, Vec<u8>)> {
            // Echo any stdin bytes. With stdin held open, the child only ends
            // on supervisor stop, or after the matching job writer closes stdin.
            let mut launch = Launch::new("sh".into(), std::env::vars_os().collect());
            launch.args = ["-c", r#"printf '%s' "$1"; exec cat"#, "worker", greeting]
                .map(Into::into)
                .into();
            launch.stdin = Stdio::Piped;
            launch.stdout = Stdio::Piped;
            let reap = Reap {
                bound: Duration::from_secs(5),
                ceiling: Deadline::never(),
            };
            let mut child = crate::platform::spawn(launch)?;
            let mut stdin = child.take_stdin();
            let stdout = child
                .take_stdout()
                .ok_or_else(|| io::Error::other("no stdout"))?;
            let output = Wake::new()?;
            let (tx, rx) = mpsc::channel();
            let (outcome, echoed) = thread::scope(|scope| -> anyhow::Result<_> {
                let reader = scope.spawn(|| {
                    let mut stdout = BufReader::new(stdout);
                    if let Some(received) = protocol::read_greeting(&mut stdout) {
                        _ = tx.send(received);
                        output.notify();
                    }
                    let mut echoed = Vec::new();
                    stdout.read_to_end(&mut echoed)?;
                    Ok::<_, io::Error>(echoed)
                });
                let stop_at = Deadline::after(Instant::now(), budget);
                let outcome =
                    child.supervise(stop_at, &reap, Some(&output), OnInterrupt::Stop, || {
                        if let Some(stdin) = take_worker_job(&mut stdin, &rx, expected, stop_at)? {
                            protocol::write_job(stdin, zeroize::Zeroizing::new(JOB.to_vec()))?;
                        }
                        Ok(())
                    });
                let echoed = reader
                    .join()
                    .map_err(|_| anyhow::anyhow!("reader panicked"))??;
                Ok((outcome, echoed))
            })?;
            Ok((outcome, stdin.is_some(), echoed))
        }

        #[test]
        fn mismatched_greeting_gets_no_job_bytes() -> anyhow::Result<()> {
            let source = format!("source:{}", "a".repeat(64));
            let other_source = format!("source:{}", "b".repeat(64));
            for (received, expected) in [
                ("0.1.0", "0.2.0"),
                (source.as_str(), other_source.as_str()),
                (source.as_str(), "0.1.0"),
                ("0.1.0", source.as_str()),
            ] {
                let (outcome, withheld, echoed) =
                    supervise_greeting(&format!("{received}\n"), expected, Duration::from_secs(5))?;
                assert!(matches!(
                    outcome,
                    ChildOutcome::Stopped { reason: ChildStop::WaitFailed(error), gone: Ok(_), .. }
                        if error.kind() == io::ErrorKind::InvalidData
                ));
                assert!(withheld);
                assert!(echoed.is_empty());
            }
            Ok(())
        }

        fn assert_greeting_timeout(greeting: &str) -> anyhow::Result<()> {
            let (outcome, withheld, echoed) = supervise_greeting(
                greeting,
                crate::worker::greeting(),
                Duration::from_millis(100),
            )?;
            assert!(matches!(
                outcome,
                ChildOutcome::Stopped {
                    reason: ChildStop::Deadline(_),
                    gone: Ok(_),
                    ..
                }
            ));
            assert!(withheld);
            assert!(echoed.is_empty());
            Ok(())
        }

        #[test]
        fn missing_greeting_times_out() -> anyhow::Result<()> {
            assert_greeting_timeout("")
        }

        #[test]
        fn malformed_greeting_times_out() -> anyhow::Result<()> {
            assert_greeting_timeout("0.1.0!\n")?;
            assert_greeting_timeout("source:abc\n")
        }

        #[test]
        fn matching_greeting_proceeds() -> anyhow::Result<()> {
            let source = format!("source:{}", "a".repeat(64));
            for expected in ["0.1.0", source.as_str(), crate::worker::greeting()] {
                let (outcome, withheld, echoed) =
                    supervise_greeting(&format!("{expected}\n"), expected, Duration::from_secs(5))?;
                assert!(matches!(outcome, ChildOutcome::Exited(status, _) if status.success()));
                assert!(!withheld);
                assert_eq!(echoed, JOB);
            }
            Ok(())
        }
    }

    fn read_all(input: Vec<u8>, capacity: usize) -> (bool, Vec<Msg>) {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let r = BufReader::with_capacity(capacity, std::io::Cursor::new(input));
        let clean = read_worker_output(r, |msg| tx.send(msg).is_ok());
        drop(tx);
        (clean, rx.into_iter().collect())
    }

    #[test]
    fn reader_decodes_lines_and_an_unterminated_last_one() -> anyhow::Result<()> {
        let warning = Msg::Warning {
            message: "w".into(),
        };
        let input = format!(
            "{}\r\n{}",
            serde_json::to_string(&Msg::Started {})?,
            serde_json::to_string(&warning)?
        )
        .into_bytes();
        for capacity in [3, 8192] {
            let (clean, msgs) = read_all(input.clone(), capacity);
            assert!(clean);
            assert!(
                matches!(msgs[..], [Msg::Started {}, Msg::Warning { .. }]),
                "{msgs:?}"
            );
        }
        let (clean, msgs) = read_all(b"not json secret\n".to_vec(), 8192);
        assert!(!clean);
        match &msgs[..] {
            [Msg::Warning { message }] => {
                assert!(message.contains("unreadable"), "{message}");
                assert!(!message.contains("secret"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn reader_skips_an_over_long_line_and_reads_the_next() -> anyhow::Result<()> {
        let started = serde_json::to_string(&Msg::Started {})?;
        let mut input = vec![b'x'; FRAME_MAX + 1];
        input.push(b'\n');
        input.extend_from_slice(started.as_bytes());
        input.push(b'\n');
        // Small reads cross the cap mid-buffer; a large one holds the next line too.
        for capacity in [4096, FRAME_MAX * 2] {
            let (clean, msgs) = read_all(input.clone(), capacity);
            assert!(!clean);
            assert!(
                matches!(msgs[..], [Msg::Warning { .. }, Msg::Started {}]),
                "{msgs:?}"
            );
        }
        Ok(())
    }

    /// A snapshot of `run` on `host`, with an id of `digit` repeated, rewritten from
    /// `original` if given.
    fn claimant(
        run: &str,
        host: &str,
        digit: char,
        original: Option<char>,
    ) -> anyhow::Result<SnapshotFile> {
        let id = |c: char| c.to_string().repeat(64).parse();
        let mut snap = hodd_repo::SnapshotOptions::default()
            .host(host.to_owned())
            .add_tags(&run_tag(run))?
            .to_snapshot()?;
        snap.id = id(digit)?;
        snap.original = original.map(id).transpose()?;
        Ok(snap)
    }

    #[test]
    fn reconciliation_needs_one_untouched_snapshot_and_no_unexplained_copy() -> anyhow::Result<()> {
        let reconcile = |snapshots: Vec<SnapshotFile>| {
            let listing = SnapshotListing {
                snapshots,
                ..SnapshotListing::default()
            };
            reconciled_entry(&listing, "local", &Entry::new("run", State::Started))
        };
        let published = claimant("run", "local", 'a', None)?;
        let time = published.time.timestamp();
        let id = hex_id(&published);

        let none = reconcile(vec![claimant("other-run", "local", 'a', None)?])
            .map_err(anyhow::Error::msg)?;
        assert_eq!(none.state, State::Not);
        assert!(none.reconciled);

        // Alone, or beside copies that lead back to it, whatever their order and host.
        for snapshots in [
            vec![published.clone()],
            vec![
                claimant("run", "elsewhere", 'c', Some('b'))?,
                claimant("run", "local", 'b', Some('a'))?,
                published.clone(),
            ],
        ] {
            let entry = reconcile(snapshots).map_err(anyhow::Error::msg)?;
            assert_eq!(entry.state, State::Committed);
            assert_eq!(entry.quality, Some(Quality::Complete));
            assert_eq!(entry.snapshot_id.as_deref(), Some(id.as_str()));
            assert_eq!(entry.time, time);
            assert!(entry.reconciled);
        }

        for (snapshots, reason) in [
            (
                vec![published.clone(), claimant("run", "local", 'b', None)?],
                "several snapshots",
            ),
            (
                vec![claimant("run", "local", 'b', Some('a'))?],
                "only rewritten copies",
            ),
            // The copy's original is gone, so the untouched one may not be the run's.
            (
                vec![published.clone(), claimant("run", "local", 'c', Some('b'))?],
                "missing original",
            ),
            (
                vec![claimant("run", "elsewhere", 'a', None)?],
                "another host",
            ),
        ] {
            let err = reconcile(snapshots).expect_err(reason);
            assert!(err.contains(reason), "{err}");
        }

        // An unreadable file may be another claimant, or the only one.
        for snapshots in [Vec::new(), vec![published]] {
            let listing = SnapshotListing {
                snapshots,
                omitted_unreadable: 1,
                ..SnapshotListing::default()
            };
            let run = Entry::new("run", State::Unknown);
            let err = reconciled_entry(&listing, "local", &run).expect_err("incomplete");
            assert!(err.contains("incomplete"), "{err}");
        }
        Ok(())
    }

    /// A run that committed without a quality is judged by the snapshot it recorded, and is
    /// never taken for one that did not commit.
    #[test]
    fn committed_run_without_a_quality_is_looked_up_by_its_snapshot() -> anyhow::Result<()> {
        let recorded = claimant("run", "local", 'a', None)?;
        let mut open = Entry::new("run", State::Committed);
        open.snapshot_id = Some(hex_id(&recorded));
        assert!(open.is_unresolved());
        let listing = |snapshots, omitted_unreadable| SnapshotListing {
            snapshots,
            omitted_unreadable,
            ..SnapshotListing::default()
        };
        let lookup = |listing: &SnapshotListing| reconciled_entry(listing, "renamed", &open);

        // Another claimant, a host renamed since and an unreadable file do not matter.
        let twin = claimant("run", "local", 'b', None)?;
        let entry = lookup(&listing(vec![twin.clone(), recorded.clone()], 1))
            .map_err(anyhow::Error::msg)?;
        assert!(entry.is_good() && entry.reconciled);
        assert_eq!(entry.snapshot_id, open.snapshot_id);
        assert_eq!(entry.time, recorded.time.timestamp());

        let mut checked = recorded.clone();
        checked.tags = format!("{},{ARTIFACT_CHECKS_TAG}", run_tag("run")).parse()?;
        // From a hodd that did not record how the checks went, then from this one.
        for (expected, missing, quality) in [
            (0, 0, Quality::Partial),
            (1, 1, Quality::Partial),
            (1, 0, Quality::Complete),
        ] {
            let summary = checked.summary.as_mut().expect("summary");
            summary.expected_files = expected;
            summary.expected_files_missing = missing;
            let entry = lookup(&listing(vec![checked.clone()], 0)).map_err(anyhow::Error::msg)?;
            assert_eq!(entry.quality, Some(quality), "{expected} {missing}");
        }

        let err = lookup(&listing(vec![twin.clone()], 1)).expect_err("incomplete");
        assert!(err.contains("incomplete"), "{err}");

        // Gone: closed, still committed, and not judged by what else carries the tag.
        let gone = lookup(&listing(vec![twin], 0)).map_err(anyhow::Error::msg)?;
        assert_eq!((gone.state, gone.quality), (State::Committed, None));
        assert!(gone.snapshot_missing && !gone.is_unresolved());
        Ok(())
    }

    #[test]
    fn parent_is_the_exact_snapshot_the_journal_recorded() -> anyhow::Result<()> {
        let paths: BTreeSet<String> = ["/data".to_owned()].into();
        let snapshot = |digit, original, time: &str| -> anyhow::Result<SnapshotFile> {
            let mut snap = claimant("run", "local", digit, original)?;
            snap.paths = "/data".parse()?;
            snap.time = time.parse()?;
            Ok(snap)
        };
        let recorded = snapshot('a', None, "2026-01-01T00:00:00+00:00[UTC]")?;
        let same_tag = snapshot('b', None, "2026-01-02T00:00:00+00:00[UTC]")?;
        let rewritten = snapshot('c', Some('a'), "2026-01-03T00:00:00+00:00[UTC]")?;
        let good = |snap: &SnapshotFile| {
            let mut entry = Entry::at("run", State::Committed, snap.time.timestamp());
            entry.quality = Some(Quality::Complete);
            entry.snapshot_id = Some(hex_id(snap));
            entry
        };
        let snaps = [recorded.clone(), same_tag, rewritten.clone()];
        let entries = [good(&recorded)];
        let parent = select_parent(&entries, &snaps, "local", &paths);
        assert_eq!(parent, Some(hex_id(&recorded)));

        // Of two with one time the larger id, whatever the order of the listing.
        let twin = snapshot('d', None, "2026-01-01T00:00:00+00:00[UTC]")?;
        let both = [good(&recorded), good(&twin)];
        for snaps in [
            [recorded.clone(), twin.clone()],
            [twin.clone(), recorded.clone()],
        ] {
            let parent = select_parent(&both, &snaps, "local", &paths);
            assert_eq!(parent, Some(hex_id(&twin)));
        }

        // Gone from the repository: its tag on other snapshots is not enough.
        assert_eq!(select_parent(&entries, &snaps[1..], "local", &paths), None);
        // An older hodd could record a rewritten copy as the run's snapshot.
        assert_eq!(
            select_parent(&[good(&rewritten)], &snaps, "local", &paths),
            None
        );
        assert_eq!(select_parent(&entries, &snaps, "elsewhere", &paths), None);
        let other_paths = ["/other".to_owned()].into();
        assert_eq!(select_parent(&entries, &snaps, "local", &other_paths), None);
        Ok(())
    }

    #[test]
    fn writer_samples_bound_phases_and_findings_independently() {
        use status::limits::{MAX_WRITER_FINDINGS, MAX_WRITERS};
        let row = hodd_vss::WriterStatus {
            phase: hodd_vss::Phase::Prepare,
            identity: hodd_vss::WriterIdentity {
                instance_id: hodd_vss::Guid::NIL,
                class_id: hodd_vss::Guid::NIL,
                name: "\u{1f600}".repeat(MESSAGE_BYTES / 4 + 1),
            },
            state: hodd_vss::WriterState::FailedAtFreeze,
            raw_state: 0,
            failure: hodd_vss::HResult::S_OK,
            consistency_unverified: true,
        };
        let mut sample = WriterSample::default();
        sample.record(std::slice::from_ref(&row));
        sample.record(&vec![row.clone(); MAX_WRITERS]);
        sample.findings(&vec![WriterFinding::Failed(row); MAX_WRITER_FINDINGS + 2]);
        assert_eq!(sample.rows.len(), MAX_WRITERS);
        assert_eq!(sample.findings.len(), MAX_WRITER_FINDINGS);
        assert_eq!((sample.omitted_rows, sample.omitted_findings), (1, 2));
        assert!(
            sample
                .rows
                .iter()
                .all(|r| r.name.len() <= MESSAGE_BYTES && r.name.ends_with("..."))
        );
        assert!(
            sample
                .findings
                .iter()
                .all(|f| f.len() <= MESSAGE_BYTES && f.ends_with("..."))
        );
        let mut diagnostics = Diagnostics::default();
        for _ in 0..status::limits::MAX_WARNINGS {
            diagnostics.warn("unrelated".into());
        }
        let mut status = Status::new(None, "r".into(), "a".into(), "b".into(), 0, Commit::Not);
        sample.publish(&mut status, &mut diagnostics);
        diagnostics.write_status(&mut status, Vec::new(), 0);
        assert!(
            status
                .warnings
                .iter()
                .any(|w| w == "VSS report omitted 1 writer status row(s) and 2 writer finding(s)")
        );
    }

    #[test]
    fn unresolved_run_sample_bounds_count_and_id_bytes() {
        use status::limits::{MAX_UNRESOLVED_RUNS, UNRESOLVED_RUN_ID_BYTES};

        let mut entries = vec![
            Entry::new("current", State::Started),
            Entry::new("closed", State::Not),
            Entry::new(&"\u{1f600}".repeat(UNRESOLVED_RUN_ID_BYTES), State::Started),
        ];
        entries.extend(
            (1..MAX_UNRESOLVED_RUNS + 3).map(|i| Entry::new(&format!("run-{i}"), State::Started)),
        );
        let (sample, omitted) = unresolved_run_sample(&entries, "current");
        assert_eq!(sample.len(), MAX_UNRESOLVED_RUNS);
        assert!(sample[0].len() <= UNRESOLVED_RUN_ID_BYTES);
        assert!(sample[0].ends_with("..."));
        assert_eq!(sample[1], "run-1");
        assert_eq!(omitted, 3);
    }

    #[test]
    fn status_error_samples_are_bounded_and_keep_both_omission_counts() {
        use crate::status::limits::MAX_ERRORS;

        let mut d = Diagnostics::default();
        let long = "\u{1f600}".repeat(MESSAGE_BYTES);
        for _ in 0..MAX_ERRORS + 3 {
            d.error(long.clone());
        }
        let mut st = Status::new(
            Some("h".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            0,
            Commit::Not,
        );
        let tail = d.write_status(&mut st, vec!["worker sample".into()], 2);
        assert!(
            st.errors[..MAX_ERRORS]
                .iter()
                .all(|message| { message.len() <= MESSAGE_BYTES && message.ends_with("...") })
        );
        assert_eq!(
            &st.errors[MAX_ERRORS..],
            [
                "worker sample",
                "2 more file errors not shown. See stderr for details.",
                "3 more supervisor errors not shown. See stderr for details.",
            ]
        );
        assert_eq!(tail.errors, 2);
    }

    #[test]
    fn status_warnings_are_capped_with_an_omitted_count() {
        let mut d = diagnostics::Diagnostics::default();
        for n in 0..status::limits::MAX_WARNINGS + 7 {
            d.warn(format!("w{n}"));
        }
        d.repository_warning(hodd_repo::RepositoryWarning::RestRetry {
            message: "retry".into(),
        });
        d.notice("the run log is incomplete: x".into());
        d.worker_notes(vec!["notes: 3".into()]);
        let mut st = Status::new(
            Some("h".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            0,
            Commit::Not,
        );
        st.log = Some("runs/r/hodd.log".into());
        let tail = d.write_status(&mut st, Vec::new(), 0);
        assert_eq!(tail.warnings, 3);
        // Beside the cap, and before everything it can cut.
        assert_eq!(st.warnings.remove(0), "notes: 3");
        assert_eq!(st.warnings.len(), status::limits::MAX_WARNINGS + 3);
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS],
            "7 more warnings not shown. See the run log for details."
        );
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS + 1],
            "the run log is incomplete: x"
        );
        assert!(
            st.warnings[status::limits::MAX_WARNINGS + 2].starts_with("Repository REST retries")
        );
    }

    #[test]
    fn preflight_warnings_share_the_cap_and_journal_counts_stand_apart() {
        use hodd_repo::RepositoryWarning;
        let mut d = diagnostics::Diagnostics::default();
        for n in 0..status::limits::MAX_WARNINGS - 2 {
            d.warn(format!("w{n}"));
        }
        d.journal_lines_omitted(9);
        let mut batch = RepositoryWarnings::default();
        for n in 0..status::limits::MAX_WARNINGS + 3 {
            batch.record(RepositoryWarning::RecoveredRead {
                message: format!("r{n}"),
            });
            batch.record(RepositoryWarning::RestRetry {
                message: "retry".into(),
            });
            batch.record(RepositoryWarning::CacheWriteFailed {
                message: "cache write".into(),
            });
        }
        d.absorb(&mut batch);
        // The batch is emptied: a second absorb adds nothing.
        d.absorb(&mut batch);
        let mut st = Status::new(
            Some("h".into()),
            "r".into(),
            "a".into(),
            "b".into(),
            0,
            Commit::Not,
        );
        d.write_status(&mut st, Vec::new(), 2);
        assert_eq!(
            st.errors,
            ["2 more file errors not shown. See stderr for details."]
        );
        let n = status::limits::MAX_WARNINGS + 3;
        assert_eq!(st.warnings[status::limits::MAX_WARNINGS - 1], "r1");
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS],
            format!("{} more warnings not shown. See stderr for details.", n - 2)
        );
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS + 1],
            "9 more unreadable journal lines not described."
        );
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS + 2],
            format!("Repository cache write failures: {n}. See stderr for details.")
        );
        assert_eq!(
            st.warnings[status::limits::MAX_WARNINGS + 3],
            format!("Repository REST retries scheduled: {n}. See stderr for details.")
        );
    }

    /// A worker that exited on its own and was read to the end.
    fn exited<'a>() -> WorkerOutcome<'a> {
        WorkerOutcome {
            report_complete: true,
            ..WorkerOutcome::default()
        }
    }

    #[test]
    fn not_needs_a_complete_report_without_started() {
        let s = settle(&WorkerOutcome {
            fatal: true,
            ..exited()
        });
        assert_eq!(s.commit, Commit::Not);
        assert_eq!(s.ending, Ending::Failed(Exit::Fatal));

        // Unconfirmed exit, a read error or an undecodable line: `started` may be unread.
        for o in [
            WorkerOutcome::default(),
            WorkerOutcome {
                fatal: true,
                ..WorkerOutcome::default()
            },
            WorkerOutcome {
                stop: Some(Stop::Deadline),
                ..WorkerOutcome::default()
            },
        ] {
            assert_eq!(settle(&o).commit, Commit::Unknown, "{o:?}");
            let withheld = WorkerOutcome {
                job_withheld: true,
                ..o
            };
            assert_eq!(settle(&withheld).commit, Commit::Not, "{withheld:?}");
        }
        assert_eq!(
            settle(&WorkerOutcome {
                stop: Some(Stop::Deadline),
                ..exited()
            })
            .commit,
            Commit::Not
        );
    }

    #[test]
    fn started_without_commit_is_unknown_on_every_ending() {
        for o in [
            WorkerOutcome {
                stop: Some(Stop::Deadline),
                ..exited()
            },
            WorkerOutcome {
                fatal: true,
                ..exited()
            },
            exited(),
        ] {
            let s = settle(&WorkerOutcome { started: true, ..o });
            assert_eq!(s.commit, Commit::Unknown, "{o:?}");
        }
    }

    #[test]
    fn dry_run_never_commits() {
        let s = settle(&WorkerOutcome {
            dry_run: true,
            started: true,
            stop: Some(Stop::Deadline),
            ..WorkerOutcome::default()
        });
        assert_eq!(s.commit, Commit::Not);
        assert_eq!(s.ending, Ending::Stopped(Stop::Deadline));
    }

    #[test]
    fn only_a_result_judges_a_committed_run() {
        let committed = WorkerOutcome {
            started: true,
            committed: true,
            ..exited()
        };
        let s = settle(&committed);
        assert_eq!(
            (s.commit, s.ending, s.report),
            (Commit::Committed, Ending::NoReport(Exit::Partial), None)
        );
        let s = settle(&WorkerOutcome {
            fatal: true,
            ..committed
        });
        assert_eq!(
            (s.commit, s.ending, s.report),
            (Commit::Committed, Ending::Failed(Exit::Partial), None)
        );
        // A stop decides the exit, but a result that arrived before it still counts.
        let result = WorkerResult::default();
        for report in [None, Some(&result)] {
            let s = settle(&WorkerOutcome {
                stop: Some(Stop::Deadline),
                result: report,
                ..committed
            });
            assert_eq!(
                (s.commit, s.ending, s.report),
                (Commit::Committed, Ending::Stopped(Stop::Deadline), report)
            );
        }
    }

    #[test]
    fn damaged_report_keeps_the_result_and_commit_evidence() {
        let result = WorkerResult {
            snapshot_id: Some("snapshot".into()),
            ..WorkerResult::default()
        };
        let s = settle(&WorkerOutcome {
            committed: true,
            result: Some(&result),
            ..WorkerOutcome::default()
        });
        assert_eq!(s.commit, Commit::Committed);
        assert_eq!(s.ending, Ending::Reported);
        assert_eq!(s.report, Some(&result));
    }

    #[test]
    fn stops_and_interrupts() {
        assert_eq!(
            settle(&WorkerOutcome {
                stop: Some(Stop::Interrupt),
                fatal: true,
                ..exited()
            })
            .ending,
            Ending::Stopped(Stop::Interrupt)
        );
        // The supervisor saw Ctrl-C and the worker exited on its own (on Windows it
        // shares the console and gets the event; on Unix it leads its own process
        // group and does not): interrupt unless it finished its report.
        let interrupted = WorkerOutcome {
            interrupted: true,
            ..exited()
        };
        assert_eq!(
            settle(&interrupted).ending,
            Ending::Stopped(Stop::Interrupt)
        );
        let result = WorkerResult::default();
        assert_eq!(
            settle(&WorkerOutcome {
                result: Some(&result),
                ..interrupted
            })
            .ending,
            Ending::Reported
        );
        assert_eq!(settle(&exited()).ending, Ending::NoReport(Exit::Fatal));
    }

    #[test]
    fn release_rule() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        // An unconfirmed worker leaves the set even after a commit and with time left.
        assert_eq!(
            release_action(true, None, now, Commit::Committed),
            ReleaseAction::Leave(LeaveReason::WorkerUnconfirmed)
        );
        // A close deadline reached (equality included) leaves it; one still ahead does not.
        for close in [now, now - Duration::from_secs(1)] {
            assert_eq!(
                release_action(false, Some(close), now, Commit::Committed),
                ReleaseAction::Leave(LeaveReason::ConsoleClosing)
            );
        }
        assert_eq!(
            release_action(false, Some(later), now, Commit::Committed),
            ReleaseAction::Complete
        );
        // Only a committed snapshot completes.
        for commit in [Commit::Not, Commit::Unknown] {
            assert_eq!(
                release_action(false, None, now, commit),
                ReleaseAction::Abort
            );
        }
    }
}
