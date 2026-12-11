//! `hodd backup`, the supervisor (docs/design.md §6.1, §6.2).
//!
//! Owns the run lock, the journal, hooks, the deadline and the single status writer. The
//! archive runs in a `hodd worker` child that it can kill on the soft deadline without
//! losing the ability to clean up and report.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use hodd_repo::SnapshotListing;
use hodd_repo::jiff::{Timestamp, tz::TimeZone};
use hodd_repo::repofile::SnapshotFile;
use hodd_source::ValidatedExcludes;

use crate::config::{Config, HookWhen, OnFailure, VssMode};
use crate::exit::Exit;
use crate::hooks;
use crate::interrupt;
use crate::journal::{Entry, Journal, Quality, State};
use crate::lock;
use crate::platform::{ChildOutcome, ChildStop, ContainedChild};
use crate::protocol::tags::{HODD_TAG, run_id_of, run_tag};
use crate::protocol::{self, Artifact, FatalKind, Job, Msg, ResolverSpec, WorkerResult};
use crate::status::{self, Cleanup, Commit, LastSuccess, Status, Vss, VssRelease, WriterStatus};
use crate::vss::{self, Release, ShadowSet, Start};

use diagnostics::Diagnostics;

/// How long a killed worker may take to actually exit (design §6.2 step 7).
const REAP_TIMEOUT: Duration = Duration::from_secs(120);
/// How often the wait for the worker's output to end re-reads the console close deadline.
const READER_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, Default)]
pub struct Args {
    pub dry_run: bool,
    pub no_vss: bool,
}

/// Mutable state of one run, turned into `status.json` at the end.
struct Run<'a> {
    cfg: &'a Config,
    roots: Vec<PathBuf>,
    args: Args,
    run_id: String,
    started: Timestamp,
    start: Instant,
    journal: Journal<'a>,
    commit: Commit,
    quality: Option<Quality>,
    cleanup: Cleanup,
    snapshot_id: Option<String>,
    parent_id: Option<String>,
    vss: Vss,
    result: Option<WorkerResult>,
    diagnostics: Diagnostics,
    hooks: Vec<crate::status::HookStatus>,
    artifacts: Vec<Artifact>,
    entries: Vec<Entry>,
    /// The live snapshot set, from step 4 until step 8.
    vss_set: Option<Box<dyn ShadowSet>>,
    vss_release: Option<VssRelease>,
    writers: Vec<WriterStatus>,
    writer_findings: Vec<String>,
    /// The killed worker did not exit: VSS must not be released (step 7).
    worker_stuck: bool,
}

/// Why the supervisor stopped the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Deadline,
    Interrupt,
}

pub fn backup(cfg: &Config, args: Args) -> Exit {
    interrupt::install();
    let exit = backup_inner(cfg, args);
    interrupt::done();
    exit
}

fn backup_inner(cfg: &Config, args: Args) -> Exit {
    // Step 1: lock, maintenance window, journal entry before anything else.
    let mut lock = match lock::acquire(&cfg.state_dir) {
        Ok(Some(l)) => l,
        Ok(None) => {
            log::error!(
                "another hodd run holds {}",
                lock::lock_file(&cfg.state_dir).display()
            );
            return Exit::Locked;
        }
        Err(e) => {
            log::error!("{e:#}");
            return Exit::Fatal;
        }
    };
    let run_id = uuid::Uuid::new_v4().to_string();
    if let Some(w) = cfg.no_start_after {
        let zone = match TimeZone::try_system() {
            Ok(zone) => zone,
            Err(e) => {
                log::warn!(
                    "run {run_id}: no-start-after is using UTC because the system time zone could not be determined: {e}"
                );
                TimeZone::UTC
            }
        };
        // The zoned timestamp shows the local time, UTC offset and zone used for the check.
        let now = Timestamp::now().to_zoned_datetime(zone);
        log::info!("run {run_id}: evaluating no-start-after at {now}");
        if w.contains(
            u32::from(now.hour().unsigned_abs()),
            u32::from(now.minute().unsigned_abs()),
        ) {
            log::error!(
                "run {run_id}: refusing to start inside the maintenance window (no-start-after) at {now}"
            );
            return Exit::Fatal;
        }
    }
    let mut journal = Journal::new(&mut lock);
    if let Err(e) = journal.append(&Entry::new(&run_id, State::Started)) {
        log::error!("run {run_id}: cannot write the run journal: {e:#}");
        return Exit::Fatal;
    }
    log::info!("run {run_id} started");
    let mut run = Run {
        cfg,
        args,
        run_id,
        started: Timestamp::now(),
        start: Instant::now(),
        roots: hodd_source::canonical_roots(&cfg.roots),
        journal,
        commit: Commit::Not,
        quality: None,
        cleanup: Cleanup::Ok,
        snapshot_id: None,
        parent_id: None,
        vss: Vss::Off,
        result: None,
        diagnostics: Diagnostics::default(),
        hooks: Vec::new(),
        artifacts: Vec::new(),
        entries: Vec::new(),
        vss_set: None,
        vss_release: None,
        writers: Vec::new(),
        writer_findings: Vec::new(),
        worker_stuck: false,
    };
    let exit = run.main();
    // Step 8, after the worker is gone (or known stuck), before the after hooks.
    run.release_vss();
    run.finish(exit)
}

