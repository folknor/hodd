# Hunt: binary-control

Scope: crates/hodd/src main.rs, cli.rs, commands.rs, config.rs, supervisor.rs, worker.rs,
protocol.rs, lock.rs, interrupt.rs, exit.rs, hooks.rs, password.rs, platform.rs. Findings
are ordered roughly by severity. Each names the claim it breaks.

## 1. `no-start-after` does not keep a backup out of the prune window

Claim: README, Maintenance: "`restic forget --prune` must never run while a backup does.
Prune only inside the maintenance window ...; `no-start-after` keeps hodd from starting
during that window." The README config pairs `max-runtime = "6h"` with
`no-start-after = "04:00-07:00"  # the prune window`.

What the code does: `backup_inner` compares only the wall clock at lock time against the
window (`TimeWindow::contains(hour, minute)`). Nothing relates the window to
`max-runtime`, either in `Config::parse` or at admission. A run admitted at 03:59 (a manual
run, a delayed task, or the scheduled 22:00 task with `max-runtime` raised past 6h) runs
until 09:59 at most, so it overlaps the whole prune window. That is exactly the
concurrent prune that README calls unsafe, with no repository locks to catch it
(prune can delete packs the running backup's index still refers to, and the snapshot
it then commits would reference deleted data: not restorable by stock restic).

