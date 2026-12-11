//! VSS in the supervisor (docs/design.md §6.2 steps 4, 7, 8).
//!
//! The supervisor talks to a [`Provider`] / [`ShadowSet`] pair instead of
//! `hodd_vss::SnapshotSet` directly, so the `required | preferred | off` semantics, the
//! complete/abort choice and the bounded release are pure and tested on Linux:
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

use hodd_vss::{
    Guid, OtherWriters, Phase, WriterFinding, WriterPolicy, WriterSelector, WriterState,
};

use crate::config::{VssMode, VssWriters, WriterPreset};
use crate::protocol::ResolverSpec;
use crate::status::WriterStatus;

/// What a created set offers the run.
#[derive(Debug, Clone)]
pub struct Created {
    /// Sent to the worker in the job.
    pub resolver: ResolverSpec,
    /// Writer statuses after Prepare and Snapshot.
    pub writers: Vec<WriterStatus>,
    /// Non-fatal writer findings under the policy (`consistency_unverified`).
    pub findings: Vec<String>,
    /// Other warnings (retried attempts, skipped volumes, COM security).
    pub warnings: Vec<String>,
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
    fn complete(self: Box<Self>) -> Finished;
    /// [`complete`](Self::complete) with its asynchronous waits also bounded by `deadline`
    /// (hodd's release watchdog). Sets without such a budget just complete.
    fn complete_by(self: Box<Self>, deadline: Instant) -> Finished {
        _ = deadline;
        self.complete()
    }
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
            message: error_text(e),
            findings: match &e.kind {
                hodd_vss::ErrorKind::Writers { findings, .. } => {
                    findings.iter().map(finding_text).collect()
                }
                _ => Vec::new(),
            },
        }
    }
}

pub trait Provider {
    fn create(&self, roots: &[PathBuf], opts: &Options) -> Result<Box<dyn ShadowSet>, Failure>;
}

/// Step 4: what the run reads from.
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

/// Step 8 result.
#[derive(Debug)]
pub enum Release {
    Completed(Finished),
    Aborted(Finished),
    /// `complete()`/`abort()` did not return within `vss-cleanup-timeout`; the helper
    /// thread is left behind and process exit is the backstop.
    Unfinished {
        completing: bool,
    },
}

