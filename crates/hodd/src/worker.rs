//! `hodd worker`: reads the job from stdin, archives, reports on
//! stdout. It never writes status; the supervisor does.

pub mod seams;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use hodd_repo::{
    ArchiveCancellation, BackupDiagnostics, BackupOptions, Id, IndexLengthMismatch,
    IndexedIdsStatus, ParentOutcome, Repository, SnapshotOptions, SourceStage, TreeId,
    repofile::{SnapshotFile, SnapshotId, SnapshotSummary},
};
use hodd_source::{LiveResolver, NoteSink, Resolver, ShadowSource, WalkNoteKind};

use crate::exit::Exit;
use crate::protocol::{
    Artifact, ArtifactCheck, Counts, Job, Msg, ResolverSpec, Summary, WorkerResult,
};
use crate::status::limits::{
    ARTIFACT_PROBLEM_BYTES, MAX_FILE_ERRORS, MAX_NOTE_SAMPLES, MESSAGE_BYTES, NOTE_SAMPLE_BYTES,
    bounded, shorten,
};

#[derive(Debug, Clone, Default)]
struct ErrorSample {
    messages: Vec<String>,
    omitted: u64,
}

impl ErrorSample {
    fn push(&mut self, message: String) {
        if self.messages.len() < MAX_FILE_ERRORS {
            self.messages.push(bounded(message, MESSAGE_BYTES));
        } else {
            self.omitted += 1;
        }
    }
}

/// A kind of note status summarises in one warning line: the walk's notes, files that
/// changed while being read, then repository damage the backup met.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NoteKey {
    Walk(WalkNoteKind),
    ChangedFile,
    IndexLength,
    ParentTree,
}

/// The full count and the first few examples of a note kind.
#[derive(Debug, Clone, Default)]
struct NoteGroup {
    count: u64,
    samples: Vec<String>,
}

impl NoteGroup {
    /// The only way a note is counted and sampled.
    fn record(&mut self, path: Option<&Path>, detail: &str) {
        self.count += 1;
        if self.samples.len() < MAX_NOTE_SAMPLES {
            let sample = match path {
                // A long path is cut to half the sample, so that it leaves the detail room.
                Some(path) => format!(
                    "{}: {detail}",
                    bounded(
                        path.display().to_string(),
                        NOTE_SAMPLE_BYTES
                            .saturating_sub(detail.len() + 2)
                            .max(NOTE_SAMPLE_BYTES / 2)
                    )
                ),
                None => detail.to_owned(),
            };
            self.samples.push(bounded(sample, NOTE_SAMPLE_BYTES));
        }
    }
}

/// The worker's sink for the archive's per-entry diagnostics and the walk's notes. Every
/// item is logged as it arrives (the run log is the full record); status gets bounded
/// samples.
#[derive(Debug, Default)]
struct EntryDiagnostics {
    errors: Mutex<ErrorSample>,
    notes: Mutex<BTreeMap<NoteKey, NoteGroup>>,
}

impl EntryDiagnostics {
    fn note(&self, key: NoteKey, path: Option<&Path>, detail: &str) {
        if let NoteKey::Walk(kind) = key
            && kind.log_only()
        {
            match path {
                Some(path) => log::info!("{}: {}: {detail}", headline(key), path.display()),
                None => log::info!("{}: {detail}", headline(key)),
            }
            return;
        }
        // Counted before it is logged: a log call can wait for the supervisor to read.
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_default()
            .record(path, detail);
        match path {
            Some(path) => log::warn!("{}: {}: {detail}", headline(key), path.display()),
            None => log::warn!("{}: {detail}", headline(key)),
        }
    }

    /// One status warning per note kind seen: its full count and the retained samples.
    fn note_warnings(&self) -> Vec<String> {
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(key, group)| render_warning(headline(*key), group))
            .collect()
    }
}

impl BackupDiagnostics for EntryDiagnostics {
    fn source_error(&self, path: &Path, stage: SourceStage, message: &str) {
        let line = format!("{stage} {}: {message}", path.display());
        // Counted before it is logged: a log call can wait for the supervisor to read.
        self.errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line.clone());
        // Every error is logged, beyond the sample status keeps: the run log is the only
        // full record of which files this backup missed. The supervisor relays the
        // worker's stderr into it, and status says when that record is incomplete.
        log::error!("{line}");
    }

    fn file_size_changed(&self, path: &Path, stat_size: u64, read_size: u64) {
        self.note(
            NoteKey::ChangedFile,
            Some(path),
            &format!("stat size {stat_size} bytes, read {read_size} bytes"),
        );
    }

    fn index_length_mismatch(&self, path: &Path, mismatch: &IndexLengthMismatch) {
        self.note(NoteKey::IndexLength, Some(path), &mismatch.to_string());
    }

    fn parent_tree_undecodable(&self, path: &Path, id: TreeId, message: &str) {
        self.note(
            NoteKey::ParentTree,
            Some(path),
            &format!("tree {id}: {message}"),
        );
    }
}

impl NoteSink for EntryDiagnostics {
    fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        Self::note(self, NoteKey::Walk(kind), path, detail);
    }
}

