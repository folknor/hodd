# Design hunt: binary-control

Scope: `crates/hodd/src` main, cli, commands, config, supervisor, worker, protocol, lock,
interrupt, exit, hooks, password, platform. Values were followed into journal, status,
vss, repo and hodd-source where they lead.

The headline: `supervisor.rs` is one 2000-line `Run` struct that grew one phase at a time.
Each phase leaves its state as loose `Option`s and flags on that struct, and the struct
carries the journal's semantics, the exclude assembly, the worker transport and the run
verdict all together. Most findings below come from that one shape. The right move is a
rewrite of the supervisor into typed phases, plus a few modules (worker session, lineage,
history, process) taking over the jobs it does now.

---

## 1. `Run` is a 30-field bag of phase state that allows invalid states

**Now.** `struct Run` holds every fact any phase produces: `roots` (empty until `main`
fills it, per the comment "Filled in by `main`"), `host: Option`, `commit`, `quality:
Option`, `snapshot_id: Option`, `parent_id`, `result: Option<WorkerResult>`, `artifacts`,
`hooks`, `vss`, `vss_set: Option<Box<dyn ShadowSet>>`, `vss_release: Option`, `writers`,
`writer_findings`, `worker`, `entries`, `repositories: Vec<String>`, `history_clean`,
`journal_intact`, `listed_runs`, `diagnostics`. Every method reads and writes whatever it
needs.

