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

use std::time::{Duration, Instant};

use hodd_vss::{
    BelowPartlyPresent, Completion, DeletionOutcome, Guid, OtherWriters, Phase, StatusReport,
    WriterFinding, WriterPolicy, WriterSelector, path::ShadowMap,
};

use crate::config::{ValidatedRoots, VssMode, VssWriters, WriterPreset};
use crate::deadline::{Cutoff, Deadline};
use crate::protocol::ResolverSpec;
use crate::status::WriterStatus;

/// What a created set offers the run.
#[derive(Debug, Clone)]
pub struct Created {
    /// Windows snapshot-set id. The fake provider has no VSS set.
    pub set_id: Option<Guid>,
    /// Sent to the worker in the job.
    pub resolver: ResolverSpec,
    /// Writer statuses after Prepare and Snapshot.
    pub writers: Vec<WriterStatus>,
    /// Non-fatal writer findings under the policy (`consistency_unverified`).
    pub findings: Vec<String>,
    /// Other warnings (retried attempts, COM security).
    pub warnings: Vec<String>,
}

impl Created {
    pub fn label(&self) -> String {
        match self.set_id {
            Some(id) => format!("VSS snapshot set {id}"),
            None => "VSS snapshot set".into(),
        }
    }
}

/// Outcome of `complete()` / `abort()`.
#[derive(Debug, Clone, Default)]
pub struct Finished {
    /// Everything succeeded (notification, deletion, no cleanup issue).
    pub ok: bool,
    /// `BackupComplete` was confirmed delivered to the writers (never, for an abort).
    pub notified: bool,
    /// Writer statuses after `BackupComplete` (empty for abort).
    pub writers: Vec<WriterStatus>,
    pub messages: Vec<String>,
}

