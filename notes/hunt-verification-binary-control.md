# Verification hunt: binary-control

Scope: tests and checks for the `hodd` binary's process model, worker protocol, config,
run lock, interrupts, exit codes, hooks and passwords. That means the unit tests in
`crates/hodd/src/{supervisor,worker,protocol,config,lock,hooks,password,commands}.rs`,
`crates/hodd/tests/e2e.rs`, `scripts/windows-e2e.ps1`, `scripts/windows-lifecycle.ps1`
and `.github/workflows/windows.yml`.

The findings are ordered roughly by how much false confidence each one creates.

## 1. Nothing runs the Windows CI, and it is the only proof of the Windows control path

`windows.yml` runs only on `workflow_dispatch`. Most of the Windows control code has
no other runtime coverage. That includes job objects with kill-on-close, the console
control handler, the Windows hook environment allowlist, hook command-line quoting,
DPAPI, Task Scheduler, the event log and the Windows run lock.

- All hook unit tests are `#[cfg(all(test, unix))]`, including
  `windows_hook_environment_keeps_runtime_requirements_only`. The commands tests are
  `#[cfg(all(test, unix))]` too. `e2e.rs` is `#![cfg(unix)]`.
- So "Native workspace tests" on `windows-2022` runs only these Windows tests for the
  `hodd` crate: config parsing, protocol serde, the pure `settle` and `release_action`
  rules, `lock.rs`, and the plain-format password tests.
- `platform.rs` (about 2100 lines, mostly `cfg(windows)` process, job, console and
  registry code) has no unit tests at all.

The AGENTS.md invariant says Windows code "is unproven until run on a Windows box". The
repository has no record of when it last ran: no badge, no schedule, no gate.

**Fix:** run the workflow on push to `main`, or nightly. Treat the recorded run as part
of the definition of done for any `cfg(windows)` change. Also move the pure
`windows_hook_environment_*` assertion out from under `cfg(unix)` so it runs where it
matters.

## 2. The lifecycle harness proves a different binary from the one that ships

`windows-e2e.ps1` sends the lifecycle cases to `-LifecycleExe target/debug/hodd.exe`,
built with `--features windows-test-worker`. Everything else uses the release exe. The
hook-argv, hook-timeout, hook-interrupt and hook-hard-kill cases do not need the
worker-hang seam at all, but they still run only against the debug, feature-enabled
build.

The release `hodd.exe` that gets uploaded as the artifact therefore has:

- no proven job-object reaping of hook descendants,
- no proven argv quoting,
- no proven Ctrl-C handling.

The happy-path backup and the scheduled run cover some of this only incidentally.

**Fix:** run the hook-lifecycle cases against the release exe. Keep the debug build only
for the worker-hang cases. A better fix is to drop the feature split entirely (see
finding 3).

## 3. Test seams ship in the Linux release binary, unlike on Windows

The seams are compiled in on every non-Windows build:

- `HODD_FAKE_WORKER_HANG` and `HODD_FAKE_WORKER_MARKER` (`worker.rs`,
  `cfg(any(not(windows), feature = "windows-test-worker"))`).
- The whole fake VSS provider driven by `HODD_FAKE_VSS`, `_SHADOW` and `_LOG`
  (`vss.rs`).

Linux is a supported runtime per the README. On a Linux host,
`HODD_FAKE_VSS=ok hodd backup` with `vss = "required"` reports `vss: used`, a
`"Fake Writer"`, and `vss_release: completed` in `status.json` and the journal. A stray
environment variable can therefore make a production run claim snapshot consistency it
never had. `HODD_FAKE_VSS_SHADOW` can even redirect the first root to another directory
while the snapshot records the original path.

The asymmetry also feeds finding 2: Windows needed a feature flag and a second build
because the seams were gated there and not here.

**Fix:** one mechanism on every OS. Either use a cargo feature that only tests enable
(build the e2e binary with it, as the Windows lifecycle step already does), or a
test-only hidden flag that the supervisor refuses unless built with it. Then both OSes
test the same binary shape.

## 4. On Linux, the supervisor's VSS sequencing is proven only against a fake shaped differently from Windows

`vss_modes_and_release`, `vss_release_is_bounded`, `worker_deadline_stop`,
`stalled_worker_stdin_is_supervised` and `expired_hook_budget_skips_vss_and_worker` all
claim VSS behaviour: complete only after commit, abort otherwise, a bounded release,
`required` giving 22, and `preferred` falling back. All of them run against the fake.

Windows CI exercises only the happy path:

- one `vss = required` backup with `completed` release,
- one dry run with `aborted`,
- `vss-test`.

The rest of those claims have never been observed against real VSS: `required` failure
exiting 22, `preferred` falling back to live files, a hung release producing
`vss-unfinished`, and a deadline stop releasing with `abort`. The fake also uses a
`Prefix` resolver; Windows uses `Shadow`.

The e2e module comment and the test names give no hint of this split. Either name the
tests `fake_vss_*` or add Windows cases. A deadline stop with VSS `required` and the
worker-hang seam would be cheap to add to the lifecycle harness.

## 5. The hook environment test derives its expectation from the code under test