**What it costs.**
- Invalid combinations can be represented and are kept out only by convention:
  `commit == Committed` with `snapshot_id == None`, `quality` set while `commit == Not`,
  `vss == Used` with no `vss_set` and no `vss_release`, `result` present while `commit`
  disagrees with `result.snapshot_id`. `drain` has to patch the last case up by hand ("a
  lost `committed` line does not hide the commit").
- `repositories: Vec<String>` stands for "none, one, or a conflict". The job then builds
  `repository_id: self.repositories.concat()`, which is right only because `check_binding`
  ran first. If that order is broken, concatenated ids go to the worker.
- `roots` is a placeholder until `main` runs, so a refused run publishes status with
  empty roots, and `select_parent`/`root_strings` depend on call order.
- The `backup_inner` doc comment accepts that "no step is unit-testable" and offers that as
  the rationale for reading ambient state directly. That follows from this shape. It is not
  a law of the problem.

**Right shape.** A pipeline of phase functions with typed handoffs, where each phase
consumes the previous phase's output:

- `Admission { lock, run_id, clocks }` holds the lock, the window check and the task-limit check.
- `History { binding: Binding, entries, intact }`, where `enum Binding { Unbound { clean:
  bool }, Bound(RepoId), Conflicted(Vec<RepoId>) }`.
- `Preflight { repo_id: RepoId, master_key, listing: Option<Listing>, parent:
  Option<SnapshotId> }`.
- `Prepared { roots: ValidatedRoots, excludes, artifacts }`.
- A snapshot guard (VSS set plus its release policy) owned by one value with a `Drop`
  story. Today `vss_set`/`vss_release`/`vss`/`writers` are four separate fields.
- `WorkerTranscript` (finding 3), then `Verdict` (finding 2), then `Publication`.

`Run` shrinks to the diagnostics accumulator plus whatever is truly cross-cutting. Every
decision function (`settle`, `release_action`, binding, parent selection) is already pure.
With typed inputs the wiring between them is too, and the clock, VSS provider, spawner
and interrupt source can be passed as a small `Env` struct. That also removes the
env-var test fakes (finding 10).

Reach: supervisor.rs rewritten, plus journal and status signatures.

## 2. The run's outcome is spread over seven types with hand-written mappings

**Now.** One run's ending is described by `status::Commit` (Committed/Not/Unknown),
`journal::State` (Started/Committed/Not/Unknown), `Quality` (`Option`, separate),
`Exit` (ten variants), `exit::Outcome` (Complete/Partial/Failed/Timeout, used only for
`HODD_RESULT`), `supervisor::Ending` and `Settled { commit, ending, partial }`. `publish`
maps `Commit` to `State` by a manual `match`. The "complete or partial" rule is written
twice: in `run_worker` (`error_count > 0 || unrepaired > 0`, plus artifact checks) and in
`reconcile` (`error_count == 0 && unrepaired_trees == 0 && !tags.contains(UNREPAIRED_TREES_TAG)`).
These differ: reconcile also checks the tag and run_worker does not. Dry-run has a third
version.

**What it costs.** A new ending (for example "committed but VSS left") needs edits across
all of these types, and drift between the two quality rules is already visible.
`Exit::Interrupted -> Outcome::Failed` is never observed because after-hooks are skipped
on interrupt. That is dead mapping that still reads like a contract.

**Right shape.** One `Verdict` type:
`enum Commit { Committed { id: SnapshotId, quality: Quality }, Not, Unknown }` plus an
`Ending`. `Exit`, the journal `Entry`, `Status.commit/quality/snapshot_id` and
`HODD_RESULT` are all projections of it, written once. Quality-from-summary becomes one
function on the snapshot summary, used by both the live path and reconciliation.
`journal::State` drops its duplicate of `Commit` and keeps only `Started` plus a `Commit`.

Reach: exit.rs, supervisor, journal, status.

## 3. `run_worker` mixes transport, supervision and verdict; the transcript is scattered

**Now.** `run_worker` (about 260 lines) encodes the job, spawns, starts a handoff thread
for stdin and a reader thread for stdout, runs the supervision loop, runs a second
join/drain loop, and then interprets the result. What the worker said is stored partly in
locals (`started`, `fatal`, `exit_status`, `stop`, `report_complete`) and partly on
`self` (`commit`, `snapshot_id`, `result`, `diagnostics`), because `drain` writes into
`Run` directly. Then `settle` gets a `WorkerOutcome` rebuilt from both.

**What it costs.** The protocol's central rule ("`not` needs a complete transcript
without `started`") is spread over the reader, `drain`, the join loop and `settle`. The
transport can't be tested without a `Run`. `drain` taking `&mut started, &mut fatal` out
parameters shows the seam is in the wrong place.

**Right shape.** A `worker_session` module: `fn run(job, limits, env) -> WorkerTranscript
{ started, committed: Option<SnapshotId>, result, fatal, warnings, complete: bool,
exit: Option<ExitStatus>, stop: Option<Stop>, gone: Result<ChildGone, Unconfirmed> }`.
Warnings collect into the transcript (or a sink passed in). They do not mutate `Run`.
`settle(&transcript)` stays pure. `read_worker_output` and the protocol constants (`FRAME_MAX`,
`QUEUE`) move there, beside `protocol.rs`.

## 4. The protocol carries rendered English, duplicated facts and compat leftovers

- **Presentation in the worker.** `WorkerResult.warnings: Vec<String>` and
  `Msg::Warning` carry text that the worker already rendered (`render_notes`,
  `render_warning`, the parent-tree messages). Then the supervisor adds them to
  diagnostics. Walk notes are structured in hodd-source (`WalkNoteGroup`, `WalkNoteKind`)
  and lose that structure at the process boundary. Status can't count or classify them,
  and wording changes happen in the wrong process. Send structured notes and render them
  in one place, in the supervisor or diagnostics.
- **`Summary` copies `SnapshotSummary` by hand.** `build_result` copies the fields one
  by one, and the same struct is also the status.json schema. Adding a counter means three
  edits. Either serialize the repo's summary type (or a projection defined next to it),
  or make the `From` impl the only place that lists the fields.
- **Duplicated commit signal.** `Result.snapshot_id` repeats `Committed`, and `drain`
  reconciles the two. Keep `Committed` as the commit signal and drop the field from
  `Result`, or define the result as the authority and stop sending `Committed`. Don't
  keep both.
- **Stringly ids.** `Job.repository_id: String`, `Job.parent: Option<String>`, the
  `snapshot_id` strings, and `run_id: String` everywhere (although `hodd_repo::RunId`
  exists). The worker parses `parent` and treats a parse failure as fatal, and the
  repository-id check compares hex strings. Use `RepoId`/`SnapshotId`/`RunId` on the wire.
- **Two version gates.** `VERSION` and `RELEASE` must both match. The worker is always
  `current_exe()` of the same build, so `RELEASE` equality makes `VERSION` redundant.
  Neither catches a same-version rebuild, which the comment admits. Keep one gate, ideally
  a build id embedded at compile time.
- **Compat leftovers that contradict the no-compat invariant.** `#[serde(rename =
  "repository-url")]` "so legacy workers reject the job", `#[serde(default)]` on
  `ArtifactCheck.problem` and `Summary.unrepaired_trees` "where older reports can omit the
  field", and in hooks.rs "Keep the log path in the existing diagnostic string for status
  v1". AGENTS.md says no compatibility is kept, so these should go, together with the
  status reading that needs them.
- **`protocol::tags` is in the wrong module.** `HODD_TAG`, `run_tag` and `run_id_of`
  define snapshot lineage. They are not part of the supervisor-worker wire. config.rs
  imports them from `protocol` to validate user tags. They belong in a lineage module
  (finding 5).

## 5. Lineage and journal semantics live in the supervisor

**Now.** `check_binding`, `reconcile`, `select_parent`, `root_strings`, the
`attributable` rule, `last_success` and `unresolved_runs` in `publish_status`, and the
journal-compaction gate are all methods on `Run`. To support them `Run` carries
`entries`, `repositories`, `history_clean`, `journal_intact` and `listed_runs`. The
journal module offers primitives (`append`, `latest`, `bind`, `confirm_binding`,
`compact`), and the supervisor holds the rules for what they mean.

**What it costs.** The journal's invariants (one binding, fail closed on damaged history,
attribution, reconciliation by run tag) can't be stated or tested in one place. They
depend on the supervisor's call order and on four booleans kept in step by hand
(`journal_intact` is cleared in four separate places).

