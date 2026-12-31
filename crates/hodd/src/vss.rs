//! VSS in the supervisor.
//!
//! The supervisor talks to a [`Provider`] / [`ShadowSet`] pair instead of
//! `hodd_vss::SnapshotSet` directly, so the `required | preferred | off` semantics, the
//! complete/abort choice and bounded release are exercised on Linux. Off skips creation,
//! required fails the run on creation failure, and preferred warns and falls back to
//! live reads. Preferred also does that for a set in which the walker could not read a root,
//! because it lies below a partly present cloud directory. Live reads can. Required keeps such
//! a set, and that root is an error of the run.
//!
//! - Windows: [`system`] is `hodd_vss::SnapshotSet::start_with_notify` with
//!   the local requester COM profile and the configured writer policy.
//! - Elsewhere there is no VSS: [`system`] always fails to create, so `required` exits 22
//!   and `preferred` reads live files.
//! - In the `hodd-test` driver off Windows, the fake VSS seam (`crate::worker::seams`)
//!   replaces that with a fake set whose worker reads live files, for the end-to-end tests
//!   of the modes and the release. The `hodd` binary never reads it.
//!
//! Results keep hodd-vss's own types, which are portable. They become text where they are
//! shown or recorded.

use std::time::{Duration, Instant};

use hodd_vss::{
    BelowPartlyPresent, CleanupIssue, Completion, CreateError, Created, Guid, OtherWriters,
    WriterFinding, WriterPolicy, WriterSelector, WriterStatus,
};

use crate::config::{ValidatedRoots, VssMode, VssWriters, WriterPreset};
use crate::deadline::{Cutoff, Deadline};
use crate::protocol::ResolverSpec;

/// Outcome of `complete()` / `abort()`.
#[derive(Debug)]
pub enum Finished {
    Completed(Completion),
    /// What the abort could not clean up.
    Aborted(Vec<CleanupIssue>),
    /// Why the wait ended without learning the outcome. The set may still exist.
    Lost(String),
}

impl Finished {
    /// Everything succeeded (notification, deletion, no cleanup issue).
    pub fn ok(&self) -> bool {
        match self {
            Self::Completed(c) => c.ok(),
            Self::Aborted(issues) => issues.is_empty(),
            Self::Lost(_) => false,
        }
    }

    /// Writer statuses after `BackupComplete`.
    pub fn writers(&self) -> &[WriterStatus] {
        match self {
            Self::Completed(c) => c.writers.rows(),
            _ => &[],
        }
    }

    /// Writers unhealthy after `BackupComplete`. There can be some while [`ok`](Self::ok).
    pub fn findings(&self) -> Vec<WriterFinding> {
        match self {
            Self::Completed(c) => c.findings(),
            Self::Aborted(_) | Self::Lost(_) => Vec::new(),
        }
    }

    /// What else to report, one line each. There can be some while [`ok`](Self::ok).
    pub fn messages(&self) -> Vec<String> {
        match self {
            Self::Completed(c) => c.problems(),
            Self::Aborted(issues) => issues.iter().map(|i| format!("cleanup: {i}")).collect(),
            Self::Lost(why) => vec![why.clone()],
        }
    }
}

/// A live snapshot set. `complete` and `abort` start the release and return at once; the
/// caller decides how long to wait ([`release`]). Nothing joins the thread doing the work.
pub trait ShadowSet: Send {
    fn created(&self) -> &Created;
    /// Sent to the worker in the job.
    fn resolver(&self) -> ResolverSpec {
        ResolverSpec::Shadow {
            map: self.created().map.clone(),
        }
    }
    /// `BackupComplete`, then delete and release. Call only after the snapshot is committed.
    /// `deadline` (hodd's release watchdog) alone bounds the asynchronous waits; sets
    /// without such waits ignore it.
    fn complete(self: Box<Self>, deadline: Instant) -> Box<dyn Pending>;
    /// `AbortBackup`, then delete and release.
    fn abort(self: Box<Self>) -> Box<dyn Pending>;
    /// Neither: keep the set until process exit, sending no abort or disconnect signal.
    /// For a set a worker may still be reading, or when the process is about to end.
    fn leave(self: Box<Self>);
}

/// A release in progress.
pub trait Pending: Send {
    /// Waits up to `timeout`: `Some` once the release is over (a lost release thread is a
    /// failed [`Finished`]), `None` while it may still finish. An interrupt can wake the
    /// wait early so the caller can re-read the close deadline.
    fn wait(&mut self, timeout: Duration) -> Option<Finished>;
}

/// A release that finished before anyone waited (the fake and test sets).
#[cfg_attr(windows, allow(dead_code))]
struct Done(Option<Finished>);

impl Pending for Done {
    fn wait(&mut self, _: Duration) -> Option<Finished> {
        self.0.take()
    }
}

// The Linux fake ignores the options.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Options {
    pub writers: WriterPolicy,
    /// When the create must be over: the run's soft deadline for a backup, none for
    /// `vss-test`. hodd-vss also ends it after its own default budget from the start.
    pub deadline: Deadline,
}