/// The resolver the job asks for.
#[derive(Debug)]
enum AnyResolver {
    Live(LiveResolver),
    Shadow(hodd_vss::path::ShadowMap),
}

impl Resolver for AnyResolver {
    fn root(&self, original: &Path) -> Option<PathBuf> {
        match self {
            Self::Live(r) => r.root(original),
            Self::Shadow(m) => Resolver::root(m, original),
        }
    }

    fn top(&self, original: &Path) -> Option<PathBuf> {
        match self {
            Self::Live(r) => r.top(original),
            Self::Shadow(m) => Resolver::top(m, original),
        }
    }

    fn mounted_volume(&self, target: &Path) -> Option<PathBuf> {
        match self {
            Self::Live(r) => r.mounted_volume(target),
            Self::Shadow(m) => Resolver::mounted_volume(m, target),
        }
    }
}

#[derive(Default)]
struct SupervisorOutput {
    // An archive failure also stops the pipeline, but can still be reported.
    failed: AtomicBool,
    cancellation: ArchiveCancellation,
}

impl SupervisorOutput {
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    fn send(
        &self,
        message: &Msg,
        write: impl FnOnce(&[u8]) -> std::io::Result<()>,
    ) -> Result<(), ReportError> {
        let line = serde_json::to_string(message)
            .map_err(|e| ReportError::Frame(std::io::Error::other(e)))?;
        if line.len() > crate::protocol::FRAME_MAX {
            return Err(ReportError::Frame(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "worker message exceeds {} bytes",
                    crate::protocol::FRAME_MAX
                ),
            )));
        }
        self.write(line.as_bytes(), write)
    }

    fn write(
        &self,
        line: &[u8],
        write: impl FnOnce(&[u8]) -> std::io::Result<()>,
    ) -> Result<(), ReportError> {
        write(line).map_err(|e| {
            self.cancellation.cancel();
            if !self.failed.swap(true, Ordering::Relaxed) {
                log::error!("writing to the supervisor: {e}; later reports may be lost");
            }
            ReportError::Write
        })
    }
}

#[derive(Debug)]
enum ReportError {
    Frame(std::io::Error),
    // The output has already logged the transport failure.
    Write,
}

static SUPERVISOR_OUTPUT: LazyLock<SupervisorOutput> = LazyLock::new(SupervisorOutput::default);

/// Best-effort diagnostics stop writing after a transport failure.
fn send(m: &Msg) {
    if !SUPERVISOR_OUTPUT.failed()
        && let Err(ReportError::Frame(e)) = send_checked(m)
    {
        log::error!("encoding a message to the supervisor: {e}");
    }
}

fn send_checked(m: &Msg) -> Result<(), ReportError> {
    SUPERVISOR_OUTPUT.send(m, write_stdout)
}

#[expect(
    clippy::disallowed_methods,
    reason = "worker stdout carries the greeting and newline-delimited protocol messages"
)]
fn write_stdout(line: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(line)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub(crate) const fn package_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub(crate) fn greeting() -> &'static str {
    let identity = env!("HODD_GREETING_IDENTITY");
    if identity.is_empty() {
        package_version()
    } else {
        identity
    }
}

fn send_warning(message: String) {
    send(&Msg::Warning {
        message: bounded(message, MESSAGE_BYTES),
    });
}

fn send_read_warning(mut warning: hodd_repo::RepositoryWarning) {
    use hodd_repo::RepositoryWarning::*;
    let message = match &mut warning {
        RecoveredRead { message }
        | CacheInitFailed { message }
        | CacheWriteFailed { message }
        | CacheMaintenanceFailed { message }
        | RestRetry { message } => message,
    };
    shorten(message, MESSAGE_BYTES);
    send(&Msg::RepositoryWarning { warning });
}

/// Reports a startup failure after greeting the supervisor.
pub fn fatal(message: String) -> Exit {
    if greet() {
        return report_fatal(message);
    }
    log::error!("{message}");
    Exit::Fatal
}

/// Reports a fatal error to the supervisor, which logs and records it. The worker logs it
/// only when the report cannot be written, so it appears in the run log once.
fn report_fatal(message: String) -> Exit {
    let msg = Msg::Fatal {
        message: bounded(message, MESSAGE_BYTES),
    };
    if let Err(e) = send_checked(&msg) {
        if let ReportError::Frame(e) = e {
            log::error!("encoding a fatal report to the supervisor: {e}");
        }
        if let Msg::Fatal { message } = msg {
            log::error!("{message}");
        }
    }
    Exit::Fatal
}

fn greet() -> bool {
    SUPERVISOR_OUTPUT
        .write(greeting().as_bytes(), write_stdout)
        .is_ok()
}

