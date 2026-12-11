//! `hodd worker` (docs/design.md §6.1): reads the job from stdin, archives, reports on
//! stdout. It never writes status; the supervisor does.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

use hodd_repo::{
    BackupOptions, Id, Progress, ProgressBars, ProgressType, RusticProgress, SnapshotOptions,
    repofile::SnapshotId,
};
use hodd_source::{ExcludeSet, LiveResolver, PrefixResolver, Resolved, Resolver, ShadowSource};

use crate::exit::Exit;
use crate::protocol::{ArtifactCheck, FatalKind, Job, Msg, ResolverSpec, Summary, WorkerResult};

const MAX_FILE_ERRORS: usize = 20;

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

/// Collects the archiver's per-entry error messages (they are also counted in
/// `summary.error_count` by hodd-repo).
#[derive(Debug, Clone, Default)]
struct Errors(Arc<Mutex<ErrorSample>>);

impl RusticProgress for Errors {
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
        log::warn!("{line}");
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

impl ProgressBars for Errors {
    fn progress(&self, _t: ProgressType, _prefix: &str) -> Progress {
        Progress::new(self.clone())
    }
}

/// The resolver the job asks for (design §6.1).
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
    let mut out = std::io::stdout().lock();
    if let Ok(line) = serde_json::to_string(m) {
        _ = writeln!(out, "{line}");
        _ = out.flush();
    }
}

fn fatal(kind: FatalKind, message: String) -> Exit {
    log::error!("{message}");
    send(&Msg::Fatal { kind, message });
    match kind {
        FatalKind::WrongPassword => Exit::WrongPassword,
        FatalKind::RepoMissing => Exit::RepoMissing,
        FatalKind::Other => Exit::Fatal,
    }
}

pub fn run() -> Exit {
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        return fatal(FatalKind::Other, format!("reading job: {e}"));
    }
    let job: Job = match serde_json::from_str(&input) {
        Ok(j) => j,
        Err(e) => return fatal(FatalKind::Other, format!("parsing job: {e}")),
    };
    drop(input);
    execute(&job)
}

fn execute(job: &Job) -> Exit {
    let failed = crate::platform::enable_privileges(&job.privileges);
    if cfg!(windows) && !failed.is_empty() {
        log::warn!("could not enable {}", failed.join(", "));
    }
    let errors = Errors::default();
    let repo = match crate::repo::open(
        &job.repository,
        &job.repository_options,
        &job.password,
        job.cache_dir.clone(),
        errors.clone(),
    ) {
        Ok(r) => r,
        Err((code, msg)) => {
            let kind = match code {
                Exit::WrongPassword => FatalKind::WrongPassword,
                Exit::RepoMissing => FatalKind::RepoMissing,
                _ => FatalKind::Other,
            };
            return fatal(kind, msg);
        }
    };
    // Log only: the supervisor's own open puts its findings in status.
    if let Some(warning) = crate::repo::passed_over_keys_warning(&repo) {
        log::warn!("{warning}");
    }
    let repo = match repo.to_indexed_ids() {
        Ok(r) => r,
        Err(e) => return fatal(FatalKind::Other, e.display_log()),
    };
    let excludes = match ExcludeSet::compile(&job.excludes) {
        Ok(x) => x,
        Err(e) => return fatal(FatalKind::Other, e.to_string()),
    };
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
            Err(e) => return fatal(FatalKind::Other, e.display_log()),
        };
    }
    let mut snap = match snap_opts.to_snapshot() {
        Ok(s) => s,
        Err(e) => return fatal(FatalKind::Other, e.display_log()),
    };
    snap.program_version = program_version;
    // Never hodd-repo's own parent selection: the supervisor's exact id, read here once,
    // or none (design §6.2 step 5). A parent that cannot be read is a warning, not a
    // failure: the backup runs without one.
    let mut parent_warning = None;
    let parent = match &job.parent {
        None => None,
        Some(id) => {
            let id = match id.parse::<Id>() {
                Ok(id) => SnapshotId::from(id),
                Err(e) => return fatal(FatalKind::Other, e.display_log()),
            };
            match repo.get_snapshot(&id) {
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

    send(&Msg::Started);
    // Parent warnings reach the log through the supervisor, which records and logs the
    // result's warnings; only a run that ends without a result logs them here.
    let snap = match repo.archive(&opts, parent.as_ref(), &src, snap, &job.roots) {
        Ok(s) => s,
        Err(e) => {
            if let Some(warning) = &parent_warning {
                log::warn!("{warning}");
            }
            return fatal(FatalKind::Other, e.display_log());
        }
    };
    // A parent read but whose root tree could not be: the archive leaves it out of the
    // lineage (nothing was compared against it). The cause is in the log.
    if let Some(parent) = &parent
        && snap.parent.is_none()
    {
        let warning = format!(
            "the tree of parent {} could not be read (see the log); the backup ran without a parent",
            parent.id.to_hex().as_str()
        );
        parent_warning = Some(warning);
    }
    // Full ids: hodd-repo's `Display` for ids is the 8-character short form.
    let snapshot_id = (!job.dry_run).then(|| snap.id.to_hex().as_str().to_string());
    if let Some(id) = &snapshot_id {
        send(&Msg::Committed {
            snapshot_id: id.clone(),
        });
    }

    // Manifest files must be regular files of the stated size in the committed tree
    // (design §5). The index loaded above predates the backup, so reopen.
    let artifacts = if job.artifacts.is_empty() || job.dry_run {
        Vec::new()
    } else {
        check_artifacts(job, &snap)
    };

    let s = snap.summary.clone().unwrap_or_default();
    let (mut warnings, mut warning_count) = notes.warnings();
    if let Some(warning) = parent_warning {
        // first, so the cap on the source's warnings cannot drop it
        warnings.insert(0, warning);
        warning_count += 1;
    }
    let sample = errors
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let result = WorkerResult {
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
        warning_count,
        blocked_roots: notes.blocked_roots(),
        artifacts,
    };
    send(&Msg::Result(result));
    Exit::Ok
}

fn check_artifacts(job: &Job, snap: &hodd_repo::repofile::SnapshotFile) -> Vec<ArtifactCheck> {
    let fail = |problem: String| -> Vec<ArtifactCheck> {
        job.artifacts
            .iter()
            .map(|a| ArtifactCheck {
                path: a.path.clone(),
                in_snapshot: false,
                problem: Some(problem.clone()),
            })
            .collect()
    };
    let repo = match crate::repo::open(
        &job.repository,
        &job.repository_options,
        &job.password,
        job.cache_dir.clone(),
        hodd_repo::NoProgressBars,
    )
    .map_err(|(_, m)| m)
    .and_then(|r| {
        // logged before indexing, so an indexing failure cannot drop it
        if let Some(warning) = crate::repo::passed_over_keys_warning(&r) {
            log::warn!("{warning}");
        }
        r.to_indexed_ids().map_err(|e| e.display_log())
    }) {
        Ok(r) => r,
        Err(e) => return fail(format!("could not reopen repository: {e}")),
    };
    job.artifacts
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