/// Why a set could not be created. `Display` is the cause.
#[derive(Debug)]
pub enum Failure {
    /// The caller's bound ended the create wait (a deadline in [`Options`], or a console
    /// close), as opposed to a failure of VSS itself.
    #[cfg_attr(not(windows), allow(dead_code))]
    Cut {
        cutoff: Cutoff,
        /// A failure VSS had already reported by then.
        error: Option<Box<CreateError>>,
    },
    Vss(Box<CreateError>),
    /// VSS was never asked, or could not be waited for.
    Other(String),
}

impl Failure {
    /// The writer findings that failed it, if that was the reason.
    pub fn findings(&self) -> &[WriterFinding] {
        match self {
            Self::Cut { error, .. } => error.as_ref().map_or(&[], |e| e.findings()),
            Self::Vss(e) => e.findings(),
            Self::Other(_) => &[],
        }
    }

    /// What `Display` leaves out, one line each.
    pub fn details(&self) -> Vec<String> {
        match self {
            Self::Cut { error, .. } => error
                .iter()
                .flat_map(|e| std::iter::once(e.to_string()).chain(e.details()))
                .collect(),
            Self::Vss(e) => e.details().collect(),
            Self::Other(_) => Vec::new(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cut { cutoff, .. } => write!(f, "the create did not finish within {cutoff}"),
            Self::Vss(e) => {
                e.fmt(f)?;
                if matches!(e.kind(), hodd_vss::ErrorKind::RootBelowPartlyPresent { .. }) {
                    f.write_str(
                        ". A preferred backup falls back to live files. A required backup uses the shadow copy and reports the root as an error.",
                    )?;
                }
                Ok(())
            }
            Self::Other(why) => f.write_str(why),
        }
    }
}

pub trait Provider {
    /// `below` says whether a root the walker cannot read in the set fails the create.
    fn create_for(
        &self,
        roots: &ValidatedRoots,
        opts: &Options,
        below: BelowPartlyPresent,
    ) -> Result<Box<dyn ShadowSet>, Failure>;

    /// A set for a caller that does not fall back to live reads.
    fn create(
        &self,
        roots: &ValidatedRoots,
        opts: &Options,
    ) -> Result<Box<dyn ShadowSet>, Failure> {
        self.create_for(roots, opts, BelowPartlyPresent::Accept)
    }
}

/// What the run reads from.
pub enum Start {
    /// `vss = "off"` or `--no-vss`.
    Off,
    /// `preferred` and the set failed: live reads, `vss: "fallback"`.
    Fallback(Failure),
    Shadow(Box<dyn ShadowSet>),
    /// `required` and the set failed: exit 22.
    Failed(Failure),
}

pub fn start(
    mode: VssMode,
    provider: &dyn Provider,
    roots: &ValidatedRoots,
    opts: &Options,
) -> Start {
    match mode {
        VssMode::Off => Start::Off,
        VssMode::Required => match provider.create(roots, opts) {
            Ok(s) => Start::Shadow(s),
            Err(e) => Start::Failed(e),
        },
        VssMode::Preferred => match provider.create_for(roots, opts, BelowPartlyPresent::Refuse) {
            Ok(s) => Start::Shadow(s),
            Err(e) => Start::Fallback(e),
        },
    }
}

/// Result of releasing the snapshot set.
#[derive(Debug)]
pub enum Release {
    Finished(Finished),
    /// `complete()`/`abort()` did not return before `cutoff`; the release goes on without
    /// a listener and process exit is the backstop.
    Unfinished {
        completing: bool,
        cutoff: Cutoff,
    },
}

/// Which release to run.
#[derive(Debug, Clone, Copy)]
pub enum Finish {
    /// `complete()`, its asynchronous waits bounded by `by`.
    Complete {
        by: Instant,
    },
    Abort,
}

/// The bound named in an unfinished release's message. `Own` is `vss-cleanup-timeout`.
pub fn release_bound(cutoff: Cutoff, cleanup_timeout: Duration) -> String {
    match cutoff {
        Cutoff::Own => format!("{}s (vss-cleanup-timeout)", cleanup_timeout.as_secs()),
        other => other.to_string(),
    }
}

/// Starts the release `finish` names and waits for it until `wait`, cut by the
/// console-close deadline once a close is recorded, even mid-wait. The caller must have
/// stopped and reaped the worker first. The completion's own budget (`Finish::Complete`)
/// is fixed by the caller and is independent of the create's; a close cuts only the wait,
/// and the release keeps what is left of the process's life. The release is started
/// even when the deadline has already passed: a completion handed an expired deadline
/// skips `BackupComplete` but still releases the set, and the wait here ends at once.
pub fn release(set: Box<dyn ShadowSet>, finish: Finish, wait: Deadline) -> Release {
    release_until(
        set,
        finish,
        wait,
        crate::interrupt::close_deadline,
        Instant::now,
    )
}

/// [`release`] with the close deadline read through `close` and the time through `now`,
/// so tests can close and can run the wait on a fake clock.
fn release_until(
    set: Box<dyn ShadowSet>,
    finish: Finish,
    wait: Deadline,
    close: impl Fn() -> Option<Instant>,
    now: impl Fn() -> Instant,
) -> Release {
    let (mut pending, completing) = match finish {
        Finish::Complete { by } => (set.complete(by), true),
        Finish::Abort => (set.abort(), false),
    };
    loop {
        // The configured deadline wins a tie, so a close seen at the same moment does not
        // relabel a wait the timeout already ended.
        let remaining = match wait.with_close(close()).remaining(now()) {
            Ok(left) => left,
            Err(cutoff) => return Release::Unfinished { completing, cutoff },
        };
        if let Some(f) = pending.wait(remaining) {
            return Release::Finished(f);
        }
    }
}

/// Maps `vss-writers` to `hodd_vss::WriterPolicy`.
/// - `strict`: no writer named, every writer must be healthy (`others: Fail`);
/// - `lenient`: unhealthy writers are warnings (`others: Warn`);
/// - a list: those writers (by name, or by class id when the entry parses as a GUID) are
///   required and must be healthy; others are warnings.
pub fn writer_policy(w: &VssWriters) -> WriterPolicy {
    match w {
        VssWriters::Named(WriterPreset::Strict) => WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Fail,
        },
        VssWriters::Named(WriterPreset::Lenient) => WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Warn,
        },
        VssWriters::List(names) => WriterPolicy {
            required: names
                .iter()
                .map(|n| match n.parse::<Guid>() {
                    Ok(g) => WriterSelector::Class(g),
                    Err(_) => WriterSelector::Name(n.clone()),
                })
                .collect(),
            others: OtherWriters::Warn,
        },
    }
}