/// `seams` were read at process start, so a bad one never reaches here.
pub fn run(seams: &seams::WorkerSeams) -> Exit {
    if !greet() {
        return Exit::Fatal;
    }
    if let Err(e) = seams.hang(seams::HangPoint::BeforeRead) {
        return report_fatal(e);
    }
    // The job text holds repository secrets, so read it into a zeroizing buffer.
    let input = match read_job(&mut std::io::stdin().lock()) {
        Ok(input) => input,
        Err(e) => return report_fatal(format!("reading job: {e}")),
    };
    let job: Job = match serde_json::from_slice(&input) {
        Ok(j) => j,
        // serde_json's message can quote the input; report only its category and position.
        Err(e) => {
            return report_fatal(format!(
                "parsing job: {:?} error at line {} column {}",
                e.classify(),
                e.line(),
                e.column()
            ));
        }
    };
    drop(input);
    crate::logging::set_verbosity(job.verbosity);
    log::debug!("worker: running job for run {}", job.run_id);
    execute(job, seams)
}

/// Reads all of `input` without leaving unwiped copies: growth copies into a new zeroizing
/// buffer and drops the old one, instead of letting `Vec` reallocate.
fn read_job(input: &mut impl Read) -> std::io::Result<zeroize::Zeroizing<Vec<u8>>> {
    let mut out = zeroize::Zeroizing::new(Vec::with_capacity(16 * 1024));
    let mut chunk = zeroize::Zeroizing::new([0u8; 8 * 1024]);
    loop {
        let n = match input.read(&mut chunk[..]) {
            Ok(0) => return Ok(out),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if out.capacity() - out.len() < n {
            let mut grown = zeroize::Zeroizing::new(Vec::with_capacity(
                (out.capacity() * 2).max(out.len() + n),
            ));
            grown.extend_from_slice(&out);
            out = grown;
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

fn execute(job: Job, seams: &seams::WorkerSeams) -> Exit {
    let privileges: [String; 2] = ["SeBackupPrivilege".into(), "SeSecurityPrivilege".into()];
    let failed = crate::platform::enable_privileges(&privileges);
    if !failed.is_empty() {
        // Report this before opening the repository so it survives a fatal exit.
        send_warning(format!("could not enable {}", failed.join(", ")));
    }
    // Decoding the job accepted its roots only unchanged; a shadow map must register
    // exactly those roots, or it would read a root through another one's volume.
    if let Err(e) = job.check_resolver_roots() {
        return report_fatal(e);
    }
    let roots = job.roots.clone();
    let diagnostics = Arc::new(EntryDiagnostics::default());
    let repo = match crate::repo::open(
        &job.repository,
        // Opening with the supervisor's key skips key files and the KDF.
        &{
            let credentials = hodd_repo::Credentials::master_key(job.master_key.bytes());
            drop(job.master_key);
            credentials
        },
        Some(job.cache_dir.clone()),
        std::sync::Arc::new(send_read_warning),
        // The supervisor bounds the worker by killing it.
        None,
    ) {
        Ok(r) => r,
        Err((_, msg)) => return report_fatal(msg),
    };
    let opened = repo.config().id.to_hex();
    if opened.as_str() != job.repository_id {
        return report_fatal(format!(
            "repository at {} is now {}, not the {} the supervisor opened",
            job.repository,
            opened.as_str(),
            job.repository_id
        ));
    }
    let repo = match repo.to_indexed_ids() {
        Ok(r) => r,
        Err(e) => return report_fatal(e.display_log()),
    };
    // Decoding the job validated the rules and compiled the matcher.
    let excludes = job.excludes.clone().into_set();
    let resolver = match &job.resolver {
        ResolverSpec::Live => AnyResolver::Live(LiveResolver),
        // Deserialising the job validated the map.
        ResolverSpec::Shadow { map } => AnyResolver::Shadow(map.clone()),
    };
    let src = ShadowSource::new(
        roots,
        resolver,
        excludes,
        Arc::clone(&diagnostics) as Arc<dyn NoteSink>,
    );

    let program_version = format!("hodd {}", package_version());
    let mut snap_opts = SnapshotOptions::default()
        .host(job.host.clone())
        .command(program_version.clone());
    for t in &job.tags {
        snap_opts = match snap_opts.add_tags(t) {
            Ok(o) => o,
            Err(e) => return report_fatal(e.display_log()),
        };
    }
    let mut snap = match snap_opts.to_snapshot() {
        Ok(s) => s,
        Err(e) => return report_fatal(e.display_log()),
    };
    snap.program_version = program_version;
    // Read the supervisor's chosen snapshot once.
    // An unreadable parent snapshot triggers a warning and a full source read. The warning
    // goes out at once, here and for the parent's root tree below: reading every file makes
    // the run likelier to fail or be stopped, and status should then say why. The read
    // is bounded by the repository's one snapshot ceiling, the same one the supervisor's
    // listing applied, so a parent it chose is never refused here for its size.
    let parent = match &job.parent {
        None => None,
        Some(id) => {
            let id = match id.parse::<Id>() {
                Ok(id) => SnapshotId::from(id),
                Err(e) => return report_fatal(e.display_log()),
            };
            match repo.get_snapshot(&id) {
                Ok(parent) => Some(parent),
                Err(e) => {
                    send_warning(format!(
                        "parent {} could not be read ({}); backing up without a parent",
                        id.to_hex().as_str(),
                        e.display_log()
                    ));
                    None
                }
            }
        }
    };
    let expected = job
        .artifacts
        .iter()
        .map(|a| (PathBuf::from(&a.path), a.size))
        .collect();
    let opts = BackupOptions::default()
        .dry_run(job.dry_run)
        .expected_files(expected)
        .cancellation(SUPERVISOR_OUTPUT.cancellation.clone());
    // The backup bench's report counts this archive's source work.
    let source_work = std::sync::Arc::new(hodd_repo::SourceWork::default());
    let opts = if seams.bench_report.is_some() {
        opts.source_work(std::sync::Arc::clone(&source_work))
    } else {
        opts
    };
    let prepared = match repo.prepare_archive(&opts, parent.as_ref()) {
        Ok(prepared) => prepared,
        Err(e) => return report_fatal(e.display_log()),
    };
    if let Some((id, error)) = prepared.parent_outcome().unreadable_root {
        send_warning(format!(
            "the tree of parent {} could not be read ({error}); backing up without a parent",
            id.to_hex().as_str()
        ));
    }

    if let Err(e) = seams.hang(seams::HangPoint::BeforeStarted) {
        return report_fatal(e);
    }
    // `started` is the publication boundary: the supervisor records `commit = not` only
    // for a run whose whole output it read without this line, so nothing that can POST a
    // snapshot may come before it, and the archive must not run unless it was written.
    if SUPERVISOR_OUTPUT.failed() {
        return Exit::Fatal;
    }
    if let Err(e) = send_checked(&Msg::Started {}) {
        if let ReportError::Frame(e) = e {
            log::error!("reporting the start of the walk: {e}");
        }
        return Exit::Fatal;
    }
    if let Err(e) = seams.hang(seams::HangPoint::AfterStarted) {
        return report_fatal(e);
    }
    // The supervisor records and logs the last list it got.
    let early = prepared.parent_outcome();
    let counts = prepared.parent_counts();
    let warnings = || {
        let parent = ParentOutcome {
            tree_read_failures: counts.tree_read_failures(),
            nodes_rejected: counts.nodes_rejected(),
            ..early.clone()
        };
        // What the parent lacked precedes the notes, which have one line per kind.
        let mut warnings = parent_warnings(&parent);
        warnings.extend(diagnostics.note_warnings());
        warnings
            .into_iter()
            .map(|message| bounded(message, MESSAGE_BYTES))
            .collect::<Vec<_>>()
    };
    let (archived, _) = while_reporting(
        NOTES_INTERVAL,
        &warnings,
        &|warnings| {
            send(&Msg::Notes {
                warnings,
                last: false,
            });
        },
        || prepared.run(&src, snap, &*diagnostics),
    );
    let last_notes = Msg::Notes {
        warnings: warnings(),
        last: true,
    };
    let snap = match archived {
        Ok(snap) => snap,
        Err(e) => {
            send(&last_notes);
            return report_fatal(e.display_log());
        }
    };
    let snapshot_id = (!job.dry_run).then(|| snap.id.to_hex().as_str().to_string());
    // Report publication before the artifact check so the supervisor has the ID even
    // if the worker dies during verification.
    if let Some(id) = &snapshot_id
        && let Err(e) = send_checked(&Msg::Committed {
            snapshot_id: id.clone(),
        })
    {
        if let ReportError::Frame(e) = e {
            log::error!("reporting the committed snapshot: {e}");
        }
        return Exit::Fatal;
    }
    send(&last_notes);
    if SUPERVISOR_OUTPUT.failed() {
        return Exit::Fatal;
    }

    if let Err(e) = seams.hang(seams::HangPoint::AfterCommitted) {
        return report_fatal(e);
    }
    let s = snap.summary.clone().unwrap_or_default();
    let counts = archive_counts(&snap, &s, &diagnostics);
    send(&Msg::Counts(counts.clone()));
    if let Err(e) = seams.hang(seams::HangPoint::AfterCounts) {
        return report_fatal(e);
    }

    // Manifest files must be regular files of the stated size in the committed
    // tree. The snapshot's summary already says whether they went into it. Looking them up
    // also follows the index and the trees to each file. If that finds no such file, the
    // backup is partial, and no after-success hook deletes a stage or truncates a log. It does
    // not show that the store can return the file (see `check_artifacts`). The commit is
    // reported first, so a look-up that fails or hangs cannot hide it. The index loaded above
    // predates the backup, so it is reloaded.
    let artifacts = if job.artifacts.is_empty() || job.dry_run {
        Vec::new()
    } else {
        check_artifacts(&job.artifacts, repo, &snap)
    };

    let result = WorkerResult {
        snapshot_id,
        counts,
        artifacts,
    };
    // A measurement never changes the run's outcome: the snapshot may already be committed,
    // and the benchmark harness fails on its own when the report is missing.
    if let Some(path) = &seams.bench_report
        && let Err(err) = write_bench_report(path, &s, &source_work)
    {
        log::error!(
            "writing worker benchmark report {}: {err:#}",
            path.display()
        );
    }
    // The supervisor settles the commit from what it read; a worker whose result was not
    // written does not claim success.
    match send_checked(&Msg::Result(result)) {
        Ok(()) => match seams.hang(seams::HangPoint::AfterResult) {
            Ok(()) => Exit::Ok,
            Err(e) => report_fatal(e),
        },
        Err(ReportError::Frame(e)) => report_fatal(format!("reporting the worker result: {e}")),
        Err(ReportError::Write) => Exit::Fatal,
    }
}

/// How often the counted warnings go to the supervisor while the archive runs. A killed
/// worker loses what was counted since the last list got through.
const NOTES_INTERVAL: Duration = Duration::from_secs(1);

/// Runs `work`. Until it returns, `send` gets the `current` list every `interval` if it
/// changed. No list is sent after this returns.
fn while_reporting<T>(
    interval: Duration,
    current: &(impl Fn() -> Vec<String> + Sync),
    send: &(impl Fn(Vec<String>) + Sync),
    work: impl FnOnce() -> T,
) -> T {
    // Dropped when `work` returns or panics, which ends the thread.
    let (working, ended) = mpsc::channel::<()>();
    thread::scope(|scope| {
        let reporter = thread::Builder::new().spawn_scoped(scope, move || {
            let mut sent = Vec::new();
            while ended.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                let warnings = current();
                if warnings != sent {
                    send(warnings.clone());
                    sent = warnings;
                }
            }
        });
        if let Err(e) = reporter {
            log::warn!(
                "starting the thread that reports warning counts: {e}; they are sent at the end only"
            );
        }
        let result = work();
        drop(working);
        result
    })
}

/// The counts of what the archive could not use of its parent, one warning each. An
/// unreadable root has had its own warning.
fn parent_warnings(parent: &ParentOutcome) -> Vec<String> {
    let mut warnings = Vec::new();
    let other_tree_failures = parent
        .tree_read_failures
        .saturating_sub(u64::from(parent.unreadable_root.is_some()));
    if other_tree_failures > 0 {
        warnings.push(format!(
            "{other_tree_failures} parent tree lookups could not read and decode a live copy"
        ));
    }
    if parent.nodes_rejected > 0 {
        warnings.push(format!(
            "{} parent nodes could not be used because the entry was damaged, duplicated or of an unknown type, or because subtree or file content references were missing or did not match the file size",
            parent.nodes_rejected
        ));
    }
    warnings
}

fn archive_counts(
    snap: &SnapshotFile,
    s: &SnapshotSummary,
    diagnostics: &EntryDiagnostics,
) -> Counts {
    let sample = diagnostics
        .errors
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Counts {
        parent_id: snap.parent.map(|p| p.to_hex().as_str().to_string()),
        summary: Summary {
            files_new: s.files_new,
            files_changed: s.files_changed,
            files_unmodified: s.files_unmodified,
            dirs_new: s.dirs_new,
            data_added: s.data_added,
            data_added_packed: s.data_added_packed,
            total_files_processed: s.total_files_processed,
            total_bytes_processed: s.total_bytes_processed,
            error_count: s.error_count,
            unrepaired_trees: s.unrepaired_trees,
        },
        errors: sample.messages,
        omitted_errors: sample.omitted,
    }
}

fn write_bench_report(
    path: &std::path::Path,
    summary: &hodd_repo::repofile::SnapshotSummary,
    source_work: &hodd_repo::SourceWork,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    if !cfg!(target_os = "linux") {
        anyhow::bail!("the worker benchmark report reads /proc and needs Linux");
    }
    let status = std::fs::read_to_string("/proc/self/status")?;
    let rss_kib: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_ascii_whitespace().next())
        .context("worker VmHWM missing from /proc/self/status")?
        .parse()?;
    let report = serde_json::json!({
        "worker_peak_rss_bytes": rss_kib * 1024,
        "source": source_work.report(),
        "summary": summary,
    });
    std::fs::write(path, serde_json::to_vec(&report)?)?;
    Ok(())
}

/// What a note kind's status line and log lines lead with.
fn headline(key: NoteKey) -> &'static str {
    match key {
        NoteKey::Walk(kind) => kind.headline(),
        NoteKey::ChangedFile => "files changed while being read",
        NoteKey::IndexLength => {
            "files that restic may restore wrongly because the repository index has wrong lengths for their chunks"
        }
        NoteKey::ParentTree => {
            "directories read without their parent because its tree could not be decoded"
        }
    }
}

fn render_warning(what: &str, group: &NoteGroup) -> String {
    let samples = &group.samples;
    if samples.is_empty() {
        return format!("{what}: {}", group.count);
    }
    let partial = if u64::try_from(samples.len()).is_ok_and(|shown| shown < group.count) {
        "e.g. "
    } else {
        ""
    };
    format!("{what}: {} ({partial}{})", group.count, samples.join("; "))
}

/// Looks the manifest files up in the committed tree. The archive saved its index files
/// before the snapshot, so reloading the whole index on the same open repository (same
/// key, backend, cache and warning sink) sees the new trees; no second open is needed.
///
/// Each `problem` is a whole finding about the file. "Missing" is said only when the trees
/// were read and hold nothing at its path. When they cannot be read, the file can still be in
/// the snapshot, so it is only unverified. Hooks delete stages on a complete backup, so
/// every problem makes the backup partial.
///
/// This confirms what the manifest promises, a regular file at that path with that size. That
/// it is this run's file is the hook's promise. The file cannot show it: a dump that another
/// job made and handed over is older than the hook too, a copy can keep an old time or get a
/// new one, and a hook that lists yesterday's dump would also give the right hash for it.
///
/// It can pass although the store can no longer supply a pack the file needs. The look-up
/// starts from the snapshot in memory. The store lists the index files, but verified cache
/// entries can supply their contents and the trees, including copies kept when this run
/// uploaded them. The file's content is not read here at all. Reading only the trees past the
/// cache would not close that gap: a lost tree, or a store that lists indexes for this host but
/// refuses it every pack, would then stop the hooks, but a lost pack of the content could still
/// pass. To verify that the store can supply the file, read the published snapshot, the index,
/// the trees and every data blob of the file from it, past the cache.
fn check_artifacts(
    artifacts: &[Artifact],
    repo: Repository<IndexedIdsStatus>,
    snap: &hodd_repo::repofile::SnapshotFile,
) -> Vec<ArtifactCheck> {
    let fail = |problem: String| -> Vec<ArtifactCheck> {
        let problem = bounded(problem, ARTIFACT_PROBLEM_BYTES);
        artifacts
            .iter()
            .map(|a| ArtifactCheck {
                path: a.path.clone(),
                in_snapshot: false,
                problem: Some(problem.clone()),
            })
            .collect()
    };
    let repo = match repo.to_indexed_ids() {
        Ok(r) => r,
        Err(e) => {
            return fail(format!(
                "could not be verified: could not reload the repository index: {}",
                e.display_log()
            ));
        }
    };
    artifacts
        .iter()
        .map(|a| {
            let problem = match repo.node_from_snapshot_and_path(snap, &a.path) {
                Err(e) => Some(format!("could not be verified: {}", e.display_log())),
                Ok(Err(absent)) => Some(format!("missing from the snapshot: {absent}")),
                Ok(Ok(n)) if !n.is_file() => {
                    Some("is not a regular file in the snapshot".to_string())
                }
                Ok(Ok(n)) if n.meta.size != a.size => Some(format!(
                    "has size {} in the snapshot, {} in the manifest",
                    n.meta.size, a.size
                )),
                Ok(Ok(_)) => None,
            };
            ArtifactCheck {
                path: a.path.clone(),
                in_snapshot: problem.is_none(),
                problem: problem.map(|message| bounded(message, ARTIFACT_PROBLEM_BYTES)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, io::Cursor, path::PathBuf, sync::Arc};

    use anyhow::Context as _;
    use hodd_repo::{
        ConfigOptions, KeyOptions, ReadSource, ReadSourceEntry, ReadSourceError, RepositoryOptions,
        backends::LocalBackend,
        repofile::{Metadata, Node, NodeType},
    };

    use super::*;

    #[test]
    fn oversized_report_does_not_stop_the_archive() {
        let output = SupervisorOutput::default();
        let Err(error) = output.send(
            &Msg::Warning {
                message: "x".repeat(crate::protocol::FRAME_MAX),
            },
            |_| panic!("oversized frame reached stdout"),
        ) else {
            panic!("oversized report was accepted");
        };
        assert!(
            matches!(error, ReportError::Frame(e) if e.kind() == std::io::ErrorKind::InvalidData)
        );
        assert!(!output.failed());
        assert!(!output.cancellation.is_cancelled());
        assert!(output.send(&Msg::Started {}, |_| Ok(())).is_ok());
    }

    #[test]
    fn failed_protocol_write_cancels_the_archive() {
        let output = SupervisorOutput::default();
        let cancel = output.cancellation.clone();
        let result = output.send(&Msg::Started {}, |_| {
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        assert!(matches!(result, Err(ReportError::Write)));
        assert!(output.failed());
        assert!(cancel.is_cancelled());
    }

    /// Only the root that was reported by itself is left out of the count: one read from a
    /// marked pack is counted as a failure too, but was used.
    #[test]
    fn parent_counts_leave_out_only_a_reported_root() -> anyhow::Result<()> {
        let mut outcome = ParentOutcome {
            unreadable_root: Some((SnapshotId::from("ab".repeat(32).parse::<Id>()?), "x".into())),
            tree_read_failures: 1,
            nodes_rejected: 0,
        };
        assert_eq!(parent_warnings(&outcome), Vec::<String>::new());
        outcome.unreadable_root = None;
        outcome.nodes_rejected = 2;
        let warnings = parent_warnings(&outcome);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("1 parent tree lookups"));
        assert!(warnings[1].starts_with("2 parent nodes"));
        Ok(())
    }

    #[test]
    fn changed_warnings_are_reported_until_the_work_ends() {
        let warnings = Mutex::new(vec!["1".to_owned()]);
        let (tx, reports) = mpsc::channel();
        let tx = Mutex::new(tx);
        let lock =
            |list: &Mutex<Vec<String>>| list.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let result = while_reporting(
            Duration::from_millis(1),
            &|| lock(&warnings),
            &|list| _ = tx.lock().unwrap_or_else(PoisonError::into_inner).send(list),
            || {
                let next = || reports.recv_timeout(Duration::from_secs(30));
                assert_eq!(next(), Ok(vec!["1".to_owned()]));
                *warnings.lock().unwrap_or_else(PoisonError::into_inner) = vec!["2".to_owned()];
                assert_eq!(next(), Ok(vec!["2".to_owned()]));
                7
            },
        );
        assert_eq!(result, 7);
        assert!(reports.try_recv().is_err(), "an unchanged list was sent");
    }

    struct ChangedFiles;

    impl ReadSource for ChangedFiles {
        type Open = Cursor<[u8; 3]>;
        type Iter = std::vec::IntoIter<Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

        fn roots(&self) -> &[PathBuf] {
            static ROOTS: std::sync::LazyLock<[PathBuf; 1]> =
                std::sync::LazyLock::new(|| [PathBuf::from("/src")]);
            &ROOTS[..]
        }

        fn entries(&self) -> Self::Iter {
            let root = ReadSourceEntry::synthesised_directories(Path::new("/src"));
            root.into_iter()
                .map(Ok)
                .chain((0..8).map(|i| {
                    let name = OsString::from(format!("f{i}"));
                    let meta = Metadata {
                        size: if i == 7 { 3 } else { 10 },
                        ..Metadata::default()
                    };
                    Ok(ReadSourceEntry {
                        path: PathBuf::from("/src").join(&name),
                        node: Node::new_node(&name, NodeType::File, meta),
                        open: Some(Cursor::new(*b"abc")),
                    })
                }))
                .collect::<Vec<_>>()
                .into_iter()
        }
    }

    #[test]
    fn changed_file_reads_are_counted_and_sampled() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let location = dir.path().join("repo");
        let backend = Arc::new(LocalBackend::new(
            location.to_str().context("non-UTF-8 repository path")?,
        ));
        let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
        let diagnostics = EntryDiagnostics::default();
        let repo = Repository::new(&options, backend)
            .init("test", &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let snap = repo.archive(
            &BackupOptions::default(),
            None,
            &ChangedFiles,
            SnapshotOptions::default().to_snapshot()?,
            &diagnostics,
        )?;
        let summary = snap.summary.as_ref().context("missing snapshot summary")?;
        let counts = archive_counts(&snap, summary, &diagnostics);
        let warnings = diagnostics.note_warnings();

        assert_eq!(counts.summary.total_files_processed, 8);
        assert_eq!(counts.summary.total_bytes_processed, 24);
        assert_eq!(counts.summary.error_count, 0);
        assert!(counts.errors.is_empty());
        assert_eq!(counts.omitted_errors, 0);
        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(
            warning.starts_with("files changed while being read: 7 (e.g. "),
            "{warning}"
        );
        assert_eq!(
            warning.matches("stat size 10 bytes, read 3 bytes").count(),
            5
        );
        assert_eq!(
            (0..7)
                .filter(|i| warning.contains(&format!(
                    "{}: stat size",
                    Path::new("/src").join(format!("f{i}")).display()
                )))
                .count(),
            5
        );
        Ok(())
    }

    /// Only a file the trees do not have is missing. One whose trees or index cannot be read is
    /// not verified.
    #[test]
    fn an_artifact_that_cannot_be_looked_up_is_not_called_missing() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let location = dir.path().join("repo");
        let backend = Arc::new(LocalBackend::new(
            location.to_str().context("non-UTF-8 repository path")?,
        ));
        let options = RepositoryOptions::default();
        let snap = Repository::new(&options, Arc::<LocalBackend>::clone(&backend))
            .init("test", &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?
            .archive(
                &BackupOptions::default(),
                None,
                &ChangedFiles,
                SnapshotOptions::default().to_snapshot()?,
                &EntryDiagnostics::default(),
            )?;
        let open = || {
            Repository::new(&options, Arc::<LocalBackend>::clone(&backend))
                .open(&hodd_repo::Credentials::password("test"))?
                .to_indexed_ids()
        };
        let artifacts = [
            ("/src/f0", 3),
            ("/src/f0", 4),
            ("/src", 0),
            ("/src/none", 3),
            ("/src/f0/x", 3),
        ]
        .map(|(path, size)| Artifact {
            path: path.into(),
            size,
        });
        let problems = |repo| -> Vec<String> {
            check_artifacts(&artifacts, repo, &snap)
                .into_iter()
                .map(|check| {
                    assert_eq!(check.in_snapshot, check.problem.is_none());
                    check.problem.unwrap_or_default()
                })
                .collect()
        };
        assert_eq!(
            problems(open()?),
            [
                "",
                "has size 3 in the snapshot, 4 in the manifest",
                "is not a regular file in the snapshot",
                "missing from the snapshot: `none` not found",
                "missing from the snapshot: `f0` is not a directory",
            ]
        );

        let unverified = |repo, why: &str| {
            for problem in problems(repo) {
                assert!(problem.starts_with(why), "{problem}");
                assert!(!problem.contains("missing from"), "{problem}");
                assert_eq!(
                    problem.contains("could not reload"),
                    why.contains("could not reload"),
                    "{problem}"
                );
            }
        };
        let repo = open()?;
        std::fs::remove_dir_all(location.join(hodd_repo::FileType::Pack.dirname()))?;
        unverified(repo, "could not be verified: ");
        let repo = open()?;
        for file in std::fs::read_dir(location.join(hodd_repo::FileType::Index.dirname()))? {
            let path = file?.path();
            std::fs::remove_file(&path)?;
            std::fs::write(&path, b"damaged")?;
        }
        unverified(
            repo,
            "could not be verified: could not reload the repository index: ",
        );
        Ok(())
    }

    /// The limit that `check_artifacts` documents: the copies the cache kept at upload serve
    /// the look-up, so it passes without the store's packs.
    #[test]
    fn the_artifact_check_passes_on_cached_trees_without_the_stores_packs() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let location = dir.path().join("repo");
        let backend = Arc::new(LocalBackend::new(
            location.to_str().context("non-UTF-8 repository path")?,
        ));
        let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
        let repo = Repository::new(&options, backend)
            .init("test", &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let snap = repo.archive(
            &BackupOptions::default(),
            None,
            &ChangedFiles,
            SnapshotOptions::default().to_snapshot()?,
            &EntryDiagnostics::default(),
        )?;
        std::fs::remove_dir_all(location.join(hodd_repo::FileType::Pack.dirname()))?;
        let artifacts = ["/src/f0", "/src/none"].map(|path| Artifact {
            path: path.into(),
            size: 3,
        });
        let problems: Vec<_> = check_artifacts(&artifacts, repo, &snap)
            .into_iter()
            .map(|check| check.problem.unwrap_or_default())
            .collect();
        // The absent file shows that the trees were read.
        assert_eq!(
            problems,
            ["", "missing from the snapshot: `none` not found"]
        );
        Ok(())
    }

    #[test]
    fn long_note_samples_keep_the_kind_count_and_fit_the_message_limit() {
        let mut group = NoteGroup::default();
        let path = "\u{1f600}".repeat(NOTE_SAMPLE_BYTES);
        for _ in 0..MAX_NOTE_SAMPLES + 1 {
            group.record(Some(Path::new(&path)), "the detail");
        }
        assert_eq!(group.samples.len(), MAX_NOTE_SAMPLES);
        assert!(group.samples.iter().all(|sample| {
            sample.len() <= NOTE_SAMPLE_BYTES && sample.ends_with("...: the detail")
        }));
        let warning = render_warning("walk notes", &group);
        assert!(warning.starts_with(&format!("walk notes: {} (e.g. ", MAX_NOTE_SAMPLES + 1)));
        assert!(warning.len() <= MESSAGE_BYTES);
    }

    /// A noisy kind is counted in full but sampled to its limit, without crowding out
    /// other kinds or a run-level note; kinds are reported in a fixed order.
    #[test]
    fn noisy_notes_keep_other_kinds_and_the_run_level_note() -> anyhow::Result<()> {
        let diagnostics = EntryDiagnostics::default();
        let path = Path::new("/original/file");
        for _ in 0..101 {
            NoteSink::note(
                &diagnostics,
                WalkNoteKind::SecurityDescriptorAndExtendedAttributes,
                Some(path),
                "denied",
            );
        }
        // In the run log only.
        NoteSink::note(
            &diagnostics,
            WalkNoteKind::ZoneIdentifier,
            Some(path),
            "`Zone.Identifier` (26 bytes)",
        );
        diagnostics.file_size_changed(path, 10, 3);
        let id = "ab".repeat(32);
        diagnostics.parent_tree_undecodable(path, id.parse()?, "not a tree");
        diagnostics.index_length_mismatch(
            path,
            &IndexLengthMismatch {
                chunks: 2,
                offset: 10,
                id: id.parse()?,
                length: 5,
                indexed: std::num::NonZeroU32::new(6),
            },
        );
        NoteSink::note(
            &diagnostics,
            WalkNoteKind::SaclDropped,
            None,
            "no privilege",
        );
        NoteSink::note(
            &diagnostics,
            WalkNoteKind::SecurityDescriptor,
            Some(path),
            "SD",
        );

        let warnings = diagnostics.note_warnings();
        assert_eq!(
            warnings,
            [
                "security descriptors not read: 1 (/original/file: SD)".to_owned(),
                format!(
                    "security descriptors and extended attributes not read: 101 (e.g. {})",
                    ["/original/file: denied"; MAX_NOTE_SAMPLES].join("; ")
                ),
                "SACLs not backed up: 1 (no privilege)".to_owned(),
                "files changed while being read: 1 (/original/file: stat size 10 bytes, read 3 bytes)"
                    .to_owned(),
                format!(
                    "files that restic may restore wrongly because the repository index has wrong lengths for their chunks: 1 (/original/file: 2 chunks, the first at offset 10: blob {id} is 5 bytes, the index says 6)"
                ),
                format!(
                    "directories read without their parent because its tree could not be decoded: 1 (/original/file: tree {id}: not a tree)"
                ),
            ]
        );
        Ok(())
    }
}