/// Step 8: `complete()` if the worker reported a committed snapshot, else `abort()`, on a
/// helper thread, waiting at most `timeout`. The caller must have stopped and reaped the
/// worker first (step 7). One deadline, taken before the helper starts, bounds both the
/// wait here and the completion's own asynchronous waits.
pub fn release(set: Box<dyn ShadowSet>, committed: bool, timeout: Duration) -> Release {
    let now = Instant::now();
    // An unrepresentable instant (a `Duration::MAX`-like timeout) means "a year from now".
    let deadline = now
        .checked_add(timeout)
        .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 3600));
    let (tx, rx) = mpsc::channel();
    let work = move || {
        let r = if committed {
            set.complete_by(deadline)
        } else {
            set.abort()
        };
        _ = tx.send(r);
    };
    if let Err(e) = std::thread::Builder::new()
        .name("vss-release".into())
        .spawn(work)
    {
        // Cannot happen in practice; without a thread there is no bound either.
        log::error!("cannot start the VSS release thread: {e}");
        return Release::Unfinished {
            completing: committed,
        };
    }
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(f) if committed => Release::Completed(f),
        Ok(f) => Release::Aborted(f),
        Err(mpsc::RecvTimeoutError::Timeout) => Release::Unfinished {
            completing: committed,
        },
        Err(mpsc::RecvTimeoutError::Disconnected) => {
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

/// `vss-writers` → `hodd_vss::WriterPolicy` (design §4):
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

/// `WaitingForBackupComplete` → `waiting-for-backup-complete`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn state_name(s: WriterState) -> String {
    if let WriterState::Other(v) = s {
        return format!("other({v})");
    }
    let mut out = String::new();
    for (i, c) in format!("{s:?}").chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn writer_status(s: &hodd_vss::WriterStatus) -> WriterStatus {
    WriterStatus {
        name: s.identity.name.clone(),
        state: state_name(s.state),
        phase: Some(s.phase.to_string()),
        failure: (!s.failure.is_ok()).then(|| s.failure.to_string()),
        consistency_unverified: s.consistency_unverified,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn selector_text(s: &WriterSelector) -> String {
    match s {
        WriterSelector::Class(g) => format!("class {g}"),
        WriterSelector::Name(n) => format!("`{n}`"),
    }
}

/// One line per writer finding, for status.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn finding_text(f: &WriterFinding) -> String {
    match f {
        WriterFinding::MissingSelector(s) => {
            format!("required writer {} not present", selector_text(s))
        }
        WriterFinding::MissingInstance { identity, phase } => {
            format!("writer `{}` missing from the {phase} status", identity.name)
        }
        WriterFinding::Failed(s) => format!(
            "writer `{}` {} at {} (failure {})",
            s.identity.name,
            state_name(s.state),
            s.phase,
            s.failure
        ),
        WriterFinding::StatusUnavailable { phase, error } => {
            format!("writer status unavailable at {phase}: {error}")
        }
    }
}

/// Full text of a hodd-vss error: kind, writer findings, cleanup issues, earlier attempts.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn error_text(e: &hodd_vss::Error) -> String {
    let mut s = e.to_string();
    if let hodd_vss::ErrorKind::Writers { findings, .. } = &e.kind {
        for f in findings {
            s.push_str("; ");
            s.push_str(&finding_text(f));
        }
    }
    for c in &e.cleanup {
        s.push_str(&format!("; cleanup: {c}"));
    }
    for p in &e.prior_failures {
        s.push_str(&format!("; earlier attempt: {p}"));
    }
    s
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
        Created, Failure, Finished, Options, Provider, ShadowSet, error_text, finding_text,
        phase_is_creation, writer_status,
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
            warnings.extend(
                set.prior_failures()
                    .iter()
                    .map(|e| format!("VSS attempt failed and was retried: {}", error_text(e))),
            );
            warnings.extend(
                set.skipped()
                    .iter()
                    .map(|(v, r)| format!("volume {v} not snapshotted: {r:?}")),
            );
            let created = Created {
                resolver: ResolverSpec::Shadow {
                    map: set.map().clone(),
                },
                writers: set
                    .writers()
                    .iter()
                    .filter(|w| phase_is_creation(w.phase))
                    .map(writer_status)
                    .collect(),
                findings: set.writer_warnings().iter().map(finding_text).collect(),
                warnings,
            };
            for s in set.snapshots() {
                log::info!(
                    "shadow copy {} of {} at {}",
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

        fn complete(self: Box<Self>) -> Finished {
            finished(self.set.complete())
        }

        fn complete_by(self: Box<Self>, deadline: Instant) -> Finished {
            finished(self.set.complete_by(deadline))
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
                    messages: vec![format!("abort: {}", error_text(&e))],
                },
            }
        }
    }

    fn finished(c: Completion) -> Finished {
        let mut messages = Vec::new();
        if let Err(e) = &c.notify {
            messages.push(format!("BackupComplete: {}", error_text(e)));
        }
        let writers = match &c.writers {
            StatusReport::Collected(w) => w.iter().map(writer_status).collect(),
            StatusReport::Unavailable(e) => {
                messages.push(format!(
                    "writer status after BackupComplete unavailable: {}",
                    error_text(e)
                ));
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
                messages.push("shadow copy deletion not attempted".into());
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
        fn complete(self: Box<Self>) -> Finished {
            self.finish("complete")
        }
        fn abort(self: Box<Self>) -> Finished {
            self.finish("abort")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<&'static str>>>);

    impl Log {
        fn push(&self, e: &'static str) {
            self.0.lock().unwrap().push(e);
        }
        fn get(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().clone()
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
        fn complete(self: Box<Self>) -> Finished {
            self.log.push("complete");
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
        assert!(matches!(
            release(set(false), true, Duration::from_secs(5)),
            Release::Completed(f) if f.ok
        ));
        assert!(matches!(
            release(set(false), false, Duration::from_secs(5)),
            Release::Aborted(f) if f.ok
        ));
        assert_eq!(log.get(), vec!["complete", "abort"]);

        let t = Instant::now();
        assert!(matches!(
            release(set(true), false, Duration::from_millis(200)),
            Release::Unfinished { completing: false }
        ));
        assert!(t.elapsed() < Duration::from_secs(5), "bounded");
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
    fn names_and_findings() {
        assert_eq!(
            state_name(WriterState::WaitingForBackupComplete),
            "waiting-for-backup-complete"
        );
        assert_eq!(state_name(WriterState::Stable), "stable");
        assert_eq!(state_name(WriterState::Other(42)), "other(42)");
        let f = WriterFinding::MissingSelector(WriterSelector::Name("NTDS".into()));
        assert_eq!(finding_text(&f), "required writer `NTDS` not present");
        let e = hodd_vss::Error::new(hodd_vss::ErrorKind::Writers {
            phase: Phase::Prepare,
            findings: vec![f],
        });
        assert!(error_text(&e).contains("required writer `NTDS` not present"));
        let fail = Failure::from_error(&e);
        assert_eq!(fail.findings, vec!["required writer `NTDS` not present"]);
    }
}