/// The provider for this platform, or the fake one the test driver's seam selects. The
/// seams were read and checked at process start (a fake mode on Windows is refused there).
pub fn system(seams: &crate::worker::seams::VssSeams) -> Box<dyn Provider> {
    #[cfg(windows)]
    {
        _ = seams;
        Box::new(win::System)
    }
    #[cfg(not(windows))]
    {
        match seams.mode {
            None => Box::new(Unavailable("VSS is only available on Windows".into())),
            Some(mode) => Box::new(fake::Fake {
                mode,
                log: seams.log.clone(),
            }),
        }
    }
}

/// A provider whose every create fails with `message`.
#[cfg(not(windows))]
struct Unavailable(String);

#[cfg(not(windows))]
impl Provider for Unavailable {
    fn create_for(
        &self,
        _: &ValidatedRoots,
        _: &Options,
        _: BelowPartlyPresent,
    ) -> Result<Box<dyn ShadowSet>, Failure> {
        Err(Failure::Other(self.0.clone()))
    }
}

#[cfg(windows)]
mod win {
    //! Unproven until run on Windows.

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use hodd_vss::{BelowPartlyPresent, Finishing, LogUnread, SnapshotOptions, SnapshotSet};

    use super::{Created, Failure, Finished, Options, Pending, Provider, ShadowSet};
    use crate::config::ValidatedRoots;
    use crate::platform::{Wake, wait_for_output};

    pub struct System;

    impl Provider for System {
        fn create_for(
            &self,
            roots: &ValidatedRoots,
            opts: &Options,
            below: BelowPartlyPresent,
        ) -> Result<Box<dyn ShadowSet>, Failure> {
            // The library ends the create at the earlier of this deadline and its own
            // default budget; this wait also ends at a console close.
            let o = SnapshotOptions::new(opts.writers.clone()).with_below_partly_present(below);
            let wake = Arc::new(
                Wake::new()
                    .map_err(|e| Failure::Other(format!("creating VSS readiness event: {e}")))?,
            );
            let notify = Arc::clone(&wake);
            let mut creating = SnapshotSet::start_with_notify(
                roots.as_paths(),
                &o,
                opts.deadline.instant(),
                move || notify.notify(),
            )
            .map_err(|e| Failure::Vss(Box::new(e)))?;
            let set = loop {
                let deadline = opts.deadline.live();
                let now = Instant::now();
                let remaining = match deadline.remaining(now) {
                    Ok(left) => left,
                    // The worker tears the create down.
                    Err(cutoff) => {
                        return Err(Failure::Cut {
                            cutoff,
                            error: creating.abandon().map(Box::new),
                        });
                    }
                };
                match creating.wait(Duration::ZERO) {
                    Ok(Ok(set)) => break set,
                    Ok(Err(e)) => {
                        // The library's own timeout at our deadline is our cutoff.
                        let e = Box::new(e);
                        return Err(match opts.deadline.live().remaining(Instant::now()) {
                            Err(cutoff) => Failure::Cut {
                                cutoff,
                                error: Some(e),
                            },
                            Ok(_) => Failure::Vss(e),
                        });
                    }
                    Err(still) => creating = still,
                }
                let library = creating.deadline().saturating_duration_since(now);
                wait_for_output(&wake, remaining.min(library))
                    .map_err(|e| Failure::Other(format!("waiting for VSS create: {e}")))?;
            };
            // Logged here and not by the consumers: nothing acts on the snapshots themselves.
            for s in &set.created().snapshots {
                log::info!(
                    "{}: shadow copy {} of {} at {}",
                    set.created().label(),
                    s.snapshot_id,
                    s.volume,
                    s.device.display()
                );
            }
            Ok(Box::new(Real { set, wake }))
        }
    }

