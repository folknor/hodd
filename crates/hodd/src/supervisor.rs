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

use rustic_core::jiff::{Timestamp, Zoned};
use rustic_core::repofile::SnapshotFile;

use crate::config::{Config, HookWhen, OnFailure, VssMode};
use crate::exit::Exit;
use crate::hooks;
use crate::journal::{Entry, Journal, Quality, State};
use crate::protocol::{Artifact, FatalKind, Job, Msg, ResolverSpec, WorkerResult};
use crate::status::{self, Commit, LastSuccess, MAX_ERRORS, Status, Vss};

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
}

pub fn backup(cfg: &Config, args: Args) -> Exit {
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
        let now = Zoned::now();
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
    };
    let exit = run.main();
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
            rustic_core::NoProgressBars,
        ) {
            Ok(repo) => match repo.get_all_snapshots() {
                Ok(s) => Some(s),
                Err(e) => {
                    self.warnings
                        .push(format!("listing snapshots failed: {}", e.display_log()));
                    None
                }
            },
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
        let parent = snaps.as_deref().and_then(|s| self.select_parent(s));
        match &parent {
            Some(p) => log::info!("parent snapshot {p}"),
            None => log::info!("no hodd parent: reading all files"),
        }

        // Step 3: before-snapshot hooks.
        if self.run_hooks(HookWhen::BeforeSnapshot, "") {
            return Exit::HookAbort;
        }

        // Step 4: VSS. M1 reads live; `required` cannot be met yet.
        let mode = if self.args.no_vss {
            VssMode::Off
        } else {
            cfg.vss
        };
        match mode {
            VssMode::Off => self.vss = Vss::Off,
            VssMode::Preferred => {
                self.vss = Vss::Fallback;
                self.warnings
                    .push("VSS is not implemented before M2: reading live files".into());
            }
            VssMode::Required => {
                self.error(
                    "vss = \"required\" but VSS support arrives in M2; use vss = \"off\" or --no-vss"
                        .into(),
                );
                return Exit::VssFailed;
            }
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
            resolver: ResolverSpec::Live,
            excludes: cfg.excludes.clone(),
            host: cfg.host.clone(),
            tags,
            parent,
            artifacts: self.artifacts.clone(),
            privileges: vec!["SeBackupPrivilege".into(), "SeSecurityPrivilege".into()],
            dry_run: self.args.dry_run,
        };
        self.run_worker(&job)
    }

    /// Design §6.2 step 2: every `started`/`unknown` run is looked up by its run tag.
    fn reconcile(&mut self, snaps: &[SnapshotFile]) {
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
                    e.snapshot_id = Some(s.id.to_string());
                    e.quality = Some(match &s.summary {
                        Some(sum) if sum.error_count == 0 => Quality::Complete,
                        _ => Quality::Partial,
                    });
                    e
                }
                None => Entry::new(&id, State::Not),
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
            .map(|s| s.id.to_string())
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
        let mut timed_out = false;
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
            if Instant::now() >= self.soft_deadline() {
                log::error!("soft deadline reached: stopping the worker");
                timed_out = true;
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
            #[allow(clippy::forget_non_drop)] // Drop only exists on Windows
            std::mem::forget(guard);
        } else {
            #[allow(clippy::drop_non_drop)]
            drop(guard);
        }

        if timed_out {
            if self.commit != Commit::Committed {
                self.commit = Commit::Unknown;
            }
            self.error(format!(
                "deadline: worker stopped after {}s",
                self.start.elapsed().as_secs()
            ));
            return Exit::Timeout;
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
        if self.commit == Commit::Committed {
            _ = self.run_hooks(HookWhen::AfterSuccess, result);
        }
        _ = self.run_hooks(HookWhen::AlwaysAfter, result);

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
            writers: Vec::new(),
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