`hooks::tests::hook_environment_is_allowlisted` builds `expected` by filtering the test
process's environment through the production `inherited_hook_env_name`. Any change to
that predicate changes the expectation in lockstep. If it returned `true` for
everything, the test would still pass, provided the test process's environment
round-trips.

The two negative assertions are vacuous:

- `!actual.contains("RESTIC_PASSWORD")`: the test never sets `RESTIC_PASSWORD`, so it
  is absent regardless.
- `test -z "$HODD_PASSWORD"` in `failure_and_timeout`: the same problem; nothing sets
  `HODD_PASSWORD`.

`windows_hook_environment_keeps_runtime_requirements_only` only inspects a constant list
(and only on unix, see finding 1). It cannot catch a leak.

**Fix:** spawn the hook with a deliberately poisoned parent environment. Set
`RESTIC_PASSWORD`, `HODD_PASSWORD`, an arbitrary `SECRET_X` and a mixed-case `Path`
(for Windows) on the `Command`, or inject them through a seam rather than the process
environment. Then assert the exact literal set `{PATH, HODD_RUN_ID, HODD_PHASE,
HODD_RESULT}`. The Windows lifecycle `hook-argv` case already does this properly with
`HODD_TEST_PRIVATE`. Mirror it on Linux.

## 6. The interrupt paths that the docs and exit enum claim are mostly untested

`exit.rs` says exit 130 covers "Ctrl-C, console close, SIGINT/SIGTERM". `platform.rs`
also implements "a second SIGINT/SIGTERM is a hard stop (`_exit(130)`)".

What the tests cover:

- Linux: one SIGINT, delivered to the supervisor PID only (`interrupt_exits_130_with_status`,
  `interrupt_during_worker`, `stalled_worker_stdin_is_supervised`).
- Windows: one Ctrl-C on a private console (lifecycle).

What nothing covers:

- **SIGTERM.** This is what systemd, `timeout`, and most supervisors send.
- **The second-signal hard stop.** This includes the claim that it does not orphan the
  worker (the comment in `platform.rs` near the `_exit` handling).
- **`CTRL_CLOSE`, `CTRL_LOGOFF` and `CTRL_SHUTDOWN`.** `release_rule` tests only the
  pure decision `release_action(.., Some(close), ..)` with synthetic `Instant`s. The
  handler, `close_deadline()` and the "leave the set" path never run.
- **A Linux interrupt sent to the process group,** as a terminal Ctrl-C does. That is
  the case where the worker sees the signal too, which is exactly what the
  `WorkerOutcome::interrupted` branch of `settle` exists for. Linux tests only kill the
  supervisor PID. Only the unit test `stops_and_interrupts` covers the branch.

On Windows, `Send-Interrupt` calls `GenerateConsoleCtrlEvent(0, 0)`, which reaches every
process on the console, including the hook's own `pwsh`. Hooks are not spawned in a new
process group (`platform.rs` has no `CREATE_NEW_PROCESS_GROUP`). So in `hook-interrupt`,
the hook dying proves nothing about hodd killing it. Only the `Start-Process`
descendant, which gets its own console, proves job-object reaping.

## 7. Weak or misdescribed assertions in `e2e.rs`

- **`interrupt_exits_130_with_status`:** the assertion `t.elapsed() < 25s` labelled
  "hook was killed" proves only that hodd exited before the 30 s `sleep` would have.
  Nothing checks that the `sh`/`sleep` process is gone. Compare
  `hooks::descendants_die_with_the_hook`, which does check this, but only for the
  hook-timeout and hook-exit paths, never on interrupt.
- **`full_cycle`:** the comment "VSS required cannot be met in M1 -> 22" is stale (it
  refers to a milestone). What the test actually proves is the Linux "VSS is only
  available on Windows" stub. The test also bundles about ten independent claims:
  missing repo, manifest, incremental parent, tags, ghost reconciliation, `status`, the
  lock, wrong password, and VSS. The first failure masks the rest, and later steps
  depend on earlier state. Split it.
- **`status --max-age`:** `full_cycle` asserts only the passing case (`1h` after a fresh
  run, exit 0). Two behaviours are never exercised:
  - the failing case (the README says "fails unless a complete backup is under 24h old",
    and the CLI doc says "Exit 1"),
  - the "complete" qualifier, i.e. a recent *partial* run must still fail.
- **Exit 11:** the test takes `run.lock` with its own `File::try_lock`, re-implementing
  the lock path and mechanism. It does not prove that two real `hodd` processes exclude
  each other, and there is no Windows check at all. Starting a hook-blocked `hodd backup`
  and then a second one would test the real thing for free.
- **`HODD_RESULT` vocabulary:** `manifest_checked` and `hook_environment_is_allowlisted`
  pass `"committed"` and `"success"`. Production passes `Outcome::hook_result` values
  (`ok`, `partial`, `failed`, `timeout`). The tests are not wrong, but they never check
  the value a real `always-after` hook sees. No test asserts `HODD_RESULT` for an
  after-hook end to end.