    struct Real {
        set: SnapshotSet,
        wake: Arc<Wake>,
    }

    impl ShadowSet for Real {
        fn created(&self) -> &Created {
            self.set.created()
        }

        fn complete(self: Box<Self>, deadline: Instant) -> Box<dyn Pending> {
            Box::new(Waiting {
                finishing: Some(self.set.complete(deadline)),
                op: "complete",
                done: Finished::Completed,
                wake: self.wake,
            })
        }

        fn abort(self: Box<Self>) -> Box<dyn Pending> {
            Box::new(Waiting {
                finishing: Some(self.set.abort()),
                op: "abort",
                done: Finished::Aborted,
                wake: self.wake,
            })
        }

        fn leave(self: Box<Self>) {
            self.set.leave();
        }
    }

    /// A library release in flight and how its outcome maps to [`Finished`].
    struct Waiting<T: LogUnread> {
        finishing: Option<Finishing<T>>,
        op: &'static str,
        done: fn(T) -> Finished,
        wake: Arc<Wake>,
    }

    impl<T: LogUnread + Send> Pending for Waiting<T> {
        fn wait(&mut self, timeout: Duration) -> Option<Finished> {
            let finishing = self.finishing.take()?;
            if let Err(e) = wait_for_output(&self.wake, timeout) {
                return Some(Finished::Lost(format!(
                    "{}: waiting for VSS release: {e}",
                    self.op
                )));
            }
            match finishing.wait(Duration::ZERO) {
                Ok(Ok(outcome)) => Some((self.done)(outcome)),
                Ok(Err(e)) => Some(Finished::Lost(format!("{}: {e}", self.op))),
                Err(still) => {
                    self.finishing = Some(still);
                    None
                }
            }
        }
    }
}

/// A set of nothing, for the fake and test providers.
#[cfg(any(test, not(windows)))]
fn empty_set(set_id: Guid) -> Created {
    Created {
        set_id,
        snapshots: Vec::new(),
        map: hodd_vss::path::ShadowMap::default(),
        inventory: Vec::new(),
        writers: Vec::new(),
        findings: Vec::new(),
        drive_warnings: Vec::new(),
        history: hodd_vss::CreateHistory::default(),
    }
}

/// The test driver's fake set (`crate::worker::seams`). The worker reads live files: a
/// Linux root has no drive letter for a real `ShadowMap` to map, and a remapping resolver
/// would be a test-only kind in the production worker protocol. What it proves is the
/// supervisor's side: the modes, `complete` only after commit, `abort` otherwise, the
/// bounded release.
#[cfg(not(windows))]
mod fake {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use hodd_vss::{
        AttemptError, CleanupIssue, CleanupStep, Completion, CreateError, ErrorKind, Guid, HResult,
        Phase, StatusReport, WriterFinding, WriterIdentity, WriterState, WriterStatus,
    };

    use super::{Created, Done, Failure, Finished, Options, Pending, Provider, ShadowSet};
    use crate::protocol::ResolverSpec;
    use crate::worker::seams::{FAKE_VSS_LOG, FakeVssMode};

    pub struct Fake {
        pub mode: FakeVssMode,
        pub log: Option<PathBuf>,
    }

    const SET: Guid = Guid {
        data1: 0xfa4e,
        ..Guid::NIL
    };

    fn writer(phase: Phase, state: WriterState, failure: HResult) -> WriterStatus {
        WriterStatus {
            phase,
            identity: WriterIdentity {
                instance_id: Guid::NIL,
                class_id: Guid::NIL,
                name: "Fake Writer".into(),
            },
            state,
            raw_state: 0,
            failure,
            consistency_unverified: false,
        }
    }

    /// A writer that failed the set, an abort that failed too, and COM security that was
    /// already fixed.
    fn failure() -> CreateError {
        let failed = HResult(-1);
        let mut attempt = AttemptError::new(ErrorKind::Writers {
            phase: Phase::Snapshot,
            findings: vec![WriterFinding::Failed(writer(
                Phase::Snapshot,
                WriterState::FailedAtFreeze,
                failed,
            ))],
        });
        attempt.set_id = Some(SET);
        attempt.cleanup.push(CleanupIssue {
            set_id: SET,
            step: CleanupStep::Abort,
            hr: failed,
        });
        let mut e = CreateError::from(attempt);
        e.history.com_security_fixed = true;
        e
    }

