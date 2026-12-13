//! `hodd worker`: reads the job from stdin, archives, reports on
//! stdout. It never writes status; the supervisor does.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use hodd_repo::{
    BackupOptions, Id, IndexedIdsStatus, Progress, ProgressBars, ProgressType, Repository,
    RusticProgress, SnapshotOptions,
    repofile::{SnapshotFile, SnapshotId, SnapshotSummary},
};
use hodd_source::source::{WalkNoteGroup, WalkNoteKind, WalkNoteSample};
use hodd_source::{LiveResolver, PrefixResolver, Resolved, Resolver, ShadowSource};

use crate::exit::Exit;
use crate::protocol::{
    self, Artifact, ArtifactCheck, Job, Msg, ResolverSpec, Summary, WorkerResult,
};

const MAX_FILE_ERRORS: usize = 20;
const MAX_CHANGED_FILE_SAMPLES: usize = 5;

/// Ceiling on the stored size of the parent snapshot file. A snapshot holds settings,
/// paths, tags and a summary; even a restic snapshot with many thousands of paths stays
/// far below this. A larger file is refused and the backup runs without a parent.
const MAX_STORED_PARENT_SNAPSHOT: u32 = 64 << 20;

#[derive(Debug, Clone, Default)]
struct ErrorSample {
    messages: Vec<String>,
    omitted: u64,
}

impl ErrorSample {
    fn push(&mut self, message: String) {
        if self.messages.len() < MAX_FILE_ERRORS {
            self.messages.push(message);
        } else {
            self.omitted += 1;
        }
    }
}

/// Collects bounded samples of the archiver's per-entry diagnostics.
#[derive(Debug, Clone, Default)]
struct BackupDiagnostics {
    errors: Arc<Mutex<ErrorSample>>,
    changed_files: Arc<Mutex<WalkNoteGroup>>,
}

impl BackupDiagnostics {
    fn changed_file_warning(&self) -> Option<String> {
        let group = self
            .changed_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (group.count > 0).then(|| render_warning("files changed while being read", &group))
    }
}

impl RusticProgress for BackupDiagnostics {
    fn is_hidden(&self) -> bool {
        true
    }
    fn set_length(&self, _len: u64) {}
    fn set_title(&self, _title: &str) {}
    fn inc(&self, _inc: u64) {}
    fn finish(&self) {}
    fn error(&self, item: Option<&str>, during: &str, message: &str) {
        let line = match item {
            Some(i) => format!("{during} {i}: {message}"),
            None => format!("{during}: {message}"),
        };
        // Every error is logged, beyond the sample status keeps: the log is the only
        // full record of which files this backup missed. It is a stream to the
        // inherited stderr, not state hodd keeps; retention belongs to its sink.
        log::warn!("{line}");
        self.errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }

    fn file_size_changed(&self, path: &Path, stat_size: u64, read_size: u64) {
        let mut group = self
            .changed_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        group.count += 1;
        if group.samples.len() < MAX_CHANGED_FILE_SAMPLES {
            group.samples.push(WalkNoteSample {
                path: Some(path.to_path_buf()),
                detail: format!("stat size {stat_size} bytes, read {read_size} bytes"),
            });
        }
    }
}

impl ProgressBars for BackupDiagnostics {
    fn progress(&self, _t: ProgressType, _prefix: &str) -> Progress {
        Progress::new(self.clone())
    }
}

/// The resolver the job asks for.
#[derive(Debug)]
enum AnyResolver {
    Live(LiveResolver),
    Shadow(hodd_vss::path::ShadowMap),
    Prefix(Vec<PrefixResolver>),
}

impl Resolver for AnyResolver {
    fn resolve(&self, original: &std::path::Path) -> Resolved {
        match self {
            Self::Live(r) => r.resolve(original),
            Self::Shadow(m) => Resolver::resolve(m, original),
            Self::Prefix(list) => list
                .iter()
                .map(|r| r.resolve(original))
                .find(|r| *r != Resolved::Outside)
                .unwrap_or(Resolved::Outside),
        }
    }
}

fn send(m: &Msg) {
    _ = send_checked(m);
}

fn send_checked(m: &Msg) -> std::io::Result<()> {
    let line = serde_json::to_string(m).map_err(std::io::Error::other)?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}