**Right shape.** A `History` value owned by the journal module (or a `lineage` module
over it). It exposes `bind_or_check(repo_id) -> Result<Bound, Refusal>`,
`reconcile(&listing) -> Vec<Entry>`, `parent_for(host, roots, &listing) ->
Option<SnapshotId>`, `record(verdict)` and `summary() -> (last_success, unresolved)`.
`intact` and the binding become internal state. The run-tag helpers move there.

## 6. Exclude assembly is split, and check-config's report does not match the real run

**Now.** The job's excludes come from `supervisor::excludes` plus
`add_files_not_to_backup` (registry read, expansion, compile-each-glob fallback),
`platform::exclude_host_paths`, `platform::files_not_to_backup`, `hodd_source::fntb` and
`supervisor::lost_host_patterns`. That last one is `pub` only so `commands::check_config`
can call it. check-config rebuilds part of the pipeline itself and leaves out
FilesNotToBackup, while its comment says the report "matches the real run".

**What it costs.** Two implementations of "which rules does a backup on this host use",
and the operator's check tool shows a different set from what the backup applies. The
per-glob fallback is policy that belongs to the fntb converter.

**Right shape.** One `fn host_excludes(cfg_rules, host: &HostInputs) -> (ValidatedExcludes,
Vec<String> /* warnings */)` that both commands call. It could live in hodd-source, with
host inputs (registry values, host paths) passed in. Fold the compile-each-glob fallback
into `fntb::to_globs`. check-config should read FilesNotToBackup too, since the registry
read has no side effects.

## 7. `platform.rs` is a catch-all, and `interrupt.rs` only re-exports it

**Now.** platform.rs (about 2100 lines) contains child containment (`ContainedChild`, job
objects, process groups), the wake primitives, `ProcessWait`, the entire interrupt state
machine and console handler, DPAPI and private-file ACL code for passwords, the event log
writer, privilege enabling, the FilesNotToBackup registry read, host paths and the
machine host name. `interrupt.rs` is a 22-line `pub use` of `platform::interrupt_*`.
`password.rs` calls `platform::protect/unprotect/write_private`.

**What it costs.** Unrelated Windows surfaces share one file and one `#![allow(unsafe_code)]`.
The interrupt module documents behavior it doesn't contain. The process layer depends on
interrupt policy: `ContainedChild::supervise_with_output` calls `interrupt_requested()`,
and `terminate_and_reap` clamps to `interrupt_close_deadline()`. That makes the
cancellation source global and implicit, so hooks and the worker can't be supervised
under different cancellation rules. It is also part of why nothing here can be unit tested.