    /// A release that never returns, in real time.
    struct Hung;

    impl Pending for Hung {
        fn wait(&mut self, timeout: Duration) -> Option<Finished> {
            std::thread::sleep(timeout);
            None
        }
    }

    /// Appends `event` to the log. A failure is printed, not swallowed: the test reading
    /// the log then reports a missing event with the reason beside it.
    fn note(log: Option<&Path>, event: &str) {
        let Some(p) = log else { return };
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .and_then(|mut f| writeln!(f, "{event}"));
        if let Err(e) = written {
            log::error!("{FAKE_VSS_LOG}: appending {event} to {}: {e}", p.display());
        }
    }

    impl Provider for Fake {
        fn create_for(
            &self,
            _roots: &crate::config::ValidatedRoots,
            _opts: &Options,
            _below: hodd_vss::BelowPartlyPresent,
        ) -> Result<Box<dyn ShadowSet>, Failure> {
            if self.mode == FakeVssMode::Fail {
                note(self.log.as_deref(), "create-failed");
                return Err(Failure::Vss(Box::new(failure())));
            }
            note(self.log.as_deref(), "create");
            let mut created = super::empty_set(SET);
            created.writers = vec![writer(Phase::Snapshot, WriterState::Stable, HResult::S_OK)];
            // This case carries diagnostics from both sides of the successful
            // backup. A warning on release must not replace the create history.
            if self.mode == FakeVssMode::StatusUnavailable {
                created
                    .history
                    .prior_failures
                    .push(AttemptError::new(ErrorKind::Com {
                        op: "StartSnapshotSet",
                        hr: HResult::SNAPSHOT_SET_IN_PROGRESS,
                    }));
            }
            Ok(Box::new(FakeSet {
                mode: self.mode,
                log: self.log.clone(),
                created,
            }))
        }
    }

    struct FakeSet {
        mode: FakeVssMode,
        log: Option<PathBuf>,
        created: Created,
    }

    impl FakeSet {
        fn finish(&self, event: &str, finished: Finished) -> Box<dyn Pending> {
            note(self.log.as_deref(), event);
            if self.mode == FakeVssMode::Hang {
                return Box::new(Hung);
            }
            if self.mode == FakeVssMode::Lost {
                return Box::new(Done(Some(Finished::Lost(format!(
                    "{event}: {}",
                    ErrorKind::WorkerLost
                )))));
            }
            Box::new(Done(Some(finished)))
        }
    }

    impl ShadowSet for FakeSet {
        fn created(&self) -> &Created {
            &self.created
        }
        fn resolver(&self) -> ResolverSpec {
            ResolverSpec::Live
        }
        fn complete(self: Box<Self>, _deadline: std::time::Instant) -> Box<dyn Pending> {
            let writers = match self.mode {
                FakeVssMode::StatusUnavailable => StatusReport::Unavailable(
                    ErrorKind::Timeout {
                        op: "GatherWriterStatus",
                        cancel: None,
                    }
                    .into(),
                ),
                FakeVssMode::WriterFailed => StatusReport::Collected(vec![writer(
                    Phase::Complete,
                    WriterState::FailedAtBackupComplete,
                    HResult(-1),
                )]),
                _ => StatusReport::NotCollected,
            };
            self.finish(
                "complete",
                Finished::Completed(Completion {
                    set_id: SET,
                    notify: Ok(()),
                    writers,
                    deleted: 1,
                    cleanup: Vec::new(),
                }),
            )
        }
        fn abort(self: Box<Self>) -> Box<dyn Pending> {
            self.finish("abort", Finished::Aborted(Vec::new()))
        }
        fn leave(self: Box<Self>) {}
    }
}

#[cfg(test)]
mod tests {
    use hodd_vss::StatusReport;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Instant;

    use super::*;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<&'static str>>>, Arc<Mutex<Vec<Instant>>>);