/// A live snapshot set. `complete` and `abort` start the release and return at once; the
/// caller decides how long to wait ([`release`]). Nothing joins the thread doing the work.
pub trait ShadowSet: Send {
    fn created(&self) -> &Created;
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

/// Why a set could not be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// The writer findings that failed it, if that was the reason.
    pub findings: Vec<String>,
    /// The caller's bound that ended the create wait (a deadline in [`Options`], or a
    /// console close), as opposed to a failure of VSS itself.
    pub cutoff: Option<Cutoff>,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            findings: Vec::new(),
            cutoff: None,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn from_error(e: &hodd_vss::Error) -> Self {
        Self {
            message: match &e.kind {
                hodd_vss::ErrorKind::RootBelowPartlyPresent { .. } => format!(
                    "{e}. A preferred backup falls back to live files. A required backup uses the shadow copy and reports the root as an error."
                ),
                _ => e.to_string(),
            },
            findings: match &e.kind {
                hodd_vss::ErrorKind::Writers { findings, .. } => {
                    findings.iter().map(ToString::to_string).collect()
                }
                _ => Vec::new(),
            },
            cutoff: None,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn cut(cutoff: Cutoff) -> Self {
        Self {
            message: format!("the create did not finish within {cutoff}"),
            findings: Vec::new(),
            cutoff: Some(cutoff),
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
    Completed(Finished),
    Aborted(Finished),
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
            return if completing {
                Release::Completed(f)
            } else {
                Release::Aborted(f)
            };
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

#[cfg_attr(not(windows), allow(dead_code))]
pub fn writer_status(s: &hodd_vss::WriterStatus) -> WriterStatus {
    WriterStatus {
        name: s.identity.name.clone(),
        state: s.state.to_string(),
        phase: Some(s.phase.to_string()),
        failure: (!s.failure.is_ok()).then(|| s.failure.to_string()),
        consistency_unverified: s.consistency_unverified,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn phase_is_creation(p: Phase) -> bool {
    matches!(p, Phase::Prepare | Phase::Snapshot)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn created_from_snapshot(
    set_id: Guid,
    map: &ShadowMap,
    writers: &[hodd_vss::WriterStatus],
    writer_warnings: &[WriterFinding],
    warnings: &[String],
    prior_failures: &[hodd_vss::Error],
) -> Created {
    let mut warnings = warnings.to_vec();
    // The requester logs retries at debug level only; these warnings report their causes.
    warnings.extend(
        prior_failures
            .iter()
            .map(|e| format!("VSS attempt failed and was retried: {e}")),
    );
    Created {
        set_id: Some(set_id),
        resolver: ResolverSpec::Shadow { map: map.clone() },
        writers: writers
            .iter()
            .filter(|w| phase_is_creation(w.phase))
            .map(writer_status)
            .collect(),
        findings: writer_warnings.iter().map(ToString::to_string).collect(),
        warnings,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn finish_complete(outcome: Result<Completion, hodd_vss::Error>) -> Finished {
    match outcome {
        Ok(c) => finished(&c),
        Err(e) => release_failure("complete", &e),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn finish_abort(outcome: Result<Result<(), hodd_vss::Error>, hodd_vss::Error>) -> Finished {
    match outcome {
        Ok(Ok(())) => Finished {
            ok: true,
            ..Finished::default()
        },
        Ok(Err(e)) | Err(e) => release_failure("abort", &e),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn release_failure(op: &str, e: &hodd_vss::Error) -> Finished {
    Finished {
        messages: vec![format!("{op}: {e}")],
        ..Finished::default()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn finished(c: &Completion) -> Finished {
    let mut messages = Vec::new();
    if let Err(e) = &c.notify {
        messages.push(format!("BackupComplete: {e}"));
    }
    let writers = match &c.writers {
        StatusReport::Collected(w) => w.iter().map(writer_status).collect(),
        report @ StatusReport::Unavailable(_) => {
            messages.push(format!("after BackupComplete: {report}"));
            Vec::new()
        }
        StatusReport::NotCollected => Vec::new(),
    };
    let deleted = match &c.deletion {
        DeletionOutcome::Deleted { .. } => true,
        // The DeleteSnapshots cleanup issue below carries the hr, the count and the
        // first undeleted id; rendering them here too would say it twice.
        DeletionOutcome::Partial { .. } => false,
        DeletionOutcome::NotAttempted => {
            messages.push(c.deletion.to_string());
            false
        }
    };
    messages.extend(c.cleanup.iter().map(|i| format!("cleanup: {i}")));
    Finished {
        ok: c.notify.is_ok() && deleted && c.cleanup.is_empty(),
        notified: c.notify.is_ok(),
        writers,
        messages,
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
        Err(Failure::new(self.0.clone()))
    }
}

#[cfg(windows)]
mod win {
    //! Unproven until run on Windows.

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use hodd_vss::{BelowPartlyPresent, Finishing, SnapshotOptions, SnapshotSet};

    use super::{
        Created, Failure, Finished, Options, Pending, Provider, ShadowSet, created_from_snapshot,
        finish_abort, finish_complete,
    };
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
                    .map_err(|e| Failure::new(format!("creating VSS readiness event: {e}")))?,
            );
            let notify = Arc::clone(&wake);
            let mut creating = SnapshotSet::start_with_notify(
                roots.as_paths(),
                &o,
                opts.deadline.instant(),
                move || notify.notify(),
            )
            .map_err(|e| Failure::from_error(&e))?;
            let set = loop {
                let deadline = opts.deadline.live();
                let now = Instant::now();
                // Dropping `creating` abandons the create; the worker tears it down.
                let remaining = deadline.remaining(now).map_err(Failure::cut)?;
                match creating.wait(Duration::ZERO) {
                    Ok(Ok(set)) => break set,
                    Ok(Err(e)) => {
                        // The library's own timeout at our deadline is our cutoff.
                        return Err(match opts.deadline.live().remaining(Instant::now()) {
                            Err(cutoff) => Failure::cut(cutoff),
                            Ok(_) => Failure::from_error(&e),
                        });
                    }
                    Err(still) => creating = still,
                }
                let library = creating.deadline().saturating_duration_since(now);
                wait_for_output(&wake, remaining.min(library))
                    .map_err(|e| Failure::new(format!("waiting for VSS create: {e}")))?;
            };
            let created = created_from_snapshot(
                set.set_id(),
                set.map(),
                set.writers(),
                set.writer_warnings(),
                set.warnings(),
                set.prior_failures(),
            );
            for s in set.snapshots() {
                log::info!(
                    "{}: shadow copy {} of {} at {}",
                    created.label(),
                    s.snapshot_id,
                    s.volume,
                    s.device.display()
                );
            }
            Ok(Box::new(Real { set, created, wake }))
        }
    }

    struct Real {
        set: SnapshotSet,
        created: Created,
        wake: Arc<Wake>,
    }

    impl ShadowSet for Real {
        fn created(&self) -> &Created {
            &self.created
        }

        fn complete(self: Box<Self>, deadline: Instant) -> Box<dyn Pending> {
            Box::new(Waiting {
                finishing: Some(self.set.complete(deadline)),
                done: finish_complete,
                wake: self.wake,
            })
        }

        fn abort(self: Box<Self>) -> Box<dyn Pending> {
            Box::new(Waiting {
                finishing: Some(self.set.abort()),
                done: finish_abort,
                wake: self.wake,
            })
        }

        fn leave(self: Box<Self>) {
            self.set.leave();
        }
    }

    /// A library release in flight and how its outcome maps to [`Finished`].
    struct Waiting<T, F> {
        finishing: Option<Finishing<T>>,
        done: F,
        wake: Arc<Wake>,
    }

    impl<T: Send, F: Fn(Result<T, hodd_vss::Error>) -> Finished + Send> Pending for Waiting<T, F> {
        fn wait(&mut self, timeout: Duration) -> Option<Finished> {
            let finishing = self.finishing.take()?;
            if let Err(e) = wait_for_output(&self.wake, timeout) {
                return Some(Finished {
                    messages: vec![format!("waiting for VSS release: {e}")],
                    ..Finished::default()
                });
            }
            match finishing.wait(Duration::ZERO) {
                Ok(outcome) => Some((self.done)(outcome)),
                Err(still) => {
                    self.finishing = Some(still);
                    None
                }
            }
        }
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

    use super::{Created, Done, Failure, Finished, Options, Pending, Provider, ShadowSet};
    use crate::protocol::ResolverSpec;
    use crate::status::WriterStatus;
    use crate::worker::seams::{FAKE_VSS, FAKE_VSS_LOG, FakeVssMode};

    pub struct Fake {
        pub mode: FakeVssMode,
        pub log: Option<PathBuf>,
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
                return Err(Failure {
                    message: format!("fake VSS failure ({FAKE_VSS}=fail)"),
                    findings: vec!["writer `Fake Writer` failed-at-freeze at snapshot".into()],
                    cutoff: None,
                });
            }
            note(self.log.as_deref(), "create");
            Ok(Box::new(FakeSet {
                hang: self.mode == FakeVssMode::Hang,
                log: self.log.clone(),
                created: Created {
                    set_id: None,
                    resolver: ResolverSpec::Live,
                    writers: vec![WriterStatus {
                        name: "Fake Writer".into(),
                        state: "stable".into(),
                        phase: Some("snapshot".into()),
                        failure: None,
                        consistency_unverified: false,
                    }],
                    findings: Vec::new(),
                    warnings: Vec::new(),
                },
            }))
        }
    }

    struct FakeSet {
        hang: bool,
        log: Option<PathBuf>,
        created: Created,
    }

    impl FakeSet {
        fn finish(&self, event: &str, notified: bool) -> Box<dyn Pending> {
            note(self.log.as_deref(), event);
            if self.hang {
                return Box::new(Hung);
            }
            Box::new(Done(Some(Finished {
                ok: true,
                notified,
                ..Finished::default()
            })))
        }
    }

    impl ShadowSet for FakeSet {
        fn created(&self) -> &Created {
            &self.created
        }
        fn complete(self: Box<Self>, _deadline: std::time::Instant) -> Box<dyn Pending> {
            self.finish("complete", true)
        }
        fn abort(self: Box<Self>) -> Box<dyn Pending> {
            self.finish("abort", false)
        }
        fn leave(self: Box<Self>) {}
    }
}

#[cfg(test)]
mod tests {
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
        created: Created,
    }

    impl TestSet {
        fn finish(&self, notified: bool) -> Box<dyn Pending> {
            if let Some(clock) = &self.hang {
                return Box::new(Stalled(clock.clone()));
            }
            Box::new(Done(Some(Finished {
                ok: true,
                notified,
                ..Finished::default()
            })))
        }
    }

    impl ShadowSet for TestSet {
        fn created(&self) -> &Created {
            &self.created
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
        Created {
            set_id: None,
            resolver: ResolverSpec::Live,
            writers: Vec::new(),
            findings: Vec::new(),
            warnings: Vec::new(),
        }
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
                return Err(Failure::new("boom"));
            }
            Ok(Box::new(TestSet {
                log: self.log.clone(),
                hang: None,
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
            Start::Failed(e) if e.message == "boom"
        ));
        assert!(matches!(
            start(VssMode::Preferred, &ok, roots, &opts()),
            Start::Shadow(_)
        ));
        assert!(matches!(
            start(VssMode::Preferred, &bad, roots, &opts()),
            Start::Fallback(e) if e.message == "boom"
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
                created: Created {
                    resolver,
                    ..created()
                },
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
                created: created(),
            })
        };
        // The completion's own budget is the caller's, not anything from the create.
        let t = Instant::now();
        let by = t + Duration::from_secs(5);
        assert!(matches!(
            release(set(None), Finish::Complete { by }, wait(t, Duration::from_secs(5))),
            Release::Completed(f) if f.ok && f.notified
        ));
        assert_eq!(log.deadlines(), vec![by]);
        assert!(matches!(
            release(set(None), Finish::Abort, wait(t, Duration::from_secs(5))),
            Release::Aborted(f) if f.ok && !f.notified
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

    #[test]
    fn writer_state_names_in_status_json() -> anyhow::Result<()> {
        use hodd_vss::WriterState::*;

        let cases = [
            (Unknown, "unknown"),
            (Stable, "stable"),
            (WaitingForFreeze, "waiting-for-freeze"),
            (WaitingForThaw, "waiting-for-thaw"),
            (WaitingForPostSnapshot, "waiting-for-post-snapshot"),
            (WaitingForBackupComplete, "waiting-for-backup-complete"),
            (FailedAtIdentify, "failed-at-identify"),
            (FailedAtPrepareBackup, "failed-at-prepare-backup"),
            (FailedAtPrepareSnapshot, "failed-at-prepare-snapshot"),
            (FailedAtFreeze, "failed-at-freeze"),
            (FailedAtThaw, "failed-at-thaw"),
            (FailedAtPostSnapshot, "failed-at-post-snapshot"),
            (FailedAtBackupComplete, "failed-at-backup-complete"),
            (FailedAtPreRestore, "failed-at-pre-restore"),
            (FailedAtPostRestore, "failed-at-post-restore"),
            (FailedAtBackupShutdown, "failed-at-backup-shutdown"),
            (Other(42), "other(42)"),
            (Other(-1), "other(-1)"),
        ];
        for (state, name) in cases {
            let status = writer_status(&hodd_vss::WriterStatus {
                phase: Phase::Snapshot,
                identity: hodd_vss::WriterIdentity {
                    instance_id: Guid::NIL,
                    class_id: Guid::NIL,
                    name: "Test Writer".into(),
                },
                state,
                raw_state: 0,
                failure: hodd_vss::HResult::S_OK,
                consistency_unverified: false,
            });
            assert_eq!(serde_json::to_value(status)?["state"], name);
        }
        Ok(())
    }

    fn reported_writer(phase: Phase) -> hodd_vss::WriterStatus {
        hodd_vss::WriterStatus {
            phase,
            identity: hodd_vss::WriterIdentity {
                instance_id: Guid::NIL,
                class_id: Guid::NIL,
                name: "Test Writer".into(),
            },
            state: hodd_vss::WriterState::FailedAtFreeze,
            raw_state: 9,
            failure: hodd_vss::HResult(-1),
            consistency_unverified: true,
        }
    }

    fn snapshot_error() -> hodd_vss::Error {
        hodd_vss::Error::new(hodd_vss::ErrorKind::NoRoots)
    }

    fn successful_completion() -> Completion {
        Completion {
            notify: Ok(()),
            writers: StatusReport::NotCollected,
            deletion: DeletionOutcome::Deleted { deleted: 1 },
            cleanup: Vec::new(),
        }
    }

    #[test]
    fn created_status_filters_writers_and_orders_warnings() {
        let map = ShadowMap::default();
        let created = created_from_snapshot(
            Guid::NIL,
            &map,
            &[
                reported_writer(Phase::Inventory),
                reported_writer(Phase::Prepare),
                reported_writer(Phase::Snapshot),
                reported_writer(Phase::Complete),
            ],
            &[WriterFinding::MissingSelector(WriterSelector::Name(
                "NTDS".into(),
            ))],
            &["requester warning".into()],
            &[snapshot_error()],
        );

        assert_eq!(created.set_id, Some(Guid::NIL));
        assert!(matches!(created.resolver, ResolverSpec::Shadow { map: actual } if actual == map));
        assert_eq!(
            created.writers,
            [
                writer_status(&reported_writer(Phase::Prepare)),
                writer_status(&reported_writer(Phase::Snapshot)),
            ]
        );
        assert_eq!(created.findings, ["required writer `NTDS` not present"]);
        assert_eq!(
            created.warnings,
            [
                "requester warning",
                "VSS attempt failed and was retried: at least one source root is required",
            ]
        );
    }

    #[test]
    fn completion_status_maps_deletion_and_cleanup() {
        let mut completion = successful_completion();
        let result = finished(&completion);
        assert!(result.ok && result.notified);
        assert!(result.writers.is_empty());
        assert!(result.messages.is_empty());

        let hr = hodd_vss::HResult(-1);
        completion.deletion = DeletionOutcome::Partial {
            hr,
            deleted: 1,
            first_undeleted: Some(Guid::NIL),
        };
        let result = finished(&completion);
        assert!(!result.ok && result.notified);
        assert!(result.messages.is_empty());

        completion.cleanup.push(hodd_vss::CleanupIssue {
            op: "DeleteSnapshots",
            hr,
            detail: Some(format!("deleted 1, first undeleted {}", Guid::NIL)),
        });
        let result = finished(&completion);
        assert!(!result.ok && result.notified);
        assert_eq!(
            result.messages,
            [format!(
                "cleanup: DeleteSnapshots failed: 0xFFFFFFFF (deleted 1, first undeleted {})",
                Guid::NIL
            )]
        );

        completion.deletion = DeletionOutcome::Deleted { deleted: 1 };
        assert!(!finished(&completion).ok);

        completion.cleanup.clear();
        completion.deletion = DeletionOutcome::NotAttempted;
        let result = finished(&completion);
        assert!(!result.ok && result.notified);
        assert_eq!(result.messages, ["shadow copy deletion not attempted"]);
    }

    #[test]
    fn completion_status_maps_notification_and_writer_reports() {
        let mut completion = successful_completion();
        completion.writers = StatusReport::Collected(vec![reported_writer(Phase::Complete)]);
        let result = finished(&completion);
        assert!(result.ok && result.notified);
        assert_eq!(
            result.writers,
            [WriterStatus {
                name: "Test Writer".into(),
                state: "failed-at-freeze".into(),
                phase: Some("complete".into()),
                failure: Some("0xFFFFFFFF".into()),
                consistency_unverified: true,
            }]
        );
        assert!(result.messages.is_empty());

        completion.writers = StatusReport::Unavailable(snapshot_error());
        let result = finished(&completion);
        assert!(result.ok && result.notified);
        assert!(result.writers.is_empty());
        assert_eq!(
            result.messages,
            [
                "after BackupComplete: writer status unavailable: at least one source root is required"
            ]
        );

        completion.writers = StatusReport::NotCollected;
        completion.notify = Err(snapshot_error());
        let result = finish_complete(Ok(completion));
        assert!(!result.ok && !result.notified);
        assert!(result.writers.is_empty());
        assert_eq!(
            result.messages,
            ["BackupComplete: at least one source root is required"]
        );
    }

    #[test]
    fn release_status_maps_abort_and_lost_completion() {
        let result = finish_abort(Ok(Ok(())));
        assert!(result.ok && !result.notified);
        assert!(result.writers.is_empty());
        assert!(result.messages.is_empty());

        for outcome in [Ok(Err(snapshot_error())), Err(snapshot_error())] {
            let result = finish_abort(outcome);
            assert!(!result.ok && !result.notified);
            assert!(result.writers.is_empty());
            assert_eq!(
                result.messages,
                ["abort: at least one source root is required"]
            );
        }

        let result = finish_complete(Err(snapshot_error()));
        assert!(!result.ok && !result.notified);
        assert!(result.writers.is_empty());
        assert_eq!(
            result.messages,
            ["complete: at least one source root is required"]
        );
    }

    #[test]
    fn writer_error_names_the_missing_writer() {
        use hodd_vss::WriterFinding;

        let f = WriterFinding::MissingSelector(WriterSelector::Name("NTDS".into()));
        assert_eq!(f.to_string(), "required writer `NTDS` not present");
        let e = hodd_vss::Error::new(hodd_vss::ErrorKind::Writers {
            phase: Phase::Prepare,
            findings: vec![f],
        });
        assert!(
            e.kind
                .to_string()
                .contains("required writer `NTDS` not present")
        );
        let fail = Failure::from_error(&e);
        assert_eq!(fail.findings, vec!["required writer `NTDS` not present"]);
    }
}