**Right shape.** Split by subject: `process` (containment, wake, wait; it takes a
`&dyn Cancel`/close-deadline provider as a parameter), `interrupt` (the real state
machine; only the OS registration is cfg'd), `password` with its own `os` submodule
(DPAPI, ACL'd write), `eventlog` with its own writer, and `host` (host name, privileges,
FNTB, host paths). Each keeps its own narrowly scoped `unsafe` allowance.

Also unify the spawn API. hooks.rs currently branches on cfg between
`platform::spawn_hook(&cmd, &stdout, &log)` on Windows and
`platform::spawn_contained(&mut cmd, HOOK_REAP_TIMEOUT)` elsewhere, with different
signatures. `spawn_worker` hides the same split internally. One
`spawn_contained(cmd, stdio)` should cover both.

## 8. `Config` is only half validated, and stores the repository location twice

- **Roots.** `Config.roots` holds the lexical form. Each consumer has to call
  `validated_roots` again: supervisor `main`, `check_config` and `vss_test` do, so three
  call sites have to remember it. This step touches the filesystem, so it can't happen at
  parse time. That is a reason for a separate `ValidatedRoots` type that VSS, the job and
  the hooks' `within_roots` accept. It is not a reason to pass `Vec<PathBuf>` around and
  trust callers.
- **Repository location twice.** `repository.url: String` is rewritten in place to
  `local:<resolved>` "so the worker job and other commands carry the string form", and
  `repository_location: RepoLocation` is kept beside it. The worker then parses the string
  again. Keep only `RepoLocation` and serialize it in the job.
- **`RepositoryConfig<O>`** is generic only so the raw and validated forms can share a
  struct. The validated `Config.repository` then has `url` and `options` that disagree
  with `repository_location` in type. Separate raw and validated types would be clearer.
- `Config.version` is stored and never needed after the gate.
- **Dependency direction.** config imports `protocol::tags`, `status::is_reserved_name`
  and `hooks::HookCommand`. The first should be lineage (finding 4). The last is fine but
  shows the validated `Hook` type belongs with hooks.

## 9. check-config doubles as a script oracle through mode flags

**Now.** `--task-time-limit` and `--event-source` are booleans with
`conflicts_with`/`requires`, mapped by hand to `enum Report`. Both modes run the full
check: config load, host lookup, the root alias check against the filesystem, a password
file read, and an exclude compile. All of that just to print a pure function of
`max_runtime` or a constant event source name. register-task.ps1 then depends on the host
already being fully provisioned before it can even register.

**What it costs.** Flags that emulate subcommands, invalid flag combinations that must be
rejected by hand, and a task-registration step that fails for reasons unrelated to the
task.

`task_time_limit_minutes` belongs to scheduling but lives in supervisor.rs.

**Right shape.** Hidden subcommands (`hodd task-time-limit`, `hodd event-source`) or a
single `--print <what>` value enum, each doing only the work its answer needs. Move
`task_time_limit_minutes` and the admission check into a small scheduling module shared
by both ends of that round trip.

## 10. Test seams compiled into production builds, chosen by environment variables

`worker::fake_hang` (reads `HODD_FAKE_WORKER_HANG`/`_MARKER`) is active in every
non-Windows build, release included, and gated only on Windows by the
`windows-test-worker` feature. `vss::system()` chooses fakes through `HODD_FAKE_VSS*`.
These exist because the supervisor reads its collaborators from ambient state (finding
1). With an injected `Env`, the e2e tests could build a supervisor with fake providers
instead, and the production binary would carry no environment-triggered behavior. If the
e2e tests need to keep driving a real binary, at least put every fake behind one cargo
feature on every platform.

## 11. Smaller shape issues

- **`repo::open` returns `Err((Exit, String))`.** The repository adapter picks process
  exit codes (RepoMissing, WrongPassword) and flattens the error to a string. A typed
  error, mapped to `Exit` by the command, would let the supervisor branch on cause
  (`preflight_stopped` currently re-checks the budget and the clock to work out whether a
  failure was really a timeout).
- **`hooks::run` returns `Option<Outcome>`, with `None` meaning "interrupted before
  spawn".** It gets there by downcasting a private `NotStarted` error type out of
  `anyhow`. A three-way enum (`Skipped`/`Ran(Outcome)`) is clearer. Hook failure policy is
  also split: hooks.rs builds `HookStatus` (a status type), while the supervisor decides
  severity, budget per phase, and abort-versus-cleanup-warning. Moving the policy into
  hooks, as `run_phase(when, ...) -> PhaseOutcome`, would leave the supervisor with one
  call per phase.
- **The worker `Job` contains `Vec<Artifact>`, a hook-manifest type defined in
  protocol.rs and produced by hooks.rs.** That's acceptable, but the artifact verification
  contract (path within roots in hooks, type and size in worker, count check in
  supervisor) is split three ways. The count check in the supervisor exists only because
  the protocol allows a result without per-artifact answers. If each check were echoed
  back keyed to its request, that case couldn't occur.
- **`Exit::Fatal` covers both "error" and "monitoring check failed".** `status --max-age`
  returns `Exit::Fatal` for a stale backup. Monitoring can't tell "status unreadable"
  from "too old".
- **`supervisor::Args`** carries `no_vss`, which `start_vss` merges with `cfg.vss`. Resolve
  the effective VSS mode once at dispatch, so later code doesn't need to remember the flag.
- **`lock::RunLock` carries the canonical state dir**, and `Journal::new(&mut lock)` uses
  it. Meanwhile `cfg.state_dir`, `cfg.run_dir()`, `cfg.cache_dir()` and
  `cfg.status_file` (defaulted from the uncanonicalized state dir) still use the configured
  spelling. Two spellings of the state directory are live in one run. Make the lock's
  resolved path the only source for every state path (a `StateDir` type returned by
  `acquire`).

## 12. Defects and document drift found along the way

- **README is wrong; the code is right.** README.md's set-up block shows
  `check-config --config $c 'C:\some\path'` with a positional path. The CLI only accepts
  `--test-path <path>`, and clap rejects the positional with exit 2.
- **Quality rules disagree (finding 2).** Reconciliation counts the
  `UNREPAIRED_TREES_TAG` and the live path does not. A snapshot with the tag but zero
  `unrepaired_trees` in its summary would be Complete live and Partial on reconcile.
  Whether that can happen depends on the archiver. One function would remove the question.
- **The `repositories.concat()` job field (finding 1)** is correct today only because of
  call order.
