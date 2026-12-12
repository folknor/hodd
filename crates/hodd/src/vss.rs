//! VSS in the supervisor.
//!
//! The supervisor talks to a [`Provider`] / [`ShadowSet`] pair instead of
//! `hodd_vss::SnapshotSet` directly, so the `required | preferred | off` semantics, the
//! complete/abort choice and bounded release are exercised on Linux. Off skips creation,
//! required fails the run on creation failure, and preferred warns and falls back to
//! live reads.
//!
//! - Windows: [`system`] is `hodd_vss::SnapshotSet::for_paths` with
//!   `ComSecurity::LocalRequester` and the configured writer policy.
//! - Elsewhere there is no VSS. [`system`] is a fake driven by `HODD_FAKE_VSS` (unset: VSS
//!   unavailable; `ok`; `fail`; `hang` = complete/abort never return; other values fail),
//!   `HODD_FAKE_VSS_SHADOW` (a directory the first root is read from instead of the live
//!   one) and `HODD_FAKE_VSS_LOG` (a file the fake appends `create`/`complete`/`abort` to).
//!   It exists for the end-to-end tests and is not compiled on Windows.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hodd_vss::{Guid, OtherWriters, Phase, WriterPolicy, WriterSelector};

use crate::config::{VssMode, VssWriters, WriterPreset};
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
    /// Other warnings (retried attempts, skipped volumes, COM security).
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
    /// Writer statuses after `BackupComplete` (empty for abort).
    pub writers: Vec<WriterStatus>,
    pub messages: Vec<String>,
}

/// A live snapshot set.
pub trait ShadowSet: Send {
    fn created(&self) -> &Created;
    /// `BackupComplete`, then delete and release. Call only after the snapshot is committed.
    /// `deadline` (hodd's release watchdog) alone bounds the asynchronous waits; sets
    /// without such waits ignore it.
    fn complete(self: Box<Self>, deadline: Instant) -> Finished;
    /// `AbortBackup`, then delete and release.
    fn abort(self: Box<Self>) -> Finished;
}

// The Linux fake ignores the options.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Options {
    pub writers: WriterPolicy,
    /// Upper bound for the whole create (the run's soft deadline may be closer than
    /// hodd-vss's own default).
    pub timeout: Duration,
}

impl Options {
    /// Use the provider's default create budget.
    pub fn with_default_timeout(writers: WriterPolicy) -> Self {
        // The Windows provider takes the minimum of this cap and the library default.
        Self {
            writers,
            timeout: Duration::MAX,
        }
    }
}

/// Why a set could not be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// The writer findings that failed it, if that was the reason.
    pub findings: Vec<String>,
}

impl Failure {
    #[cfg_attr(windows, allow(dead_code))]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            findings: Vec::new(),
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn from_error(e: &hodd_vss::Error) -> Self {
        Self {
            message: e.to_string(),
            findings: match &e.kind {
                hodd_vss::ErrorKind::Writers { findings, .. } => {
                    findings.iter().map(ToString::to_string).collect()
                }
                _ => Vec::new(),
            },
        }
    }
}