- **Coupling to log text:** `worker_can_finish_without_pidfd` and
  `stalled_worker_stdin_is_supervised` assert that `"polling for exit"` appears exactly
  once in stderr, and `worker_inherits_verbosity` matches `"debug: worker: running job
  for run"`. This is acceptable as an observable, but rewording a log line breaks three
  tests. A structured signal (status field or exit) would be sturdier.

## 8. The config example test does not parse the documented example

`config::tests::design_example_parses` parses an inline `EXAMPLE` that has already
drifted from the README's example:

- The README hook passes `-Instance . -Stage D:\HoddStage\sql`.
- `EXAMPLE` adds `cleanup-budget`, `vss-cleanup-timeout` and `tags`, which the README
  lacks.

The README block (the one users copy) is never parsed.

**Fix:** extract the fenced `toml` block from `README.md` in the test, as
`hook_context_names_match_power_shell_hooks` already does with `hooks/*.ps1`.

The same gap hides a **README bug**. The README gives
`& $h check-config --config $c 'C:\some\path'`, but `cli.rs` accepts only
`--test-path <PATH>`. A positional argument is a clap error (exit 2). The code is right
and the README is wrong. `check_config_lists_matches` uses `--test-path` and so cannot
notice.

A cheap guard would parse every `& $h ...` line in the README with `Cli::try_parse_from`.

## 9. "Matches restic" password semantics are hand-asserted, not checked against restic

The name `plain_password_matches_restic_text_file_semantics` (and the
invalid-UTF-8 sibling) claims restic parity: BOM stripping, UTF-16LE decoding, Go
`strings.TrimSpace` over Unicode spaces including U+00A0 and U+3000, and multi-line
content kept. The expected bytes are written by hand. I believe they are right, but
nothing compares them with restic.

`interop-bin/restic` is already present for the interop test. Writing each fixture file
and running `restic --password-file <f> cat config` against a repository whose password
is the expected value would prove the claim instead of asserting it.

The Windows CI uses `password-format = "dpapi"` and environment `RESTIC_PASSWORD` for
restic, so the plain-file parity is not exercised there either.

`plain_roundtrip` also carries a regression check for "the old pid-based" temp name. It
guards against a scheme the code no longer has. That is harmless, but it is noise.

## 10. The protocol tests are serde round trips and do not prove version or release handshake behaviour

`job_roundtrip_and_required_fields` and `msg_*` prove `deny_unknown_fields` and required
fields. Good. Nothing tests what the supervisor and worker do when `protocol_version` or
`release` mismatch. That is the scenario the fields exist for: an exe replaced
mid-run, per the README's "Upgrade" section.

`handoff_wipes_job_before_closing_stdin` is a nice ordering test, but it tests
`write_job` against a mock `Write`. The real interplay (a stalled pipe while the
supervisor stays responsive) is covered by `stalled_worker_stdin_is_supervised` on Linux
and the lifecycle `worker-*` cases on Windows, so this is fine.

## 11. Wall-clock cost bought with real deadlines

Several e2e tests wait out real deadlines:

| Test | Deadline cost |
|---|---|
| `expired_hook_budget_skips_vss_and_worker` | 6 s max-runtime |
| `worker_deadline_stop` | 2 x 6 s |
| `stalled_worker_stdin_is_supervised` | 8 s, then the interrupt pass |

The lifecycle harness also waits out 14 s worker deadlines and 10 s hook timeouts, plus
`Assert-Exit` waits of up to 25 s, in about 8 sequential cases.

Durations parse with sub-second units. The deadline arithmetic is already unit-tested
in pure form (`settle`, `release_action`). The e2e only needs to see *a* deadline fire.
Setting `max-runtime` to around 1500ms with `cleanup-budget` around 500ms would make
most of this cost vanish. That holds unless worker start-up on a loaded CI box needs
the margin, in which case a test-only clock scale is the structural answer.

Every hodd invocation also re-runs the repository KDF on open. `full_cycle` makes about
13 invocations, so it pays this every time.

## 12. Smaller items

- **`windows.yml`:** the "Build release executable" step has no `if: !cancelled()`,
  while every later step does. If the release build fails, the e2e step still runs and
  reports a cascade of FAILs whose root cause is only in `build.txt`. The
  `resolve hodd executable` case fails, and every `Invoke-LoggedHodd` then throws
  "Required hodd executable is unavailable". This is tolerable, but noisy.
- **`windows-e2e.ps1` runs `cargo test -p hodd-repo` inside the elevated e2e step**
  (the NTFS filters). This rebuilds the test profile in the middle of e2e and belongs to
  another scope's step.
- **`windows-lifecycle.ps1` `Assert-Reaped`** identifies processes by PID only.
  `Get-Process -Id` after a reap could match a reused PID and falsely report "survived".
  It cannot falsely pass. Low risk.
- **`hook-argv` prints `Raw command lines identical`** but does not assert it. That is
  deliberate, since only the parsed argv must match, but a reader of the logs may take
  the printed line as a check.
- **The `task_time_limit_refuses_an_outgrown_registration` constant** ("10 + 30
  minutes") re-derives the production formula in a comment and a literal (40 and 39).
  If the slack constant changes, the test fails loudly, which is fine. It does not
  mirror the logic silently.