/// Test seam, opt-in on Windows: with `HODD_FAKE_WORKER_HANG` equal to `point`, the
/// worker writes its PID to `HODD_FAKE_WORKER_MARKER` (if set) and sleeps until killed,
/// so the supervisor's deadline and Ctrl-C paths can be driven end to end.
#[cfg(any(not(windows), feature = "windows-test-worker"))]
fn fake_hang(point: &str) {
    if std::env::var_os("HODD_FAKE_WORKER_HANG").is_some_and(|v| v == point) {
        if let Some(marker) = std::env::var_os("HODD_FAKE_WORKER_MARKER") {
            _ = std::fs::write(marker, std::process::id().to_string());
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
}

#[cfg(all(windows, not(feature = "windows-test-worker")))]
fn fake_hang(_point: &str) {}

fn send_read_warning(warning: hodd_repo::RepositoryWarning) {
    send(&Msg::RepositoryWarning { warning });
}

fn fatal(message: String) -> Exit {
    log::error!("{message}");
    send(&Msg::Fatal { message });
    Exit::Fatal
}

pub fn run() -> Exit {
    fake_hang("before-read");
    // The job text holds the master key: every buffer it passes through is wiped on drop.
    let input = match read_job(&mut std::io::stdin().lock()) {
        Ok(input) => input,
        Err(e) => return fatal(format!("reading job: {e}")),
    };
    let job: Job = match serde_json::from_slice(&input) {
        Ok(j) => j,
        // serde_json's message can quote the input; report only its category and position.
        Err(e) => {
            return fatal(format!(
                "parsing job: {:?} error at line {} column {}",
                e.classify(),
                e.line(),
                e.column()
            ));
        }
    };
    drop(input);
    if job.protocol_version != protocol::VERSION || job.release != protocol::RELEASE {
        return fatal(format!(
            "incompatible worker job: supervisor protocol {} and release {}, worker protocol {} and release {}",
            job.protocol_version,
            job.release,
            protocol::VERSION,
            protocol::RELEASE
        ));
    }
    crate::logging::set_verbosity(job.verbosity);
    log::debug!("worker: running job for run {}", job.run_id);
    execute(job)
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

fn execute(job: Job) -> Exit {
    let privileges: [String; 2] = ["SeBackupPrivilege".into(), "SeSecurityPrivilege".into()];
    let failed = crate::platform::enable_privileges(&privileges);
    if !failed.is_empty() {
        // Report this before opening the repository so it survives a fatal exit.
        send(&Msg::Warning {
            message: format!("could not enable {}", failed.join(", ")),
        });
    }
    let diagnostics = BackupDiagnostics::default();
    let repo = match crate::repo::open(
        &job.repository,
        &job.repository_options,
        // Opening with the supervisor's key skips key files and the KDF.
        &{
            let credentials = hodd_repo::Credentials::master_key(job.master_key.bytes());
            drop(job.master_key);
            credentials
        },
        Some(job.cache_dir.clone()),
        diagnostics.clone(),
        std::sync::Arc::new(send_read_warning),
        // The supervisor bounds the worker by killing it.
        None,
    ) {
        Ok(r) => r,
        Err((_, msg)) => return fatal(msg),
    };
    let opened = repo.config().id.to_hex();
    if opened.as_str() != job.repository_id {
        return fatal(format!(
            "repository at {} is now {}, not the {} the supervisor opened",
            job.repository,
            opened.as_str(),
            job.repository_id
        ));
    }
    let repo = match repo.to_indexed_ids() {
        Ok(r) => r,
        Err(e) => return fatal(e.display_log()),
    };
    // Decoding the job validated the rules and compiled the matcher.
    let excludes = job.excludes.clone().into_set();
    let resolver = match &job.resolver {
        ResolverSpec::Live => AnyResolver::Live(LiveResolver),
        // Deserialising the job validated the map.
        ResolverSpec::Shadow { map } => AnyResolver::Shadow(map.clone()),
        ResolverSpec::Prefix { maps } => AnyResolver::Prefix(
            maps.iter()
                .map(|(from, to)| PrefixResolver::new(from, to))
                .collect(),
        ),
    };
    let src = ShadowSource::new(job.roots.clone(), resolver, excludes);
    let notes = src.notes();

    let program_version = format!("hodd {}", env!("CARGO_PKG_VERSION"));
    let mut snap_opts = SnapshotOptions::default()
        .host(job.host.clone())
        .command(program_version.clone());
    for t in &job.tags {
        snap_opts = match snap_opts.add_tags(t) {
            Ok(o) => o,
            Err(e) => return fatal(e.display_log()),
        };
    }
    let mut snap = match snap_opts.to_snapshot() {
        Ok(s) => s,
        Err(e) => return fatal(e.display_log()),
    };
    snap.program_version = program_version;
    // Read the supervisor's chosen snapshot once.
    // An unreadable parent snapshot triggers a warning and a full source read.
    let mut parent_warning = None;
    let parent = match &job.parent {
        None => None,
        Some(id) => {
            let id = match id.parse::<Id>() {
                Ok(id) => SnapshotId::from(id),
                Err(e) => return fatal(e.display_log()),
            };
            match repo.get_snapshot(&id, MAX_STORED_PARENT_SNAPSHOT) {
                Ok(parent) => Some(parent),
                Err(e) => {
                    let warning = format!(
                        "parent {} could not be read ({}); the backup ran without a parent",
                        id.to_hex().as_str(),
                        e.display_log()
                    );
                    parent_warning = Some(warning);
                    None
                }
            }
        }
    };
    let opts = BackupOptions::default().dry_run(job.dry_run);
    // The backup bench's report counts this archive's source work.
    #[cfg(all(feature = "bench-harness", target_os = "linux"))]
    let source_work = std::sync::Arc::new(hodd_repo::SourceWork::default());
    #[cfg(all(feature = "bench-harness", target_os = "linux"))]
    let opts = if std::env::var_os("HODD_BENCH_WORKER_REPORT").is_some() {
        opts.source_work(std::sync::Arc::clone(&source_work))
    } else {
        opts
    };

    fake_hang("before-started");
    // `started` is the publication boundary: the supervisor records `commit = not` only
    // for a run whose whole output it read without this line, so nothing that can POST a
    // snapshot may come before it, and the archive must not run unless it was written.
    if let Err(e) = send_checked(&Msg::Started {}) {
        log::error!("reporting the start of the walk: {e}");
        return Exit::Fatal;
    }
    fake_hang("after-started");
    // The supervisor records and logs warnings from the result. If archiving
    // fails, send the warnings already known to the worker before the fatal message,
    // so they reach status without a result.
    let (snap, parent_outcome) =
        match repo.archive_with_parent_outcome(&opts, parent.as_ref(), &src, snap, &job.roots) {
            Ok(result) => result,
            Err(e) => {
                let notes = notes
                    .groups()
                    .iter()
                    .map(|(kind, group)| render_notes(*kind, group))
                    .collect::<Vec<_>>();
                for message in parent_warning
                    .into_iter()
                    .chain(notes)
                    .chain(diagnostics.changed_file_warning())
                {
                    send(&Msg::Warning { message });
                }
                return fatal(e.display_log());
            }
        };
    let unreadable_root = parent_outcome.unreadable_root();
    if let Some((id, error)) = unreadable_root {
        parent_warning = Some(format!(
            "the tree of parent {} could not be read ({error}); the backup ran without a parent",
            id.to_hex().as_str()
        ));
    }
    // Full ids: hodd-repo's `Display` for ids is the 8-character short form.
    let snapshot_id = (!job.dry_run).then(|| snap.id.to_hex().as_str().to_string());
    // Report publication before the artifact check so the supervisor has the ID even
    // if the worker dies during verification.
    if let Some(id) = &snapshot_id {
        send(&Msg::Committed {
            snapshot_id: id.clone(),
        });
    }

    // Manifest files must be regular files of the stated size in the committed
    // tree. The index loaded above predates the backup, so it is reloaded.
    let artifacts = if job.artifacts.is_empty() || job.dry_run {
        Vec::new()
    } else {
        check_artifacts(&job.artifacts, repo, &snap)
    };

    let s = snap.summary.clone().unwrap_or_default();
    // Parent diagnostics precede the walk notes, which have one line per kind.
    let mut warnings: Vec<String> = parent_warning.into_iter().collect();
    // The unreadable root already has an individual warning above.
    let other_tree_failures = s
        .parent_tree_read_failures
        .saturating_sub(u64::from(unreadable_root.is_some()));
    if other_tree_failures > 0 {
        warnings.push(format!(
            "{other_tree_failures} parent tree lookups could not use a live copy"
        ));
    }
    if s.parent_nodes_rejected > 0 {
        warnings.push(format!(
            "{} parent nodes could not be reused because subtree or file content references were missing or unusable",
            s.parent_nodes_rejected
        ));
    }
    warnings.extend(
        notes
            .groups()
            .iter()
            .map(|(kind, group)| render_notes(*kind, group)),
    );
    let result = build_result(&snap, &s, snapshot_id, warnings, artifacts, &diagnostics);
    #[cfg(all(feature = "bench-harness", target_os = "linux"))]
    if let Some(path) = std::env::var_os("HODD_BENCH_WORKER_REPORT")
        && let Err(err) = write_bench_report(std::path::Path::new(&path), &s, &source_work)
    {
        return fatal(format!("writing worker benchmark report: {err:#}"));
    }
    send(&Msg::Result(result));
    Exit::Ok
}

fn build_result(
    snap: &SnapshotFile,
    s: &SnapshotSummary,
    snapshot_id: Option<String>,
    mut warnings: Vec<String>,
    artifacts: Vec<ArtifactCheck>,
    diagnostics: &BackupDiagnostics,
) -> WorkerResult {
    warnings.extend(diagnostics.changed_file_warning());
    let sample = diagnostics
        .errors
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    WorkerResult {
        snapshot_id,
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
        warnings,
        artifacts,
    }
}

#[cfg(all(feature = "bench-harness", target_os = "linux"))]
fn write_bench_report(
    path: &std::path::Path,
    summary: &hodd_repo::repofile::SnapshotSummary,
    source_work: &hodd_repo::SourceWork,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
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

/// One status warning for a kind of walk note: its full count and the retained samples.
fn render_notes(kind: WalkNoteKind, group: &WalkNoteGroup) -> String {
    let what = match kind {
        WalkNoteKind::BlockedMount => "volume mount folders not read",
        WalkNoteKind::MetadataOnly => "entries backed up as metadata only",
        WalkNoteKind::SecurityDescriptor => "security descriptors not read",
        WalkNoteKind::ExtendedAttributes => "extended attributes not read",
        WalkNoteKind::SecurityDescriptorAndExtendedAttributes => {
            "security descriptors and extended attributes not read"
        }
        WalkNoteKind::SaclDropped => "SACLs not backed up",
        WalkNoteKind::Timestamp => "timestamps omitted",
    };
    render_warning(what, group)
}

fn render_warning(what: &str, group: &WalkNoteGroup) -> String {
    let samples: Vec<String> = group
        .samples
        .iter()
        .map(|sample| match &sample.path {
            Some(path) => format!("{}: {}", path.display(), sample.detail),
            None => sample.detail.clone(),
        })
        .collect();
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
fn check_artifacts(
    artifacts: &[Artifact],
    repo: Repository<IndexedIdsStatus>,
    snap: &hodd_repo::repofile::SnapshotFile,
) -> Vec<ArtifactCheck> {
    let fail = |problem: String| -> Vec<ArtifactCheck> {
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
                "could not reload the repository index: {}",
                e.display_log()
            ));
        }
    };
    artifacts
        .iter()
        .map(|a| {
            let problem = match repo.node_from_snapshot_and_path(snap, &a.path) {
                Err(e) => Some(format!("not in snapshot: {}", e.display_log())),
                Ok(n) if !n.is_file() => Some("not a regular file".to_string()),
                Ok(n) if n.meta.size != a.size => Some(format!(
                    "size {} in snapshot, {} in manifest",
                    n.meta.size, a.size
                )),
                Ok(_) => None,
            };
            ArtifactCheck {
                path: a.path.clone(),
                in_snapshot: problem.is_none(),
                problem,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, io::Cursor, path::PathBuf};

    use anyhow::Context as _;
    use hodd_repo::{
        ConfigOptions, KeyOptions, ReadSource, ReadSourceEntry, ReadSourceError,
        RepositoryBackends, RepositoryOptions,
        backends::LocalBackend,
        repofile::{Metadata, Node, NodeType},
    };

    use super::*;

    struct ChangedFiles;

    impl ReadSource for ChangedFiles {
        type Open = Cursor<[u8; 3]>;
        type Iter = std::vec::IntoIter<Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

        fn entries(&self) -> Self::Iter {
            (0..8)
                .map(|i| {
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
                })
                .collect::<Vec<_>>()
                .into_iter()
        }
    }

    #[test]
    fn changed_file_reads_are_counted_and_sampled_in_worker_result() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let location = dir.path().join("repo");
        let backends = RepositoryBackends::new(Arc::new(LocalBackend::new(
            location.to_str().context("non-UTF-8 repository path")?,
        )));
        let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
        let diagnostics = BackupDiagnostics::default();
        let repo = Repository::new_with_progress(&options, &backends, diagnostics.clone())?
            .init("test", &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let snap = repo.archive(
            &BackupOptions::default(),
            None,
            &ChangedFiles,
            SnapshotOptions::default().to_snapshot()?,
            &[PathBuf::from("/src")],
        )?;
        let summary = snap.summary.as_ref().context("missing snapshot summary")?;
        let result = build_result(&snap, summary, None, vec![], vec![], &diagnostics);

        assert_eq!(result.summary.total_files_processed, 8);
        assert_eq!(result.summary.total_bytes_processed, 24);
        assert_eq!(result.summary.error_count, 0);
        assert!(result.errors.is_empty());
        assert_eq!(result.omitted_errors, 0);
        assert_eq!(result.warnings.len(), 1);
        let warning = &result.warnings[0];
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
}