pub trait Provider {
    fn create(&self, roots: &[PathBuf], opts: &Options) -> Result<Box<dyn ShadowSet>, Failure>;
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

pub fn start(mode: VssMode, provider: &dyn Provider, roots: &[PathBuf], opts: &Options) -> Start {
    match mode {
        VssMode::Off => Start::Off,
        VssMode::Required => match provider.create(roots, opts) {
            Ok(s) => Start::Shadow(s),
            Err(e) => Start::Failed(e),
        },
        VssMode::Preferred => match provider.create(roots, opts) {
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
    /// `complete()`/`abort()` did not return before `cutoff`; the helper thread is left
    /// behind and process exit is the backstop.
    Unfinished {
        completing: bool,
        cutoff: Cutoff,
    },
    SpawnFailed(std::io::Error),
}

/// Which deadline ended an unfinished release wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cutoff {
    /// `vss-cleanup-timeout`.
    Timeout,
    /// The run's `max-runtime` deadline, when it came before `vss-cleanup-timeout`.
    RunDeadline,
    /// The console-close deadline, which leaves the rest of the close grace
    /// for the journal and status writes.
    ConsoleClose,
}

/// How often the release wait re-reads the console-close deadline, which a close can set
/// while the wait is under way.
const CLOSE_POLL: Duration = Duration::from_millis(100);

/// Calls `complete()` if the worker reported a committed snapshot, else `abort()`, on a
/// helper thread, waiting at most `timeout`, never past `run_deadline` (a backup's
/// `max-runtime`; `None` for `vss-test`), and no later than the console-close deadline
/// once a close is recorded, even mid-wait. The caller must have stopped and reaped the
/// worker first. One deadline, taken before the helper starts, bounds both the
/// wait here and the completion's own asynchronous waits (it is the completion's whole
/// budget, independent of the create's time-left cap); a close cuts only the wait, and
/// the helper keeps what is left of the process's life. The helper is started even when
/// the deadline has already passed: a completion handed an expired deadline skips
/// `BackupComplete` but still releases the set, and the wait here ends at once.
pub fn release(
    set: Box<dyn ShadowSet>,
    committed: bool,
    timeout: Duration,
    run_deadline: Option<Instant>,
) -> Release {
    release_until(
        set,
        committed,
        timeout,
        run_deadline,
        crate::interrupt::close_deadline,
    )
}

/// [`release`] with the close deadline read through `close`, so tests can close.
fn release_until(
    set: Box<dyn ShadowSet>,
    committed: bool,
    timeout: Duration,
    run_deadline: Option<Instant>,
    close: impl Fn() -> Option<Instant>,
) -> Release {
    let now = Instant::now();
    // An unrepresentable instant (a `Duration::MAX`-like timeout) means "a year from now".
    let watchdog = now
        .checked_add(timeout)
        .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 3600));
    // The configured timeout wins a tie, as it does against a close.
    let (deadline, expiry) = match run_deadline {
        Some(run) if run < watchdog => (run, Cutoff::RunDeadline),
        _ => (watchdog, Cutoff::Timeout),
    };
    let (tx, rx) = mpsc::channel();
    let work = move || {
        let r = if committed {
            set.complete(deadline)
        } else {
            set.abort()
        };
        _ = tx.send(r);
    };
    if let Err(e) = std::thread::Builder::new()
        .name("vss-release".into())
        .spawn(work)
    {
        // Dropping the closure drops the set, signalling abort without waiting for it.
        return Release::SpawnFailed(e);
    }
    let received = loop {
        let now = Instant::now();
        // The configured deadline wins a tie, so a close seen at the same moment does not
        // relabel a wait the timeout already ended.
        if now >= deadline {
            break Err(expiry);
        }
        let mut slice = deadline - now;
        if let Some(c) = close() {
            if now >= c {
                break Err(Cutoff::ConsoleClose);
            }
            slice = slice.min(c - now);
        }
        match rx.recv_timeout(slice.min(CLOSE_POLL)) {
            Ok(f) => break Ok(Some(f)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(None),
        }
    };
    match received {
        Ok(Some(f)) if committed => Release::Completed(f),
        Ok(Some(f)) => Release::Aborted(f),
        Err(cutoff) => Release::Unfinished {
            completing: committed,
            cutoff,
        },
        Ok(None) => {
            let f = Finished {
                ok: false,
                writers: Vec::new(),
                messages: vec!["VSS release thread panicked".into()],
            };
            if committed {
                Release::Completed(f)
            } else {
                Release::Aborted(f)
            }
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

/// The provider for this platform.
pub fn system() -> Box<dyn Provider> {
    #[cfg(windows)]
    {
        Box::new(win::System)
    }
    #[cfg(not(windows))]
    {
        Box::new(fake::FakeSpec::from_env())
    }
}

#[cfg(windows)]
mod win {
    //! Unproven until run on Windows.

    use std::path::PathBuf;
    use std::time::Instant;

    use hodd_vss::{
        ComSecurity, Completion, DeletionOutcome, SnapshotOptions, SnapshotSet, StatusReport,
    };

    use super::{
        Created, Failure, Finished, Options, Provider, ShadowSet, phase_is_creation, writer_status,
    };
    use crate::protocol::ResolverSpec;

    pub struct System;

    impl Provider for System {
        fn create(&self, roots: &[PathBuf], opts: &Options) -> Result<Box<dyn ShadowSet>, Failure> {
            // The library caps the per-operation limit by the create budget itself.
            let o = SnapshotOptions::new(ComSecurity::LocalRequester, opts.writers.clone())
                .with_timeout_cap(opts.timeout);
            let set = SnapshotSet::for_paths(roots, &o).map_err(|e| Failure::from_error(&e))?;
            let mut warnings: Vec<String> = set.warnings().to_vec();
            // The requester logs retries at debug level only; these warnings are where
            // their causes are reported.
            warnings.extend(
                set.prior_failures()
                    .iter()
                    .map(|e| format!("VSS attempt failed and was retried: {e}")),
            );
            warnings.extend(
                set.skipped()
                    .iter()
                    .map(|(v, r)| format!("volume {v} not snapshotted: {r}")),
            );
            let created = Created {
                set_id: Some(set.set_id()),
                resolver: ResolverSpec::Shadow {
                    map: set.map().clone(),
                },
                writers: set
                    .writers()
                    .iter()
                    .filter(|w| phase_is_creation(w.phase))
                    .map(writer_status)
                    .collect(),
                findings: set
                    .writer_warnings()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                warnings,
            };
            for s in set.snapshots() {
                log::info!(
                    "{}: shadow copy {} of {} at {}",
                    created.label(),
                    s.snapshot_id,
                    s.volume,
                    s.device.display()
                );
            }
            Ok(Box::new(Real { set, created }))
        }
    }

    struct Real {
        set: SnapshotSet,
        created: Created,
    }

    impl ShadowSet for Real {
        fn created(&self) -> &Created {
            &self.created
        }

        fn complete(self: Box<Self>, deadline: Instant) -> Finished {
            finished(&self.set.complete(deadline))
        }

        fn abort(self: Box<Self>) -> Finished {
            match self.set.abort() {
                Ok(()) => Finished {
                    ok: true,
                    ..Finished::default()
                },
                Err(e) => Finished {
                    ok: false,
                    writers: Vec::new(),
                    messages: vec![format!("abort: {e}")],
                },
            }
        }
    }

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
            writers,
            messages,
        }
    }
}

#[cfg(not(windows))]
mod fake {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    use super::{Created, Failure, Finished, Options, Provider, ShadowSet};
    use crate::protocol::ResolverSpec;
    use crate::status::WriterStatus;

    #[derive(Clone, Copy)]
    enum Mode {
        Unavailable,
        Ok,
        Fail,
        Hang,
    }

    pub struct FakeSpec {
        mode: Result<Mode, Failure>,
        shadow: Option<PathBuf>,
        log: Option<PathBuf>,
    }

    impl FakeSpec {
        pub fn from_env() -> Self {
            let mode = match std::env::var_os("HODD_FAKE_VSS").as_deref() {
                None => Ok(Mode::Unavailable),
                Some(value) if value == OsStr::new("ok") => Ok(Mode::Ok),
                Some(value) if value == OsStr::new("fail") => Ok(Mode::Fail),
                Some(value) if value == OsStr::new("hang") => Ok(Mode::Hang),
                Some(value) => Err(Failure::new(format!(
                    "invalid HODD_FAKE_VSS value {value:?}; expected ok, fail, or hang"
                ))),
            };
            Self {
                mode,
                shadow: std::env::var_os("HODD_FAKE_VSS_SHADOW").map(PathBuf::from),
                log: std::env::var_os("HODD_FAKE_VSS_LOG").map(PathBuf::from),
            }
        }
    }

    fn note(log: Option<&Path>, event: &str) {
        if let Some(p) = log
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
        {
            _ = writeln!(f, "{event}");
        }
    }

    impl Provider for FakeSpec {
        fn create(
            &self,
            roots: &[PathBuf],
            _opts: &Options,
        ) -> Result<Box<dyn ShadowSet>, Failure> {
            let mode = self.mode.clone()?;
            match mode {
                Mode::Ok | Mode::Hang => {}
                Mode::Fail => {
                    note(self.log.as_deref(), "create-failed");
                    return Err(Failure {
                        message: "fake VSS failure (HODD_FAKE_VSS=fail)".into(),
                        findings: vec!["writer `Fake Writer` failed-at-freeze at snapshot".into()],
                    });
                }
                Mode::Unavailable => return Err(Failure::new("VSS is only available on Windows")),
            }
            note(self.log.as_deref(), "create");
            let maps = roots
                .iter()
                .enumerate()
                .map(|(i, r)| match (&self.shadow, i) {
                    (Some(s), 0) => (r.clone(), s.clone()),
                    _ => (r.clone(), r.clone()),
                })
                .collect();
            Ok(Box::new(Fake {
                hang: matches!(mode, Mode::Hang),
                log: self.log.clone(),
                created: Created {
                    set_id: None,
                    resolver: ResolverSpec::Prefix { maps },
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

    struct Fake {
        hang: bool,
        log: Option<PathBuf>,
        created: Created,
    }

    impl Fake {
        fn finish(&self, event: &str) -> Finished {
            note(self.log.as_deref(), event);
            if self.hang {
                loop {
                    std::thread::park();
                }
            }
            Finished {
                ok: true,
                ..Finished::default()
            }
        }
    }

    impl ShadowSet for Fake {
        fn created(&self) -> &Created {
            &self.created
        }
        fn complete(self: Box<Self>, _deadline: std::time::Instant) -> Finished {
            self.finish("complete")
        }
        fn abort(self: Box<Self>) -> Finished {
            self.finish("abort")
        }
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

    struct TestSet {
        log: Log,
        hang: bool,
        created: Created,
    }

    impl ShadowSet for TestSet {
        fn created(&self) -> &Created {
            &self.created
        }
        fn complete(self: Box<Self>, deadline: Instant) -> Finished {
            self.log.push("complete");
            self.log
                .1
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(deadline);
            if self.hang {
                std::thread::sleep(Duration::from_secs(30));
            }
            Finished {
                ok: true,
                ..Finished::default()
            }
        }
        fn abort(self: Box<Self>) -> Finished {
            self.log.push("abort");
            if self.hang {
                std::thread::sleep(Duration::from_secs(30));
            }
            Finished {
                ok: true,
                ..Finished::default()
            }
        }
    }

    struct TestProvider {
        log: Log,
        fail: bool,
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
        fn create(&self, _: &[PathBuf], _: &Options) -> Result<Box<dyn ShadowSet>, Failure> {
            self.log.push("create");
            if self.fail {
                return Err(Failure::new("boom"));
            }
            Ok(Box::new(TestSet {
                log: self.log.clone(),
                hang: false,
                created: created(),
            }))
        }
    }

    fn opts() -> Options {
        Options {
            writers: writer_policy(&VssWriters::default()),
            timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn modes() {
        let log = Log::default();
        let ok = TestProvider {
            log: log.clone(),
            fail: false,
        };
        let bad = TestProvider {
            log: log.clone(),
            fail: true,
        };
        assert!(matches!(start(VssMode::Off, &ok, &[], &opts()), Start::Off));
        assert!(log.get().is_empty(), "off never creates a set");
        assert!(matches!(
            start(VssMode::Required, &ok, &[], &opts()),
            Start::Shadow(_)
        ));
        assert!(matches!(
            start(VssMode::Required, &bad, &[], &opts()),
            Start::Failed(e) if e.message == "boom"
        ));
        assert!(matches!(
            start(VssMode::Preferred, &ok, &[], &opts()),
            Start::Shadow(_)
        ));
        assert!(matches!(
            start(VssMode::Preferred, &bad, &[], &opts()),
            Start::Fallback(e) if e.message == "boom"
        ));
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
        // The completion's own budget is the release deadline, not anything from the create.
        let before = Instant::now();
        assert!(matches!(
            release(set(false), true, Duration::from_secs(5), None),
            Release::Completed(f) if f.ok
        ));
        let after = Instant::now();
        let deadlines = log.deadlines();
        assert_eq!(deadlines.len(), 1);
        assert!(deadlines[0] >= before + Duration::from_secs(5));
        assert!(deadlines[0] <= after + Duration::from_secs(5));
        assert!(matches!(
            release(set(false), false, Duration::from_secs(5), None),
            Release::Aborted(f) if f.ok
        ));
        assert_eq!(log.get(), vec!["complete", "abort"]);

        let t = Instant::now();
        assert!(matches!(
            release(set(true), false, Duration::from_millis(200), None),
            Release::Unfinished {
                completing: false,
                cutoff: Cutoff::Timeout
            }
        ));
        assert!(t.elapsed() < Duration::from_secs(5), "bounded");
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
        // A run deadline before the watchdog is the completion's budget and ends the wait.
        let t = Instant::now();
        let run = t + Duration::from_millis(200);
        assert!(matches!(
            release(set(true), true, Duration::from_secs(60), Some(run)),
            Release::Unfinished {
                completing: true,
                cutoff: Cutoff::RunDeadline
            }
        ));
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "ended at the run deadline"
        );
        let waited = Instant::now();
        while log.deadlines().is_empty() && waited.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(log.deadlines(), vec![run]);
        // An already expired run deadline still dispatches the release.
        assert!(matches!(
            release(set(false), true, Duration::from_secs(60), Some(t)),
            Release::Completed(_)
                | Release::Unfinished {
                    cutoff: Cutoff::RunDeadline,
                    ..
                }
        ));
        // The wait may end before the helper runs; give it time to record its deadline.
        let waited = Instant::now();
        while log.deadlines().len() < 2 && waited.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(log.deadlines(), vec![run, t]);
        // A later run deadline leaves the watchdog in charge.
        let t = Instant::now();
        assert!(matches!(
            release(
                set(true),
                false,
                Duration::from_millis(200),
                Some(t + Duration::from_secs(60))
            ),
            Release::Unfinished {
                cutoff: Cutoff::Timeout,
                ..
            }
        ));
    }

    #[test]
    fn release_wait_ends_at_a_close_recorded_mid_wait() {
        let set = Box::new(TestSet {
            log: Log::default(),
            hang: true,
            created: created(),
        });
        let t = Instant::now();
        // The close lands 300 ms into a wait the timeout would hold for a minute.
        let close = move || {
            (t.elapsed() >= Duration::from_millis(300)).then(|| t + Duration::from_millis(500))
        };
        assert!(matches!(
            release_until(set, true, Duration::from_secs(60), None, close),
            Release::Unfinished {
                completing: true,
                cutoff: Cutoff::ConsoleClose
            }
        ));
        assert!(t.elapsed() < Duration::from_secs(5), "ended at the close");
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