The README's sentence is literally true ("keeps hodd from starting") but the safety
property it is offered for does not hold. Either the code is wrong (admission should
refuse when `now + max-runtime` (plus the task margin) reaches into the window, or the
worker's deadline should be clamped to the window start) or the README must stop
presenting `no-start-after` as the prune guard. I think the code is the one to change:
the window is configured for this purpose and the information to enforce it is all
in the config.

## 2. DPAPI passwords with surrounding whitespace are not restorable with stock restic as documented

Claim: the central contract (stock restic can restore) and README, Restore, which uses
`RESTIC_PASSWORD_FILE`.

`password::read_new` strips only trailing `\r`/`\n`. `store(.., Dpapi, ..)` protects that
exact string, and `load(.., Dpapi)` returns the first line untrimmed, so the repository key
is derived from e.g. `" secret "`. restic's `--password-file`/`RESTIC_PASSWORD_FILE`
applies `strings.TrimSpace` (which `trim_plain` here deliberately mirrors for the plain
format), so an operator who writes the same password into a file for restore gets
`"secret"` and a wrong-password error. The repository is then only openable by typing the
password interactively or via `RESTIC_PASSWORD`, neither of which README describes.

The plain format has the mirror inconsistency: `password set` writes `" secret \n"` and
`load` trims it to `"secret"`, so the key that is actually used differs from the
password the operator typed and "keeps a copy of off the server" (README). A
whitespace-only password passes `read_new` and is stored, then fails on every load as
"empty".

Fix: make `read_new` refuse (or trim) leading/trailing whitespace, and give both formats
one normalisation that matches restic's password-file reading. DPAPI also silently drops
everything after the first line, whereas plain keeps interior newlines (config.rs doc on
`PasswordFormat::Plain`); the two formats do not agree on what a password is.

## 3. `always-after` hooks do not always run

Claim: the hook phase name `always-after` (config `HookWhen::AlwaysAfter`, `hooks::phase`).

They are skipped when:
- the run is interrupted (`finish` skips all after hooks on `Exit::Interrupted`; `run_hooks`
  also skips any not yet started once `interrupt::requested()`),
- the task time-limit refusal (`run.publish` bypasses `finish`),
- the journal `started` append fails (`publish_status` directly).

The interrupt case matters most: the README's SQL hook stages `COPY_ONLY` backups in a
before-snapshot hook, and an operator would naturally clean the stage up in an
`always-after` hook. A Ctrl-C or a console close after the before-snapshot hook leaves the
stage behind. interrupt.rs documents "stops further hooks", so code and module doc agree
with each other; it is the phase's name (the only user-facing contract) that is wrong.
Either rename the phase (e.g. `after`) and document the skip cases, or run it on
interrupt within the existing close grace. A refused run having run no before hooks is a
defensible skip; the interrupted one is not.

## 4. A before-snapshot hook cut off by the run deadline exits 21 instead of 20

Claim: exit.rs, `Timeout`: "Deadline hit"; `HookAbort`: "A hook with on-failure = abort
failed".

`run_hooks` caps a before-snapshot hook at `soft_deadline - now`
(`hooks::run(.., budget, ..)` uses `hook.timeout.min(budget)`). When the cap is the run
budget, not the hook's own `timeout`, the hook is killed with "timed out after ..." and
recorded as a hook failure, so an `on-failure = "abort"` hook ends the run with
`Exit::HookAbort` (21). With zero budget left it fails with "no time left to start hook",
also 21. The run's deadline was hit; the exit should be `Timeout` (20) via
`deadline_before("before-snapshot hooks")`. Monitoring that keys on 20 vs 21 (hook
broken vs. run too long) is told the wrong thing. `hooks::run` should report which bound
stopped it.

## 5. `--dry-run` runs before-snapshot and after hooks and creates VSS

Claim: README "`backup --dry-run`   # read everything, write nothing"; cli.rs "Read and
chunk everything, write nothing to the repository".

`main` runs every `before-snapshot` hook unchanged in a dry run (so the README's SQL hook
writes real COPY_ONLY backups of every database to the stage folder), creates a VSS set
with writer coordination (writers freeze I/O), and `finish` runs `always-after` hooks with
`HODD_RESULT=ok`. Hooks get no indication it is a dry run (no `HODD_DRY_RUN`, phase and
result identical to a real run). The CLI wording ("to the repository") is accurate; the
README's "write nothing" is not. Either the README should say hooks and VSS run for real,
or hooks should be told (an env var) or skipped. I lean towards telling the hook: the
dry run is meant to prove the whole pipeline.

Related: a dry run overwrites `status.json` as "the last run" and binds an unbound
journal to the repository (`check_binding` -> `Journal::bind`), both writes.

## 6. `after-success` runs on runs that did not succeed

Claim: the phase name `after-success`.

`finish` runs `AfterSuccess` whenever `self.commit == Commit::Committed`, which includes
`Exit::Partial` (source errors, missing manifest artifacts), `Exit::Timeout` (worker
committed then was stopped before its result) and a worker `fatal` after commit (exit 3).
`HODD_RESULT` then says `partial` or `timeout`. Hooks that act on success (e.g. truncating
SQL logs, deleting the stage) will act after a snapshot whose artifact check failed: with
`manifest = true` the snapshot may be missing exactly the SQL backups the hook then
deletes. Either rename (`after-commit`) or gate on `Exit::Ok`.

## 7. `manifest = true` with `on-failure = "warn"` yields quality `complete` without any artifact check

Claim: config.rs `HookConfig::manifest`: "Requires a manifest for this run at
`HODD_MANIFEST`"; README describes the manifest as what lets hodd verify the SQL backups
are in the snapshot.

If such a hook fails, or succeeds but writes no/invalid manifest, `hooks::run` returns
`ok: false` with no artifacts; `run_hooks` downgrades it to a warning, the job carries no
artifacts, the `r.artifacts.len() != self.artifacts.len()` check passes trivially, and
the run is `Exit::Ok` / `Quality::Complete`. `status --max-age` then counts it as a
complete backup. A required manifest that is missing should at least make quality
`partial`, independent of whether the hook aborts the run.

## 8. The event log / status do not cover every run

Claim: config.rs `StatusConfig::event_log`: "Windows event log entry per run"; README
"Details of each run are in status.json and the Application event log".

A run refused by the held run lock (exit 11), the maintenance window (exit 1), a lock or
run-id failure, writes neither status nor an event (deliberate per the comment in
`backup_inner`). On a scheduled box the only trace of "tonight's backup refused to start
because the window check fired" is Task Scheduler's last-result code. The code's intent
is clear and defensible (don't clobber the last status); the doc claim "per run" is the
wrong side. At minimum the event log, which is append-only and clobbers nothing, could
take a line for refusals.

## 9. Huge durations panic the supervisor

Claim: config validation ("`Config::parse` ... bail"), i.e. a config that parses is one
hodd can run.

`parse_duration` accepts anything that fits in `u64` seconds (e.g. `max-runtime =
"100000000000000d"`). `Run::deadline()` does `self.start + self.cfg.max_runtime`, which
panics on `Instant` overflow; `task_time_limit_minutes` similarly feeds an absurd number
to register-task. `check-config` passes such a config. Low severity, but a bound in
`deserialize_positive_duration` (or `checked_add` in `deadline`) closes it.

## 10. Smaller items and smells

- interrupt.rs / settle: the comment "A worker killed by the same Ctrl-C (it shares the
  console)" is Windows-only. On Unix `prepare` puts the worker in its own process group,
  so a terminal Ctrl-C never reaches it; the supervisor's own kill path is what stops it.
  Harmless, but the reasoning in `settle` is platform-specific without saying so.
- `hooks::within_roots` compares components with `to_lowercase()` on Windows. NTFS
  case-insensitivity uses the volume upcase table, not Unicode lowercase; a few
  characters (e.g. Turkish dotted/dotless i, final sigma) compare differently. Only a
  false refusal is possible (artifact "outside every configured root"), not a false pass.
- `select_parent` filters on `Some(&s.hostname) == self.host.as_ref()`; `self.host` is
  `None` only when the run already failed, so fine, but the parent rule and the
  reconciliation rule (`reconcile` matches run tags regardless of host) differ: a
  snapshot carrying this state dir's run tag but another host is reconciled as this
  run's commit. Only reachable by hand-edited tags.
- `release_vss` documents "bounded by vss-cleanup-timeout and the run deadline", and
  `task_time_limit_minutes`' 30-minute margin assumes every wait ends by `max-runtime`.
  After hooks in `finish` are bounded by `deadline()` too, but `HOOK_REAP_TIMEOUT` (5s per
  hook) and `REAP_TIMEOUT` (120s) are on top; with many after hooks the margin is still
  ample. No defect, noted because the margin is a hard-coded constant with no check.
- Windows `spawn_in_job` passes `bInheritHandles = 1` without
  `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so any handle that happens to be inheritable in the
  supervisor at spawn time leaks into the worker or hook (hooks run arbitrary operator
  programs as SYSTEM). Rust opens handles non-inheritable and `lock_spawn` serialises
  hodd's own temporaries, so nothing known leaks today; a handle list would make it a
  guarantee instead of a convention. Unproven on Windows either way.