impl Run<'_> {
    fn deadline(&self) -> Instant {
        self.start + self.cfg.max_runtime
    }

    fn soft_deadline(&self) -> Instant {
        self.deadline() - self.cfg.cleanup_budget
    }

    fn deadline_before(&mut self, step: &str) -> Exit {
        self.diagnostics.stopped(format!(
            "run {}: worker deadline expired before {step} ({}s max-runtime with {}s reserved for cleanup)",
            self.run_id,
            self.cfg.max_runtime.as_secs(),
            self.cfg.cleanup_budget.as_secs()
        ));
        Exit::Timeout
    }

    /// After a REST step before the worker: exit 130 on Ctrl-C, exit 20 when the soft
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

    fn main(&mut self) -> Exit {
        let cfg = self.cfg;
        // Aliases the lexical check at config time could not see (design §2).
        // Keep incomplete identity checks visible even if no overlap could be proven.
        match hodd_source::check_aliases(&self.roots) {
            Ok(skipped) => {
                for root in skipped {
                    self.diagnostics.warn(root.to_string());
                }
            }
            Err(e) => {
                self.diagnostics.error(e.to_string());
                return Exit::Fatal;
            }
        }
        let password = match crate::password::load(
            &cfg.repository.password_file,
            cfg.repository.password_format,
        ) {
            Ok(p) => protocol::Password::new(p),
            Err(e) => {
                self.diagnostics.error(format!("{e:#}"));
                return Exit::Fatal;
            }
        };
        let (read_warnings_tx, read_warnings_rx) = mpsc::channel();
        let read_warnings: hodd_repo::ReadWarningSink = std::sync::Arc::new(move |warning| {
            _ = read_warnings_tx.send(warning);
        });
        // REST waits before the worker end at the soft deadline or on Ctrl-C (design §6.2).
        let budget = crate::rest::Budget::new(self.soft_deadline());
        let probed = cfg.repository_location.probe(
            &cfg.repository.options,
            Some(&read_warnings),
            Some(&budget),
        );
        for warning in read_warnings_rx.try_iter() {
            self.diagnostics.repository_warning(warning);
        }
        if let Err((code, msg)) = probed {
            if let Some(exit) = self.preflight_stopped(&budget, "the repository probe", &msg) {
                return exit;
            }
            self.diagnostics.error(msg);
            return code;
        }

        // Step 2: reconcile unresolved runs; step 5 (parent) needs the same listing.
        let listed = crate::repo::open(
            &cfg.repository.url,
            &cfg.repository.options,
            password.as_ref(),
            Some(cfg.cache_dir()),
            hodd_repo::NoProgressBars,
            read_warnings,
            Some(budget.clone()),
        )
        .map(|repo| {
            // Taken before anything else can fail, so it reaches status whatever follows.
            if let Some(warning) = crate::repo::passed_over_keys_warning(&repo) {
                self.diagnostics.warn(warning);
            }
            repo.get_all_snapshots()
        });
        for warning in read_warnings_rx.try_iter() {
            self.diagnostics.repository_warning(warning);
        }
        // Checked before the outcome: a listing cut short by the budget is not evidence.
        let cut = match &listed {
            Err((_, msg)) => msg.clone(),
            Ok(Err(e)) => e.display_log(),
            Ok(Ok(_)) => String::new(),
        };
        if let Some(exit) = self.preflight_stopped(&budget, "the snapshot listing", &cut) {
            return exit;
        }
        let snaps = match listed {
            Ok(listing) => match listing {
                Ok(s) => {
                    for (id, e) in &s.unreadable {
                        self.diagnostics.warn(format!(
                            "snapshot file {} is unreadable, left out of the listing: {}",
                            id.to_hex().as_str(),
                            e.display_log()
                        ));
                    }
                    Some(s)
                }
                Err(e) => {
                    self.diagnostics
                        .warn(format!("listing snapshots failed: {}", e.display_log()));
                    None
                }
            },
            Err((code, msg)) => {
                self.diagnostics.error(msg);
                return code;
            }
        };
        self.entries = match self.journal.latest() {
            Ok(read) => {
                for warning in read.warnings {
                    self.diagnostics.warn(warning);
                }
                read.entries
            }
            Err(e) => {
                self.diagnostics.warn(format!(
                    "reading journal failed; skipping reconciliation and parent selection: {e:#}"
                ));
                Vec::new()
            }
        };
        if let Some(snaps) = &snaps {
            self.reconcile(snaps);
        }
        let parent = snaps
            .as_ref()
            .and_then(|s| self.select_parent(&s.snapshots));
        match &parent {
            Some(p) => log::info!("parent snapshot {p}"),
            None => log::info!("no hodd parent: reading all files"),
        }

        if interrupt::requested() {
            return self.interrupted();
        }
        let excludes = match self.excludes() {
            Ok(excludes) => excludes,
            Err(exit) => return exit,
        };

        // Step 3: before-snapshot hooks.
        // Keep HODD_RESULT set to an empty string for before-snapshot hook scripts.
        let hook_abort = self.run_hooks(HookWhen::BeforeSnapshot, "");
        if interrupt::requested() {
            return self.interrupted();
        }
        if hook_abort {
            return Exit::HookAbort;
        }

        // Step 4: VSS.
        let resolver = match self.start_vss() {
            Ok(r) => r,
            Err(exit) => return exit,
        };
        if interrupt::requested() {
            return self.interrupted();
        }

        // Step 6-7: worker.
        let mut tags = vec![HODD_TAG.to_string(), run_tag(&self.run_id)];
        tags.extend(cfg.tags.iter().filter(|t| *t != HODD_TAG).cloned());
        let job = Job {
            protocol_version: protocol::VERSION,
            release: protocol::RELEASE.into(),
            verbosity: crate::logging::verbosity(),
            run_id: self.run_id.clone(),
            repository: cfg.repository.url.clone(),
            repository_options: cfg.repository.options.clone(),
            password,
            cache_dir: cfg.cache_dir(),
            roots: self.roots.clone(),
            resolver,
            excludes,
            host: cfg.host.clone(),
            tags,
            parent,
            artifacts: self.artifacts.clone(),
            dry_run: self.args.dry_run,
        };
        self.run_worker(&job)
    }

    fn interrupted(&mut self) -> Exit {
        self.diagnostics
            .stopped(format!("run {}: interrupted", self.run_id));
        Exit::Interrupted
    }

    /// The job's exclude rules: the config's, plus (with the `windows-system` preset, on
    /// Windows) the host's `FilesNotToBackup` entries (design §4.1). Unusable entries are
    /// skipped with a warning. The full job rules are validated here, before handoff; a
    /// failure stops the run.
    fn excludes(&mut self) -> Result<ValidatedExcludes, Exit> {
        let mut rules = self.cfg.excludes.rules().clone();
        rules.host_paths = crate::platform::exclude_host_paths();
        // Off Windows there are no host directories and nothing to warn about.
        if cfg!(windows) {
            for warning in lost_host_patterns(&rules) {
                self.diagnostics.warn(warning);
            }
        }
        if rules
            .presets
            .iter()
            .any(|p| p == hodd_source::WINDOWS_SYSTEM_PRESET)
        {
            self.add_files_not_to_backup(&mut rules);
        }
        ValidatedExcludes::try_from(rules).map_err(|e| {
            self.diagnostics
                .error(format!("run {}: job exclusions: {e}", self.run_id));
            Exit::Fatal
        })
    }

    fn add_files_not_to_backup(&mut self, rules: &mut hodd_source::ExcludeRules) {
        let values = match crate::platform::files_not_to_backup() {
            Ok(v) => v,
            Err(e) => {
                self.diagnostics
                    .warn(format!("reading FilesNotToBackup failed: {e}"));
                return;
            }
        };
        let (globs, skipped) = hodd_source::fntb::to_globs(&values, &rules.host_paths, |name| {
            std::env::var(name).ok()
        });
        for warning in skipped {
            self.diagnostics.warn(warning);
        }
        // Normal path: the whole set compiles together. Otherwise check each entry so the
        // unusable ones are skipped with a warning and the rest are kept.
        let mut combined = rules.clone();
        combined.system_globs.extend(globs.iter().cloned());
        if hodd_source::ExcludeSet::compile(&combined).is_ok() {
            *rules = combined;
            return;
        }
        for g in globs {
            let one = hodd_source::ExcludeRules {
                system_globs: vec![g.clone()],
                ..hodd_source::ExcludeRules::default()
            };
            match hodd_source::ExcludeSet::compile(&one) {
                Ok(_) => rules.system_globs.push(g),
                Err(e) => self.diagnostics.warn(format!("FilesNotToBackup: {e}")),
            }
        }
    }

    /// Step 4. `Ok(resolver)` for the worker; `Err(exit)` when `required` cannot be met.
    fn start_vss(&mut self) -> Result<ResolverSpec, Exit> {
        let cfg = self.cfg;
        let mode = if self.args.no_vss {
            VssMode::Off
        } else {
            cfg.vss
        };
        let provider = vss::system();
        let writers = vss::writer_policy(&cfg.vss_writers);
        let timeout = self
            .soft_deadline()
            .saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(self.deadline_before("VSS"));
        }
        let opts = vss::Options { writers, timeout };
        match vss::start(mode, &*provider, &self.roots, &opts) {
            Start::Off => {
                self.vss = Vss::Off;
                Ok(ResolverSpec::Live)
            }
            Start::Fallback(f) => {
                self.vss = Vss::Fallback;
                self.writer_findings.extend(f.findings);
                self.diagnostics.warn(format!(
                    "run {}: VSS snapshot set failed, reading live files: {}",
                    self.run_id, f.message
                ));
                Ok(ResolverSpec::Live)
            }
            Start::Failed(f) => {
                self.vss_release = Some(VssRelease::Failed);
                self.writer_findings.extend(f.findings);
                self.diagnostics.error(format!(
                    "run {}: VSS snapshot set failed: {}",
                    self.run_id, f.message
                ));
                Err(Exit::VssFailed)
            }
            Start::Shadow(set) => {
                let c = set.created();
                self.vss = Vss::Used;
                self.writers.extend(c.writers.iter().cloned());
                self.writer_findings.extend(c.findings.iter().cloned());
                let label = c.label();
                for warning in &c.warnings {
                    self.diagnostics.warn(format!("{label}: {warning}"));
                }
                let resolver = c.resolver.clone();
                log::info!("run {}: {label} created", self.run_id);
                self.vss_set = Some(set);
                Ok(resolver)
            }
        }
    }

    /// Step 8: `complete()` if the worker reported a committed snapshot, else `abort()`,
    /// bounded by `vss-cleanup-timeout`. Never while the worker may still read (step 7).
    fn release_vss(&mut self) {
        let Some(set) = self.vss_set.take() else {
            return;
        };
        let label = set.created().label();
        if self.worker_stuck {
            // Not released: closing the job handle at process exit kills the worker, and the
            // non-persistent set goes with the last reference (design-vss.md §3.4).
            std::mem::forget(set);
            self.vss_release = Some(VssRelease::Left);
            self.diagnostics
                .warn(format!("{label} not released: the worker did not exit"));
            return;
        }
        let close = interrupt::close_deadline();
        if close.is_some_and(|c| c <= Instant::now()) {
            // A console close left no time. Dropping the set would signal abort, the wrong
            // operation for a committed run; process exit releases it (design-vss.md §3.4).
            std::mem::forget(set);
            self.vss_release = Some(VssRelease::Left);
            self.diagnostics
                .warn(format!("{label} not released: the console is closing"));
            return;
        }
        let committed = self.commit == Commit::Committed;
        match vss::release(set, committed, self.cfg.vss_cleanup_timeout) {
            Release::Completed(f) | Release::Aborted(f) => {
                self.vss_release = Some(if committed {
                    VssRelease::Completed
                } else {
                    VssRelease::Aborted
                });
                self.writers.extend(f.writers);
                if !f.ok {
                    self.cleanup = self.cleanup.max(Cleanup::Warnings);
                    for message in f.messages {
                        self.diagnostics.warn(format!("{label}: {message}"));
                    }
                }
            }
            Release::SpawnFailed(err) => {
                // Use the existing status value for an unconfirmed release. Dropping the
                // set signals abort, but we could not confirm that it finished.
                self.vss_release = Some(VssRelease::Unfinished);
                self.cleanup = self.cleanup.max(Cleanup::VssUnfinished);
                self.diagnostics.warn(format!(
                    "{label}: could not start the release thread; abort was signalled without waiting: {err}"
                ));
            }
            Release::Unfinished { completing } => {
                self.vss_release = Some(VssRelease::Unfinished);
                self.cleanup = self.cleanup.max(Cleanup::VssUnfinished);
                let bound = if interrupt::close_deadline().is_some() {
                    "the console close grace".to_string()
                } else {
                    format!("{}s", self.cfg.vss_cleanup_timeout.as_secs())
                };
                self.diagnostics.warn(format!(
                    "{label}: {} did not return within {bound}; process exit releases the set",
                    if completing { "complete" } else { "abort" },
                ));
            }
        }
    }

    /// Design §6.2 step 2: every `started`/`unknown` run is looked up by its run tag.
    /// A run not found is `not` only if the listing is complete; otherwise its snapshot
    /// may be one of the unreadable files, and it stays unresolved.
    fn reconcile(&mut self, listing: &SnapshotListing) {
        let snaps = &listing.snapshots;
        let open: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.is_unresolved() && e.run_id != self.run_id)
            .map(|e| e.run_id.clone())
            .collect();
        for id in open {
            let tag = run_tag(&id);
            let found = snaps.iter().find(|s| s.tags.contains(&tag));
            let mut e = match found {
                Some(s) => {
                    // Freshness must use the snapshot time even if we discover it
                    // much later.
                    let mut e = Entry::at(&id, State::Committed, s.time.timestamp());
                    e.snapshot_id = Some(s.id.to_hex().as_str().to_string());
                    e.quality = Some(match &s.summary {
                        Some(sum)
                            if sum.error_count == 0
                                && sum.unrepaired_trees == 0
                                && !s.tags.contains(hodd_repo::UNREPAIRED_TREES_TAG) =>
                        {
                            Quality::Complete
                        }
                        _ => Quality::Partial,
                    });
                    e
                }
                None if listing.is_complete() => Entry::new(&id, State::Not),
                None => {
                    log::info!("run {id} left unresolved: the snapshot listing is incomplete");
                    continue;
                }
            };
            e.reconciled = true;
            if let Err(err) = self.journal.append(&e) {
                self.diagnostics
                    .warn(format!("recording reconciliation for run {id}: {err:#}"));
                continue;
            }
            log::info!("run {id} reconciled as {}", e.state);
            if let Some(slot) = self.entries.iter_mut().find(|x| x.run_id == id) {
                *slot = e;
            }
        }
    }

    /// Paths as recorded in `snapshot.paths`.
    fn root_strings(&self) -> BTreeSet<String> {
        self.roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    /// Design §6.2 step 5: newest snapshot tagged `hodd` whose run tag the journal knows
    /// as committed-complete, same host, same paths. Never a restic-made snapshot.
    fn select_parent(&self, snaps: &[SnapshotFile]) -> Option<String> {
        let good: BTreeSet<&str> = self
            .entries
            .iter()
            .filter(|e| e.is_good())
            .map(|e| e.run_id.as_str())
            .collect();
        let paths = self.root_strings();
        snaps
            .iter()
            .filter(|s| s.tags.contains(HODD_TAG))
            .filter(|s| {
                s.tags
                    .iter()
                    .filter_map(|t| run_id_of(t))
                    .any(|id| good.contains(id))
            })
            .filter(|s| s.hostname == self.cfg.host)
            .filter(|s| s.paths.iter().cloned().collect::<BTreeSet<_>>() == paths)
            .max_by_key(|s| s.time.timestamp())
            .map(|s| s.id.to_hex().as_str().to_string())
    }

    /// Runs the hooks of one phase. Returns true if an `abort` hook failed.
    fn run_hooks(&mut self, when: HookWhen, result: &str) -> bool {
        let cfg = self.cfg;
        let run_dir = cfg.run_dir(&self.run_id);
        for h in cfg.hooks.iter().filter(|h| h.when == when) {
            if interrupt::close_deadline().is_some() {
                // A console close: no new hook gets the little time left.
                self.diagnostics
                    .warn(format!("hook {} not run: the console is closing", h.name));
                continue;
            }
            let limit = match when {
                HookWhen::BeforeSnapshot => self.soft_deadline(),
                _ => self.deadline(),
            };
            let budget = limit.saturating_duration_since(Instant::now());
            log::info!("hook {} ({})", h.name, hooks::phase(when));
            let o = hooks::run(h, &self.run_id, &run_dir, result, budget, &self.roots);
            let ok = o.status.ok;
            if let Some(e) = &o.status.error {
                // The hook runner does not log failures; the phase and policy choose
                // the severity, and recording logs it.
                let msg = format!("hook {}: {e}", h.name);
                if when == HookWhen::BeforeSnapshot && h.on_failure == OnFailure::Abort {
                    self.diagnostics.error(msg);
                } else {
                    self.diagnostics.warn(msg);
                }
            }
            self.artifacts.extend(o.artifacts);
            self.hooks.push(o.status);
            if !ok {
                if when != HookWhen::BeforeSnapshot {
                    self.cleanup = self.cleanup.max(Cleanup::Warnings);
                } else if h.on_failure == OnFailure::Abort {
                    return true;
                }
            }
        }
        false
    }

    /// On failure, also says whether no worker process can still be running.
    fn spawn_worker(job: &Job) -> Result<ContainedChild, (std::io::Error, bool)> {
        // The serialized job holds the password; wipe it once written to the worker.
        let text = zeroize::Zeroizing::new(
            serde_json::to_vec(job).map_err(|e| (std::io::Error::other(e), true))?,
        );
        let exe = std::env::current_exe().map_err(|e| (e, true))?;
        let mut command = Command::new(exe);
        command
            .arg("worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = crate::platform::spawn_contained(&mut command, REAP_TIMEOUT)
            .map_err(|e| (e.error, e.gone))?;
        let mut stdin = child.take_stdin().expect("piped");
        if let Err(e) = stdin.write_all(&text) {
            drop(stdin);
            let gone = child.stop(REAP_TIMEOUT);
            return Err((e, matches!(gone, Ok(true))));
        }
        drop(stdin);
        Ok(child)
    }

    fn run_worker(&mut self, job: &Job) -> Exit {
        if Instant::now() >= self.soft_deadline() {
            return self.deadline_before("worker start");
        }
        let mut child = match Self::spawn_worker(job) {
            Ok(c) => c,
            Err((e, gone)) => {
                self.diagnostics
                    .error(format!("run {}: starting worker: {e}", self.run_id));
                if !gone {
                    // No VSS release while it may still read (design §6.2 step 7).
                    self.diagnostics
                        .error("worker exit unconfirmed after a failed start".into());
                    self.cleanup = self.cleanup.max(Cleanup::WorkerStuck);
                    self.worker_stuck = true;
                }
                return Exit::Fatal;
            }
        };
        let stdout = child.take_stdout().expect("piped");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            // Longest prefix of an unreadable line echoed to the log.
            const ECHO: usize = 200;
            for line in BufReader::new(stdout).lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(e) => {
                        // Reaches status as a worker warning; the run outcome still
                        // depends on what the worker reported before this.
                        _ = tx.send(Msg::Warning {
                            message: format!("reading worker output failed: {e}"),
                        });
                        break;
                    }
                };
                match serde_json::from_str::<Msg>(&line) {
                    Ok(m) => {
                        if tx.send(m).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let end = line
                            .char_indices()
                            .map(|(i, _)| i)
                            .nth(ECHO)
                            .unwrap_or(line.len());
                        let more = if end < line.len() { " ..." } else { "" };
                        log::warn!(
                            "worker said something unreadable ({e}): {}{more}",
                            &line[..end]
                        );
                    }
                }
            }
        });

        let mut started = false;
        let mut fatal: Option<(FatalKind, String)> = None;
        let mut stopped: Option<Stop> = None;
        let now = Instant::now();
        let limit = self.soft_deadline().saturating_duration_since(now);
        // Supervision kills the worker's process group (anything left in it) before it
        // returns, whether the worker exited or was stopped.
        let outcome = child.supervise(now, limit, REAP_TIMEOUT, || {
            self.drain(&rx, &mut started, &mut fatal)
        });
        let mut exit_status = None;
        let stuck = match outcome {
            ChildOutcome::Exited(status) => {
                exit_status = Some(status);
                false
            }
            ChildOutcome::Stopped { reason, reaped } => {
                match reason {
                    ChildStop::Deadline => stopped = Some(Stop::Deadline),
                    ChildStop::Interrupt => stopped = Some(Stop::Interrupt),
                    ChildStop::WaitFailed(e) => {
                        self.diagnostics
                            .error(format!("run {}: waiting for worker: {e}", self.run_id));
                    }
                }
                match reaped {
                    Ok(true) => false,
                    Ok(false) => {
                        let bound = if interrupt::close_deadline().is_some() {
                            "within the console close grace".to_string()
                        } else {
                            format!("after {}s", REAP_TIMEOUT.as_secs())
                        };
                        self.diagnostics.error(format!(
                            "run {}: worker exit unconfirmed {bound}",
                            self.run_id
                        ));
                        true
                    }
                    Err(e) => {
                        self.diagnostics.error(format!(
                            "run {}: could not confirm worker exit: {e}",
                            self.run_id
                        ));
                        true
                    }
                }
            }
        };
        // Joining the reader waits for the worker's stdout to close, so only after a
        // confirmed exit, and never past a console close's grace.
        let mut report_complete = false;
        if !stuck {
            while !reader.is_finished()
                && interrupt::close_deadline().is_none_or(|c| Instant::now() < c)
            {
                thread::sleep(READER_POLL);
            }
            if reader.is_finished() {
                _ = reader.join();
                report_complete = true;
            }
        }
        self.drain(&rx, &mut started, &mut fatal);
        if stuck {
            // No VSS release while it may still read (design §6.2 step 7).
            self.cleanup = self.cleanup.max(Cleanup::WorkerStuck);
            self.worker_stuck = true;
        }

        // A worker killed by the same Ctrl-C (it shares the console / process group) exits
        // before the loop sees the flag; without a final report that is an interrupt too.
        if stopped.is_none() && interrupt::requested() && self.result.is_none() {
            stopped = Some(Stop::Interrupt);
        }
        if let Some(stop) = stopped {
            if self.commit != Commit::Committed {
                // Before `started` the worker cannot have posted a snapshot; but without
                // its whole output (exit unconfirmed, or reading cut short by a console
                // close) a `started` may still be unread.
                self.commit = if started || !report_complete {
                    Commit::Unknown
                } else {
                    Commit::Not
                };
            }
            return match stop {
                Stop::Deadline => {
                    self.diagnostics.stopped(format!(
                        "run {}: worker stopped after {}s when the deadline expired ({}s max-runtime with {}s reserved for cleanup)",
                        self.run_id,
                        self.start.elapsed().as_secs(),
                        self.cfg.max_runtime.as_secs(),
                        self.cfg.cleanup_budget.as_secs()
                    ));
                    Exit::Timeout
                }
                Stop::Interrupt => self.interrupted(),
            };
        }
        if let Some((kind, msg)) = fatal {
            self.diagnostics.error(msg);
            if self.commit == Commit::Committed {
                self.quality = Some(Quality::Partial);
                return Exit::Partial;
            }
            // A failure after the walk started may be a snapshot POST that the server
            // stored before the reply was lost (design §6.3).
            self.commit = if started {
                Commit::Unknown
            } else {
                Commit::Not
            };
            return kind.into();
        }
        let Some(r) = self.result.as_ref() else {
            let outcome = match exit_status {
                Some(status) => status.to_string(),
                None => "no exit status available".into(),
            };
            if self.commit == Commit::Committed {
                self.diagnostics.error(format!(
                    "run {}: worker ended after commit without a report ({outcome})",
                    self.run_id
                ));
                self.quality = Some(Quality::Partial);
                return Exit::Partial;
            }
            self.commit = if started {
                Commit::Unknown
            } else {
                Commit::Not
            };
            self.diagnostics.error(format!(
                "run {}: worker ended without a report ({outcome})",
                self.run_id
            ));
            return Exit::Fatal;
        };
        self.parent_id.clone_from(&r.parent_id);
        // The worker does not log the warnings it returns; recording them logs them.
        for warning in &r.warnings {
            self.diagnostics.warn(warning.clone());
        }
        let unrepaired = r.summary.unrepaired_trees;
        if unrepaired > 0 {
            self.diagnostics.error(format!(
                "{unrepaired} tree references could not be repaired (snapshot tag {})",
                hodd_repo::UNREPAIRED_TREES_TAG
            ));
        }
        if self.args.dry_run {
            return if r.summary.error_count == 0 && unrepaired == 0 {
                Exit::Ok
            } else {
                Exit::Partial
            };
        }
        let mut partial = r.summary.error_count > 0 || unrepaired > 0;
        for a in &r.artifacts {
            if !a.in_snapshot {
                partial = true;
                self.diagnostics.error(format!(
                    "artifact {} missing from the snapshot: {}",
                    a.path,
                    a.problem.as_deref().unwrap_or("?")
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

    fn drain(
        &mut self,
        rx: &Receiver<Msg>,
        started: &mut bool,
        fatal: &mut Option<(FatalKind, String)>,
    ) {
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Started {} => *started = true,
                Msg::Warning { message } => self.diagnostics.warn(message),
                Msg::RepositoryWarning { warning } => self.diagnostics.repository_warning(warning),
                Msg::Committed { snapshot_id } => {
                    log::info!("snapshot {snapshot_id} saved");
                    self.commit = Commit::Committed;
                    self.snapshot_id = Some(snapshot_id);
                }
                Msg::Result(r) => self.result = Some(r),
                Msg::Fatal { kind, message } => *fatal = Some((kind, message)),
            }
        }
    }

    /// Steps 10-11: after hooks, journal, status.
    fn finish(mut self, mut exit: Exit) -> Exit {
        let result = exit.outcome().hook_result();
        if exit == Exit::Interrupted {
            if self
                .cfg
                .hooks
                .iter()
                .any(|h| h.when != HookWhen::BeforeSnapshot)
            {
                self.diagnostics
                    .warn("after hooks skipped: interrupted".into());
            }
        } else {
            if self.commit == Commit::Committed {
                _ = self.run_hooks(HookWhen::AfterSuccess, result);
            }
            _ = self.run_hooks(HookWhen::AlwaysAfter, result);
        }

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
        if let Err(err) = self.journal.append(&e) {
            self.diagnostics.error(format!("journal: {err:#}"));
        }
        if let Some(slot) = self.entries.iter_mut().find(|x| x.run_id == self.run_id) {
            *slot = e.clone();
        } else {
            self.entries.push(e);
        }

        let last_success = self
            .entries
            .iter()
            .rev()
            .find(|e| e.is_good())
            .map(|e| LastSuccess {
                time: e.time.clone(),
                snapshot_id: e.snapshot_id.clone(),
            });
        let unresolved_runs = self
            .entries
            .iter()
            .filter(|e| e.is_unresolved() && e.run_id != self.run_id)
            .map(|e| e.run_id.clone())
            .collect();
        let result = self.result.take().unwrap_or_default();
        let mut st = Status::new(
            self.cfg.host.clone(),
            self.run_id.clone(),
            self.started.to_string(),
            Timestamp::now().to_string(),
            exit.code(),
            self.commit,
        );
        st.quality = self.quality;
        st.cleanup = self.cleanup;
        st.snapshot_id = self.snapshot_id;
        st.parent_id = self.parent_id;
        st.vss = self.vss;
        st.vss_release = self.vss_release;
        st.writers = self.writers;
        st.writer_findings = self.writer_findings;
        st.summary = result.summary;
        self.diagnostics
            .write_status(&mut st, result.errors, result.omitted_errors);
        st.hooks = self.hooks;
        st.artifacts = result.artifacts;
        st.unresolved_runs = unresolved_runs;
        st.last_success = last_success;
        let json = match status::write(&self.cfg.status_file, &st) {
            Ok(json) => self.cfg.event_log.then_some(Ok(json)),
            Err(err) => {
                let message = format!("run {}: writing status: {err:#}", self.run_id);
                log::error!("{message}");
                if exit == Exit::Ok {
                    exit = Exit::Fatal;
                }
                // After hooks already saw the earlier result. Serialize the updated
                // status so the event agrees with the final process exit.
                st.exit_code = exit.code();
                st.errors.push(message);
                self.cfg
                    .event_log
                    .then(|| serde_json::to_string_pretty(&st))
            }
        };
        if let Some(json) = json {
            match json {
                Ok(json) => {
                    if let Err(err) = crate::eventlog::write(exit, &json) {
                        log::error!("run {}: writing the event log entry: {err}", self.run_id);
                    }
                }
                Err(err) => {
                    log::error!(
                        "run {}: serializing status for the event log: {err}",
                        self.run_id
                    );
                }
            }
        }
        log::info!(
            "run {} finished: exit {}, commit {}, quality {}",
            self.run_id,
            exit.code(),
            self.commit,
            self.quality
                .map_or_else(|| "-".into(), |quality| quality.to_string())
        );
        exit
    }
}

/// One warning per selected preset that loses host-rooted patterns because a host
/// directory it depends on (system root, default profiles directory) is unavailable in
/// `rules.host_paths`. Availability is checked directly, so patterns anchored at extra
/// `ProfileImagePath` entries cannot hide the loss of the default directory.
pub(crate) fn lost_host_patterns(rules: &hodd_source::ExcludeRules) -> Vec<String> {
    use hodd_source::ExcludeHostPaths;
    use hodd_source::excludes::preset;
    // Stand-in directories that make every host-rooted pattern of a preset appear.
    let complete = ExcludeHostPaths {
        system_root: Some(r"C:\Windows".into()),
        profiles_directory: Some(r"C:\Users".into()),
        profile_image_paths: Vec::new(),
    };
    let host = &rules.host_paths;
    let missing = [
        (
            host.system_root().is_none(),
            ExcludeHostPaths {
                system_root: None,
                ..complete.clone()
            },
        ),
        (
            host.profiles_directory().is_none(),
            ExcludeHostPaths {
                profiles_directory: None,
                ..complete.clone()
            },
        ),
    ];
    rules
        .presets
        .iter()
        .filter_map(|name| {
            let full = preset(name, &complete)?.len();
            let lost: usize = missing
                .iter()
                .filter(|(unavailable, _)| *unavailable)
                .filter_map(|(_, without)| preset(name, without))
                .map(|kept| full.saturating_sub(kept.len()))
                .sum();
            (lost > 0).then(|| {
                format!(
                    "exclude preset `{name}`: {lost} host-rooted patterns omitted because the \
                     host directory they depend on is unavailable"
                )
            })
        })
        .collect()
}

/// The run's errors and warnings bound for `status.json`, logged as they are recorded.
/// Terminal output of the commands is `commands::report`, a different channel.
mod diagnostics {
    use hodd_repo::RepositoryWarning;

    use crate::status::Status;

    #[derive(Default)]
    pub(super) struct Diagnostics {
        errors: Vec<String>,
        warnings: Vec<String>,
        cache_write_failures: u64,
        rest_retries: u64,
    }

    impl Diagnostics {
        pub(super) fn error(&mut self, message: String) {
            log::error!("{message}");
            self.errors.push(message);
        }

        /// A controlled stop is a warning in the log and a failure in run status.
        pub(super) fn stopped(&mut self, message: String) {
            log::warn!("{message}");
            self.errors.push(message);
        }

        pub(super) fn warn(&mut self, message: String) {
            log::warn!("{message}");
            self.warnings.push(message);
        }

        pub(super) fn repository_warning(&mut self, warning: RepositoryWarning) {
            match warning {
                RepositoryWarning::RecoveredRead { message }
                | RepositoryWarning::CacheInitFailed { message } => self.warn(message),
                RepositoryWarning::CacheWriteFailed => self.cache_write_failures += 1,
                RepositoryWarning::RestRetry => self.rest_retries += 1,
            }
        }

        pub(super) fn write_status(
            mut self,
            status: &mut Status,
            worker_errors: Vec<String>,
            omitted_errors: u64,
        ) {
            status.errors = self.errors;
            // The worker already logged the individual file errors.
            status.errors.extend(worker_errors);
            if omitted_errors > 0 {
                let message = format!("{omitted_errors} more file errors not shown");
                log::error!("{message}");
                status.errors.push(message);
            }
            if self.cache_write_failures > 0 {
                self.warnings.push(format!(
                    "Repository cache write failures: {}. See the log for details.",
                    self.cache_write_failures
                ));
            }
            if self.rest_retries > 0 {
                self.warnings.push(format!(
                    "Repository REST retries scheduled: {}. See the log for details.",
                    self.rest_retries
                ));
            }
            status.warnings = self.warnings;
        }
    }
}