    impl Log {
        fn push(&self, e: &'static str) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(e);
        }
        fn deadlines(&self) -> Vec<Instant> {
            self.1
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
        fn get(&self) -> Vec<&'static str> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// A fake monotonic clock that only [`Stalled`] waits move, recording each wait.
    #[derive(Clone)]
    struct FakeClock(Arc<Mutex<ClockState>>);

    struct ClockState {
        now: Instant,
        waits: Vec<Duration>,
        wake: Option<Instant>,
    }

    impl FakeClock {
        fn new(at: Instant) -> Self {
            Self(Arc::new(Mutex::new(ClockState {
                now: at,
                waits: Vec::new(),
                wake: None,
            })))
        }
        fn wake_at(&self, at: Instant) {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).wake = Some(at);
        }
        fn now(&self) -> Instant {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).now
        }
        fn waits(&self) -> Vec<Duration> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waits
                .clone()
        }
    }

    /// A release that never returns. A wait advances the clock to its timeout or wake.
    struct Stalled(FakeClock);

    impl Pending for Stalled {
        fn wait(&mut self, timeout: Duration) -> Option<Finished> {
            let mut state = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
            let until = state.now + timeout;
            match state.wake {
                Some(wake) if wake <= until => {
                    state.now = wake;
                    state.wake = None;
                }
                _ => state.now = until,
            }
            state.waits.push(timeout);
            None
        }
    }

    struct TestSet {
        log: Log,
        /// Set: the release hangs on this clock. Unset: it is over at once.
        hang: Option<FakeClock>,
        resolver: ResolverSpec,
        created: Created,
    }

    impl TestSet {
        fn finish(&self, notified: bool) -> Box<dyn Pending> {
            if let Some(clock) = &self.hang {
                return Box::new(Stalled(clock.clone()));
            }
            Box::new(Done(Some(if notified {
                Finished::Completed(successful_completion())
            } else {
                Finished::Aborted(Vec::new())
            })))
        }
    }

    impl ShadowSet for TestSet {
        fn created(&self) -> &Created {
            &self.created
        }
        fn resolver(&self) -> ResolverSpec {
            self.resolver.clone()
        }
        fn complete(self: Box<Self>, deadline: Instant) -> Box<dyn Pending> {
            self.log.push("complete");
            self.log
                .1
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(deadline);
            self.finish(true)
        }
        fn abort(self: Box<Self>) -> Box<dyn Pending> {
            self.log.push("abort");
            self.finish(false)
        }
        fn leave(self: Box<Self>) {
            self.log.push("leave");
        }
    }

    struct TestProvider {
        log: Log,
        fail: bool,
        /// A root lies below a partly present cloud directory.
        partly_present: bool,
    }

    fn created() -> Created {
        empty_set(Guid::NIL)
    }

    impl Provider for TestProvider {
        fn create_for(
            &self,
            _: &ValidatedRoots,
            _: &Options,
            below: BelowPartlyPresent,
        ) -> Result<Box<dyn ShadowSet>, Failure> {
            self.log.push("create");
            if self.fail || (self.partly_present && below == BelowPartlyPresent::Refuse) {
                return Err(Failure::Other("boom".into()));
            }
            Ok(Box::new(TestSet {
                log: self.log.clone(),
                hang: None,
                resolver: ResolverSpec::Live,
                created: created(),
            }))
        }
    }

    fn opts() -> Options {
        Options {
            writers: writer_policy(&VssWriters::default()),
            deadline: Deadline::never(),
        }
    }

    #[test]
    fn modes() -> Result<(), hodd_source::RootError> {
        let roots = &ValidatedRoots::unchecked(crate::protocol::sample_roots()?);
        let log = Log::default();
        let ok = TestProvider {
            log: log.clone(),
            fail: false,
            partly_present: false,
        };
        let bad = TestProvider {
            log: log.clone(),
            fail: true,
            partly_present: false,
        };
        let below_cloud = TestProvider {
            log: log.clone(),
            fail: false,
            partly_present: true,
        };
        assert!(matches!(
            start(VssMode::Off, &ok, roots, &opts()),
            Start::Off
        ));
        assert!(log.get().is_empty(), "off never creates a set");
        assert!(matches!(
            start(VssMode::Required, &ok, roots, &opts()),
            Start::Shadow(_)
        ));
        assert!(matches!(
            start(VssMode::Required, &bad, roots, &opts()),
            Start::Failed(e) if e.to_string() == "boom"
        ));
        assert!(matches!(
            start(VssMode::Preferred, &ok, roots, &opts()),
            Start::Shadow(_)
        ));
        assert!(matches!(
            start(VssMode::Preferred, &bad, roots, &opts()),
            Start::Fallback(e) if e.to_string() == "boom"
        ));
        // A root the walker cannot read in the shadow: preferred reads it live, required keeps
        // the set for the others.
        assert!(matches!(
            start(VssMode::Preferred, &below_cloud, roots, &opts()),
            Start::Fallback(_)
        ));
        assert!(matches!(
            start(VssMode::Required, &below_cloud, roots, &opts()),
            Start::Shadow(_)
        ));
        Ok(())
    }

    fn wait(t: Instant, bound: Duration) -> Deadline {
        Deadline::after(t, bound)
    }

    #[test]
    fn image_requires_a_shadow_and_only_completes_after_publication() -> anyhow::Result<()> {
        let log = Log::default();
        let set = |resolver| -> Box<dyn ShadowSet> {
            Box::new(TestSet {
                log: log.clone(),
                hang: None,
                resolver,
                created: created(),
            })
        };
        let device = format!(
            "{}HarddiskVolumeShadowCopy7\\",
            hodd_vss::path::SHADOW_DEVICE_NAMESPACE
        );
        let shadow = ResolverSpec::Shadow {
            map: serde_json::from_value(serde_json::json!({
                "roots": [{"drive": 67, "original": [], "volume": 0, "rel": []}],
                "drives": [],
                "volumes": [{
                    "aliases": [],
                    "name": r"\\?\Volume{11111111-0000-0000-0000-000000000000}\"
                        .encode_utf16()
                        .collect::<Vec<_>>(),
                    "device": device.encode_utf16().collect::<Vec<_>>(),
                }]
            }))?,
        };
        assert!(crate::image::export(set(ResolverSpec::Live), |_| panic!("live capture")).is_err());
        assert!(
            crate::image::export(set(shadow.clone()), |_| anyhow::bail!("capture failed")).is_err()
        );
        assert_eq!(
            crate::image::export(set(shadow), |actual| {
                assert_eq!(actual, device);
                log.push("published");
                Ok(())
            })?,
            crate::exit::Exit::Ok
        );
        assert_eq!(log.get(), ["abort", "abort", "published", "complete"]);
        Ok(())
    }

    #[test]
    fn release_completes_only_after_commit() {
        let log = Log::default();
        let set = |hang| -> Box<dyn ShadowSet> {
            Box::new(TestSet {
                log: log.clone(),
                hang,
                resolver: ResolverSpec::Live,
                created: created(),
            })
        };
        // The completion's own budget is the caller's, not anything from the create.
        let t = Instant::now();
        let by = t + Duration::from_secs(5);
        assert!(matches!(
            release(set(None), Finish::Complete { by }, wait(t, Duration::from_secs(5))),
            Release::Finished(f) if f.ok() && matches!(f, Finished::Completed(_))
        ));
        assert_eq!(log.deadlines(), vec![by]);
        assert!(matches!(
            release(set(None), Finish::Abort, wait(t, Duration::from_secs(5))),
            Release::Finished(f) if f.ok() && matches!(f, Finished::Aborted(_))
        ));
        assert_eq!(log.get(), vec!["complete", "abort"]);

        // With no wake, the pending release gets the full timeout.
        let clock = FakeClock::new(t);
        assert!(matches!(
            release_until(
                set(Some(clock.clone())),
                Finish::Abort,
                wait(t, Duration::from_millis(250)),
                || None,
                || clock.now()
            ),
            Release::Unfinished {
                completing: false,
                cutoff: Cutoff::Own
            }
        ));
        assert_eq!(clock.waits(), vec![Duration::from_millis(250)]);
    }

    #[test]
    fn release_never_waits_past_the_run_deadline() {
        let log = Log::default();
        let set = |hang| -> Box<dyn ShadowSet> {
            Box::new(TestSet {
                log: log.clone(),
                hang,
                resolver: ResolverSpec::Live,
                created: created(),
            })
        };
        // A run deadline before the configured timeout ends the wait and names it.
        let t = Instant::now();
        let clock = FakeClock::new(t);
        let run = Deadline::at(t + Duration::from_millis(150), Cutoff::Run);
        let bound = wait(t, Duration::from_secs(60)).min(run);
        assert!(matches!(
            release_until(
                set(Some(clock.clone())),
                Finish::Complete { by: t },
                bound,
                || None,
                || clock.now()
            ),
            Release::Unfinished {
                completing: true,
                cutoff: Cutoff::Run
            }
        ));
        assert_eq!(clock.now(), t + Duration::from_millis(150));
        // An already expired deadline still dispatches the release and waits not at all,
        // even for a release that is already over.
        let expired = Deadline::at(t, Cutoff::Run);
        let clock = FakeClock::new(t);
        for hang in [Some(clock.clone()), None] {
            assert!(matches!(
                release_until(
                    set(hang),
                    Finish::Complete { by: t },
                    expired,
                    || None,
                    || clock.now()
                ),
                Release::Unfinished {
                    cutoff: Cutoff::Run,
                    ..
                }
            ));
        }
        assert_eq!(clock.waits(), Vec::<Duration>::new());
        assert_eq!(log.get(), vec!["complete", "complete", "complete"]);
        // A later run deadline leaves the configured timeout in charge.
        let clock = FakeClock::new(t);
        let bound = wait(t, Duration::from_millis(200))
            .min(Deadline::at(t + Duration::from_secs(60), Cutoff::Run));
        assert!(matches!(
            release_until(
                set(Some(clock.clone())),
                Finish::Abort,
                bound,
                || None,
                || clock.now()
            ),
            Release::Unfinished {
                cutoff: Cutoff::Own,
                ..
            }
        ));
        assert_eq!(clock.now(), t + Duration::from_millis(200));
    }

    #[test]
    fn release_wait_ends_at_a_close_recorded_mid_wait() {
        let t = Instant::now();
        let clock = FakeClock::new(t);
        // The wake arrives 300 ms into the wait and leaves 50 ms of close grace.
        let close_seen = t + Duration::from_millis(300);
        let close_deadline = t + Duration::from_millis(350);
        clock.wake_at(close_seen);
        let close = || (clock.now() >= close_seen).then_some(close_deadline);
        let set = Box::new(TestSet {
            log: Log::default(),
            hang: Some(clock.clone()),
            resolver: ResolverSpec::Live,
            created: created(),
        });
        assert!(matches!(
            release_until(
                set,
                Finish::Complete { by: t },
                wait(t, Duration::from_secs(60)),
                close,
                || clock.now()
            ),
            Release::Unfinished {
                completing: true,
                cutoff: Cutoff::Close
            }
        ));
        assert_eq!(clock.now(), close_deadline);
        assert_eq!(
            clock.waits(),
            [Duration::from_secs(60), Duration::from_millis(50)]
        );
    }

    #[test]
    fn release_close_tie_keeps_the_configured_cutoff() {
        let t = Instant::now();
        let clock = FakeClock::new(t);
        let close_seen = t + Duration::from_millis(300);
        let bound = Duration::from_millis(350);
        clock.wake_at(close_seen);
        let set = Box::new(TestSet {
            log: Log::default(),
            hang: Some(clock.clone()),
            resolver: ResolverSpec::Live,
            created: created(),
        });
        assert!(matches!(
            release_until(
                set,
                Finish::Abort,
                wait(t, bound),
                || (clock.now() >= close_seen).then_some(t + bound),
                || clock.now()
            ),
            Release::Unfinished {
                completing: false,
                cutoff: Cutoff::Own
            }
        ));
        assert_eq!(clock.waits(), [bound, Duration::from_millis(50)]);
    }

    #[test]
    fn release_bound_names_the_configured_timeout() {
        let five = Duration::from_secs(5);
        assert_eq!(release_bound(Cutoff::Own, five), "5s (vss-cleanup-timeout)");
        assert_eq!(release_bound(Cutoff::Run, five), "the run's max-runtime");
        assert_eq!(
            release_bound(Cutoff::Close, five),
            "the console close grace"
        );
    }

    #[test]
    fn writer_policies() {
        let p = writer_policy(&VssWriters::Named(WriterPreset::Strict));
        assert!(p.required.is_empty());
        assert_eq!(p.others, OtherWriters::Fail);
        let p = writer_policy(&VssWriters::Named(WriterPreset::Lenient));
        assert_eq!(p.others, OtherWriters::Warn);
        let p = writer_policy(&VssWriters::List(vec![
            "SqlServerWriter".into(),
            "{a65faa63-5ea8-4ebc-9dbd-a0c4db26912a}".into(),
        ]));
        assert_eq!(p.others, OtherWriters::Warn);
        assert_eq!(
            p.required[0],
            WriterSelector::Name("SqlServerWriter".into())
        );
        assert!(matches!(p.required[1], WriterSelector::Class(_)));
    }

    fn successful_completion() -> Completion {
        Completion {
            set_id: Guid::NIL,
            notify: Ok(()),
            writers: StatusReport::NotCollected,
            deleted: 1,
            cleanup: Vec::new(),
        }
    }

    #[test]
    fn a_release_reports_what_happened() {
        let mut completion = successful_completion();
        completion.writers = StatusReport::Unavailable(hodd_vss::ErrorKind::NoRoots.into());
        let f = Finished::Completed(completion);
        assert!(f.ok() && f.writers().is_empty());
        assert_eq!(f.messages().len(), 1, "{:?}", f.messages());

        let mut completion = successful_completion();
        completion.notify = Err(hodd_vss::ErrorKind::NoRoots.into());
        let f = Finished::Completed(completion);
        assert!(!f.ok());

        let f = Finished::Aborted(vec![CleanupIssue {
            set_id: Guid::NIL,
            step: hodd_vss::CleanupStep::Abort,
            hr: hodd_vss::HResult(-1),
        }]);
        assert!(!f.ok());
        assert_eq!(
            f.messages(),
            [format!(
                "cleanup: AbortBackup failed for VSS snapshot set {}: 0xFFFFFFFF",
                Guid::NIL
            )]
        );

        let f = Finished::Lost("abort: gone".into());
        assert!(!f.ok());
        assert_eq!(f.messages(), ["abort: gone"]);
    }

    /// A create cut by the run's own bound still reports what VSS had said by then.
    #[test]
    fn a_failure_keeps_its_findings_and_details() {
        let error = || {
            let mut e: CreateError = hodd_vss::ErrorKind::Writers {
                phase: hodd_vss::Phase::Prepare,
                findings: vec![WriterFinding::MissingSelector(WriterSelector::Name(
                    "NTDS".into(),
                ))],
            }
            .into();
            e.history.com_security_fixed = true;
            Box::new(e)
        };
        let vss = Failure::Vss(error());
        assert!(
            vss.to_string()
                .contains("required writer `NTDS` not present")
        );
        assert_eq!(vss.findings().len(), 1);
        assert_eq!(vss.details().len(), 1, "{:?}", vss.details());

        let cut = Failure::Cut {
            cutoff: Cutoff::Run,
            error: Some(error()),
        };
        assert_eq!(
            cut.to_string(),
            "the create did not finish within the run's max-runtime"
        );
        assert_eq!(cut.findings().len(), 1);
        assert_eq!(cut.details()[0], vss.to_string());
        assert_eq!(cut.details()[1..], vss.details());
    }
}
