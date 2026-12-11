//! `hodd backup`, the supervisor (docs/design.md §6.1, §6.2).
//!
//! Owns the run lock, the journal, hooks, the deadline and the single status writer. The
//! archive runs in a `hodd worker` child that it can kill on the soft deadline without
//! losing the ability to clean up and report.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use hodd_repo::SnapshotListing;
use hodd_repo::jiff::{Timestamp, ZonedDateTime};
use hodd_repo::repofile::SnapshotFile;

use crate::config::{Config, HookWhen, OnFailure, VssMode};
use crate::exit::Exit;
use crate::hooks;
use crate::interrupt;
use crate::journal::{Entry, Journal, Quality, State};
use crate::protocol::{Artifact, FatalKind, Job, Msg, ResolverSpec, WorkerResult};
use crate::status::{self, Commit, LastSuccess, MAX_ERRORS, Status, Vss, WriterStatus};
use crate::vss::{self, Release, ShadowSet, Start};

/// How long a killed worker may take to actually exit (design §6.2 step 7).
const REAP_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, Default)]
pub struct Args {
    pub dry_run: bool,
    pub no_vss: bool,
}

/// Mutable state of one run, turned into `status.json` at the end.
struct Run<'a> {
    cfg: &'a Config,
    args: Args,
    run_id: String,
    started: Timestamp,
    start: Instant,
    journal: Journal,
    commit: Commit,
    quality: Option<Quality>,
    cleanup: Vec<&'static str>,
    snapshot_id: Option<String>,
    parent_id: Option<String>,
    vss: Vss,
    result: Option<WorkerResult>,
    errors: Vec<String>,
    warnings: Vec<String>,
    hooks: Vec<crate::status::HookStatus>,
    artifacts: Vec<Artifact>,
    entries: Vec<Entry>,
    /// The live snapshot set, from step 4 until step 8.
    vss_set: Option<Box<dyn ShadowSet>>,
    vss_release: Option<String>,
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
    let _lock = match crate::lock::acquire(&cfg.lock_file()) {
        Ok(Some(l)) => l,
        Ok(None) => {
            log::error!("another hodd run holds {}", cfg.lock_file().display());
            return Exit::Locked;
        }
        Err(e) => {
            log::error!("{e:#}");
            return Exit::Fatal;
        }
    };
    if let Some(w) = cfg.no_start_after {
        let now = ZonedDateTime::now();
        if w.contains(
            u32::from(now.hour().unsigned_abs()),
            u32::from(now.minute().unsigned_abs()),
        ) {
            log::error!("refusing to start inside the maintenance window (no-start-after)");
            return Exit::Fatal;
        }
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    let journal = Journal::new(&cfg.journal_file());
    if let Err(e) = journal.append(&Entry::new(&run_id, State::Started)) {
        log::error!("cannot write the run journal: {e:#}");
        return Exit::Fatal;
    }
    log::info!("run {run_id} started");
    let mut run = Run {
        cfg,
        args,
        run_id,
        started: Timestamp::now(),
        start: Instant::now(),
        journal,
        commit: Commit::Not,
        quality: None,
        cleanup: Vec::new(),
        snapshot_id: None,
        parent_id: None,
        vss: Vss::Off,
        result: None,
        errors: Vec::new(),
        warnings: Vec::new(),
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

    fn error(&mut self, msg: String) {
        log::error!("{msg}");
        self.errors.push(msg);
    }

    fn main(&mut self) -> Exit {
        let cfg = self.cfg;
        // Aliases the lexical check at config time could not see (design §2).
        if let Err(e) = hodd_source::check_aliases(&cfg.roots) {
            self.error(e.to_string());
            return Exit::Fatal;
        }
        let password = match crate::password::load(
            &cfg.repository.password_file,
            cfg.repository.password_format,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.error(format!("{e:#}"));
                return Exit::Fatal;
            }
        };
        if let Err((code, msg)) = crate::repo::probe(&cfg.repository.url, &cfg.repository.options) {
            self.error(msg);
            return code;
        }

        // Step 2: reconcile unresolved runs; step 5 (parent) needs the same listing.
        let snaps = match crate::repo::open(
            &cfg.repository.url,
            &cfg.repository.options,
            &password,
            Some(cfg.cache_dir()),
            hodd_repo::NoProgressBars,
        ) {
            Ok(repo) => {
                // Taken before anything else can fail, so it reaches status whatever follows.
                if let Some(warning) = crate::repo::passed_over_keys_warning(&repo) {
                    log::warn!("{warning}");
                    self.warnings.push(warning);
                }
                match repo.get_all_snapshots() {
                    Ok(s) => {
                        for (id, e) in &s.unreadable {
                            self.warnings.push(format!(
                                "snapshot file {} is unreadable, left out of the listing: {}",
                                id.to_hex().as_str(),
                                e.display_log()
                            ));
                        }
                        Some(s)
                    }
                    Err(e) => {
                        self.warnings
                            .push(format!("listing snapshots failed: {}", e.display_log()));
                        None
                    }
                }
            }
            Err((code, msg)) => {
                self.error(msg);
                return code;
            }
        };
        self.entries = self.journal.latest().unwrap_or_else(|e| {
            log::warn!("reading journal: {e:#}");
            Vec::new()
        });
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
        let excludes = self.excludes();

        // Step 3: before-snapshot hooks.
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
        let mut tags = vec!["hodd".to_string(), format!("hodd-run={}", self.run_id)];
        tags.extend(cfg.tags.iter().filter(|t| *t != "hodd").cloned());
        let job = Job {
            run_id: self.run_id.clone(),
            repository: cfg.repository.url.clone(),
            repository_options: cfg.repository.options.clone(),
            password,
            cache_dir: Some(cfg.cache_dir()),
            roots: cfg.roots.clone(),
            resolver,
            excludes,
            host: cfg.host.clone(),
            tags,
            parent,
            artifacts: self.artifacts.clone(),
            privileges: vec!["SeBackupPrivilege".into(), "SeSecurityPrivilege".into()],
            dry_run: self.args.dry_run,
        };
        self.run_worker(&job)
    }

    fn interrupted(&mut self) -> Exit {
        self.error("interrupted".into());
        Exit::Interrupted
    }

    /// The job's exclude rules: the config's, plus (with the `windows-system` preset, on
    /// Windows) the host's `FilesNotToBackup` entries (design §4.1). Unusable entries are
    /// skipped with a warning.
    fn excludes(&mut self) -> hodd_source::ExcludeRules {
        let mut rules = self.cfg.excludes.clone();
        if !rules.presets.iter().any(|p| p == "windows-system") {
            return rules;
        }
        let values = match crate::platform::files_not_to_backup() {
            Ok(v) => v,
            Err(e) => {
                self.warnings
                    .push(format!("reading FilesNotToBackup failed: {e}"));
                return rules;
            }
        };
        let (globs, skipped) =
            hodd_source::fntb::to_globs(&values, |name| std::env::var(name).ok());
        self.warnings.extend(skipped);
        for g in globs {
            let one = hodd_source::ExcludeRules {
                system_globs: vec![g.clone()],
                ..hodd_source::ExcludeRules::default()
            };
            match hodd_source::ExcludeSet::compile(&one) {
                Ok(_) => rules.system_globs.push(g),
                Err(e) => self.warnings.push(format!("FilesNotToBackup: {e}")),
            }
        }
        rules
    }

    /// Step 4. `Ok(resolver)` for the worker; `Err(exit)` when `required` cannot be met.
    fn start_vss(&mut self) -> Result<ResolverSpec, Exit> {
        let cfg = self.cfg;
        let mode = if self.args.no_vss {
            VssMode::Off
        } else {
            cfg.vss
        };
        let opts = vss::Options {
            writers: vss::writer_policy(&cfg.vss_writers),
            timeout: self
                .soft_deadline()
                .saturating_duration_since(Instant::now())
                .max(Duration::from_secs(1)),
        };
        let provider = vss::system();
        match vss::start(mode, &*provider, &cfg.roots, &opts) {
            Start::Off => {
                self.vss = Vss::Off;
                Ok(ResolverSpec::Live)
            }
            Start::Fallback(f) => {
                self.vss = Vss::Fallback;
                self.writer_findings.extend(f.findings);
                self.warnings
                    .push(format!("VSS failed, reading live files: {}", f.message));
                Ok(ResolverSpec::Live)
            }
            Start::Failed(f) => {
                self.vss_release = Some("failed".into());
                self.writer_findings.extend(f.findings);
                self.error(format!("VSS snapshot set failed: {}", f.message));
                Err(Exit::VssFailed)
            }
            Start::Shadow(set) => {
                let c = set.created();
                self.vss = Vss::Used;
                self.writers.extend(c.writers.iter().cloned());
                self.writer_findings.extend(c.findings.iter().cloned());
                self.warnings.extend(c.warnings.iter().cloned());
                let resolver = c.resolver.clone();
                log::info!("VSS snapshot set created");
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
        if self.worker_stuck {
            // Not released: closing the job handle at process exit kills the worker, and the
            // non-persistent set goes with the last reference (design-vss.md §3.4).
            std::mem::forget(set);
            self.vss_release = Some("left".into());
            self.warnings
                .push("VSS set not released: the worker did not exit".into());
            return;
        }
        let committed = self.commit == Commit::Committed;
        match vss::release(set, committed, self.cfg.vss_cleanup_timeout) {
            Release::Completed(f) | Release::Aborted(f) => {
                self.vss_release = Some(if committed { "completed" } else { "aborted" }.into());
                self.writers.extend(f.writers);
                if !f.ok {
                    self.cleanup.push("warnings");
                    self.warnings
                        .extend(f.messages.into_iter().map(|m| format!("VSS: {m}")));
                }
            }
            Release::Unfinished { completing } => {
                self.vss_release = Some("unfinished".into());
                self.cleanup.push("vss-unfinished");
                self.warnings.push(format!(
                    "VSS {} did not return within {}s; process exit releases the set",
                    if completing { "complete" } else { "abort" },
                    self.cfg.vss_cleanup_timeout.as_secs()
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
            let tag = format!("hodd-run={id}");
            let found = snaps.iter().find(|s| s.tags.contains(&tag));
            let mut e = match found {
                Some(s) => {
                    let mut e = Entry::new(&id, State::Committed);
                    e.snapshot_id = Some(s.id.to_hex().as_str().to_string());
                    e.quality = Some(match &s.summary {
                        Some(sum) if sum.error_count == 0 => Quality::Complete,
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
            log::info!("run {id} reconciled as {:?}", e.state);
            if let Err(err) = self.journal.append(&e) {
                log::warn!("journal: {err:#}");
                continue;
            }
            if let Some(slot) = self.entries.iter_mut().find(|x| x.run_id == id) {
                *slot = e;
            }
        }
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
        let paths: BTreeSet<String> = self.cfg.root_strings().into_iter().collect();
        snaps
            .iter()
            .filter(|s| s.tags.contains("hodd"))
            .filter(|s| {
                s.tags
                    .iter()
                    .filter_map(|t| t.strip_prefix("hodd-run="))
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
            let limit = match when {
                HookWhen::BeforeSnapshot => self.soft_deadline(),
                _ => self.deadline(),
            };
            let budget = limit.saturating_duration_since(Instant::now());
            log::info!("hook {} ({})", h.name, hooks::phase(when));
            let o = hooks::run(h, &self.run_id, &run_dir, result, budget);
            let ok = o.status.ok;
            if let Some(e) = &o.status.error {
                let msg = format!("hook {}: {e}", h.name);
                if when == HookWhen::BeforeSnapshot && h.on_failure == OnFailure::Abort {
                    self.errors.push(msg);
                } else {
                    self.warnings.push(msg);
                }
            }
            self.artifacts.extend(o.artifacts);
            self.hooks.push(o.status);
            if !ok {
                if when != HookWhen::BeforeSnapshot {
                    self.cleanup.push("warnings");
                } else if h.on_failure == OnFailure::Abort {
                    return true;
                }
            }
        }
        false
    }

    fn spawn_worker(&self, job: &Job) -> std::io::Result<(Child, crate::platform::Containment)> {
        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg("worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let guard = match crate::platform::contain(&child) {
            Ok(g) => g,
            Err(e) => {
                _ = child.kill();
                _ = child.wait();
                return Err(e);
            }
        };
        let mut stdin = child.stdin.take().expect("piped");
        let text = serde_json::to_vec(job).map_err(std::io::Error::other)?;
        stdin.write_all(&text)?;
        drop(stdin);
        Ok((child, guard))
    }

    fn run_worker(&mut self, job: &Job) -> Exit {
        let (mut child, guard) = match self.spawn_worker(job) {
            Ok(c) => c,
            Err(e) => {
                self.error(format!("starting worker: {e}"));
                return Exit::Fatal;
            }
        };
        let stdout = child.stdout.take().expect("piped");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Msg>(&line) {
                    Ok(m) => {
                        if tx.send(m).is_err() {
                            break;
                        }
                    }
                    Err(e) => log::warn!("worker said something unreadable ({e}): {line}"),
                }
            }
        });

        let mut started = false;
        let mut fatal: Option<(FatalKind, String)> = None;
        let mut stopped: Option<Stop> = None;
        let mut stuck = false;
        loop {
            self.drain(&rx, &mut started, &mut fatal);
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => {
                    self.error(format!("waiting for worker: {e}"));
                    break;
                }
            }
            let stop = if Instant::now() >= self.soft_deadline() {
                Some(Stop::Deadline)
            } else if interrupt::requested() {
                Some(Stop::Interrupt)
            } else {
                None
            };
            if let Some(stop) = stop {
                log::error!("{stop:?}: stopping the worker");
                stopped = Some(stop);
                _ = child.kill();
                let t = Instant::now();
                stuck = loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break false,
                        Ok(None) if t.elapsed() < REAP_TIMEOUT => sleep(POLL),
                        _ => break true,
                    }
                };
                break;
            }
            sleep(POLL);
        }
        if !stuck {
            _ = reader.join();
        }
        self.drain(&rx, &mut started, &mut fatal);
        if stuck {
            // The job handle closes at process exit and takes the worker with it; no VSS
            // release while it may still read (design §6.2 step 7).
            self.cleanup.push("worker-stuck");
            self.worker_stuck = true;
            #[allow(clippy::forget_non_drop)] // Drop only exists on Windows
            std::mem::forget(guard);
        } else {
            #[allow(clippy::drop_non_drop)]
            drop(guard);
        }

        // A worker killed by the same Ctrl-C (it shares the console / process group) exits
        // before the loop sees the flag; without a final report that is an interrupt too.
        if stopped.is_none() && interrupt::requested() && self.result.is_none() {
            stopped = Some(Stop::Interrupt);
        }
        if let Some(stop) = stopped {
            if self.commit != Commit::Committed {
                // Before `started` the worker cannot have posted a snapshot.
                self.commit = if started {
                    Commit::Unknown
                } else {
                    Commit::Not
                };
            }
            return match stop {
                Stop::Deadline => {
                    self.error(format!(
                        "deadline: worker stopped after {}s",
                        self.start.elapsed().as_secs()
                    ));
                    Exit::Timeout
                }
                Stop::Interrupt => self.interrupted(),
            };
        }
        if let Some((kind, msg)) = fatal {
            self.error(msg);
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
            return match kind {
                FatalKind::WrongPassword => Exit::WrongPassword,
                FatalKind::RepoMissing => Exit::RepoMissing,
                FatalKind::Other => Exit::Fatal,
            };
        }
        let Some(r) = self.result.clone() else {
            if self.commit == Commit::Committed {
                self.error("worker ended after commit without a report".into());
                self.quality = Some(Quality::Partial);
                return Exit::Partial;
            }
            self.commit = if started {
                Commit::Unknown
            } else {
                Commit::Not
            };
            self.error("worker ended without a report".into());
            return Exit::Fatal;
        };
        self.parent_id.clone_from(&r.parent_id);
        self.warnings.extend(r.warnings.iter().cloned());
        if r.warning_count > r.warnings.len() as u64 {
            self.warnings.push(format!(
                "{} more warnings not shown",
                r.warning_count - r.warnings.len() as u64
            ));
        }
        self.errors.extend(r.errors.iter().cloned());
        if self.args.dry_run {
            return if r.summary.error_count == 0 {
                Exit::Ok
            } else {
                Exit::Partial
            };
        }
        let mut partial = r.summary.error_count > 0 || !r.blocked_roots.is_empty();
        for root in &r.blocked_roots {
            self.errors.push(format!("root {root} was blocked"));
        }
        for a in &r.artifacts {
            if !a.in_snapshot {
                partial = true;
                self.errors.push(format!(
                    "artifact {} missing from the snapshot: {}",
                    a.path,
                    a.problem.as_deref().unwrap_or("?")
                ));
            }
        }
        if r.artifacts.len() != self.artifacts.len() {
            partial = true;
            self.errors
                .push("worker did not check every manifest artifact".into());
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
                Msg::Started => *started = true,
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
        let result = match exit {
            Exit::Ok => "ok",
            Exit::Partial => "partial",
            Exit::Timeout => "timeout",
            _ => "failed",
        };
        if exit == Exit::Interrupted {
            if self
                .cfg
                .hooks
                .iter()
                .any(|h| h.when != HookWhen::BeforeSnapshot)
            {
                self.warnings
                    .push("after hooks skipped: interrupted".into());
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
            self.errors.push(format!("journal: {err:#}"));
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
        self.errors.truncate(MAX_ERRORS);
        self.cleanup.dedup();
        let cleanup = if self.cleanup.contains(&"worker-stuck") {
            "worker-stuck".to_string()
        } else if self.cleanup.contains(&"vss-unfinished") {
            "vss-unfinished".to_string()
        } else if self.cleanup.is_empty() {
            "ok".to_string()
        } else {
            "warnings".to_string()
        };
        let st = Status {
            version: 1,
            host: self.cfg.host.clone(),
            run_id: self.run_id.clone(),
            started: self.started.to_string(),
            finished: Timestamp::now().to_string(),
            exit_code: exit.code(),
            commit: self.commit,
            quality: self.quality,
            cleanup,
            snapshot_id: self.snapshot_id.clone(),
            parent_id: self.parent_id.clone(),
            vss: self.vss,
            vss_release: self.vss_release.clone(),
            writers: self.writers.clone(),
            writer_findings: self.writer_findings.clone(),
            summary: result.summary,
            errors: self.errors.clone(),
            warnings: self.warnings.clone(),
            hooks: self.hooks.clone(),
            artifacts: result.artifacts,
            unresolved_runs,
            last_success,
        };
        if let Err(err) = status::write(&self.cfg.status_file, &st) {
            log::error!("writing status: {err:#}");
            if exit == Exit::Ok {
                exit = Exit::Fatal;
            }
        }
        if self.cfg.event_log {
            let json = serde_json::to_string(&st).unwrap_or_default();
            if let Err(err) = crate::eventlog::write(exit, &json) {
                log::error!("writing the event log entry: {err}");
            }
        }
        log::info!(
            "run {} finished: exit {}, commit {:?}, quality {:?}",
            self.run_id,
            exit.code(),
            self.commit,
            self.quality
        );
        exit
    }
}
