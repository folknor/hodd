# Verification hunt: binary-reporting

Scope: tests and checks of `status.rs`, `journal.rs`, `eventlog.rs`, `logging.rs`,
`commands/report.rs`, `rest.rs`, `repo.rs`, `units.rs`, `tests/rest_server.rs`, the
reporting side of `tests/e2e.rs`, and the event log and cache checks in the Windows CI
scripts.

Summary: the restorability invariant rests on one Linux test that is local-only (no CI
runs it), restores only a subtree, checks only file bytes, and only covers repositories
written over REST. Local-backend repositories, which hodd supports and which every e2e
test writes, are never shown to stock restic. `status --max-age` is only tested on its
passing branch. Several tests pass whatever the code does: the empty-range guard in
`rest.rs`, the Windows cache-traversal checks (no positive control, and the `root`
level proves cache refusal, not traversal), and the privilege-dependent tests that turn
green as root. The e2e suite spends a lot of time on real deadlines and lock waits.

## 1. The restorability invariant: what the interop test does and does not prove

### 1a. No CI runs the Linux interop test

AGENTS.md: "On Linux x86_64, the interop test proves it against the binaries in
`interop-bin/`". `.github/workflows/windows.yml` is the only workflow and is
`workflow_dispatch` only. `tests/rest_server.rs` is `cfg(linux, x86_64)`, so the
Windows job's `cargo test --workspace` compiles it out. The invariant is checked only
when a developer runs `brokkr check` on a host with `interop-bin/` filled. Nothing
enforces it on a commit. The Windows e2e does run stock restic `check --read-data` and
`restore`, but only on manual dispatch. Doc and setup agree with each other. The word
"proves" overstates a check that runs only when someone remembers. Either add a Linux
workflow that fetches the pinned binaries and runs `rest_server.rs`, or reword the
invariant as "a local check".

### 1b. `restic_reads_what_hodd_wrote` restores a subtree, not the snapshot

The test restores `"{id}:{data}"`, the backed-up root, "because synthetic path
ancestors have no ownership metadata, and restic's lchown can fail in a user
namespace". Stock restic restoring the snapshot as a whole (`restic restore <id>`),
which is how an operator restores (README section "With stock restic"), is never run on
Linux. The synthetic ancestor tree nodes are only parsed (`check --read-data`), never
materialised. The comment describes a real hazard: an operator restoring a Linux
snapshot as non-root may hit exactly that lchown failure. That is a restorability fact
the test walks around rather than records. The Windows e2e does restore the full
snapshot, so on Windows this path is covered.

### 1c. Restore compares bytes only, while README promises mode, owner and times on Linux

README line 8: on Linux hodd "records mode, owner and times". The interop test checks
`a.txt` and `sub/b.bin` contents only. Nodes are checked only for the absence of
`generic_attributes`. Nothing compares the restored mode, mtime, or the node's
uid/gid/mode/mtime against the source, or against what stock `restic backup` records
for the same tree. A regression that wrote mode 0 or mtime epoch would still pass
`check --read-data` and this test. The Windows e2e has a stock-restic comparison for
junction nodes (`junction encoding agrees with stock restic`). Linux needs the same
thing for plain files and directories: back up the fixture with both hodd and stock
restic and diff the `cat tree` nodes field by field, allowing only the documented
differences.

### 1d. Local-backend repositories are never checked by stock restic

`repo.rs` accepts local paths and `local:`. Every test in `e2e.rs` writes a local
repository through hodd-repo's local backend: snapshot tags, parent selection,
reconciliation, partial runs. No test runs `restic check` or `restic restore` on any of
them. So the e2e suite proves hodd can read back what it wrote, which is
self-consistency, not interop. The local backend's layout (shard dirs, temp-and-rename,
file modes) is restic-compatible only by assertion. If local repositories are a
supported production target, add a `restic check --read-data` step to the e2e `Env`
teardown (cheap, since the binary is already fetched). If they are only a test
convenience, README and `repo.rs` should say so.

### 1e. Interop coverage is one small tree

The interop backup is two files (one 3 MiB) in one subdirectory, backed up twice. That
is one or two packs, one index, no tree large enough to split, no empty file, no
symlink, no empty directory, no non-UTF-8 name, no hard link, no sparse or zero-length
data. These are the shapes where restic's decoder is strict (node `type` values, link
targets, `content: null` against `[]` for empty files). "Restorable by stock restic"
is proved for the easy case only. A fixture generator with these shapes, run through
both `check --read-data` and a full restore with a tree diff, would make the invariant
real.

### 1f. `lost_snapshot_reply_is_reconciled` depends on an implementation detail it names in prose

The test's premise is that snapshots go through `write_bytes`, which retries and then
gets 403 from the append-only server. If snapshots moved to `write_new` (which reads
back), the run would succeed with exit 0, and the test would fail on
`assert_eq!(code, Some(1))`. So it does not pass vacuously. But it couples a
reconciliation test to the choice of write path. The reconciliation property ("a
snapshot published without an acknowledgement is reconciled as committed by the next
run") deserves a test that does not depend on how the write fails. It would also be
worth asking why snapshots skip the readback that `write_new` gives every other file:
with readback, this whole `commit = unknown` path would not arise for the common
lost-reply case. That is outside this scope's tests, but the test documents the gap.

The proxy also assumes one request per connection direction ("HTTP/1.1 without
pipelining: once a request is seen, the next server bytes answer it"). With keep-alive,
a late 100-continue or leftover bytes of an earlier reply on the same connection would
make it drop the wrong reply. Today `dropped` plus the exit code catches a misfire.
Note it as fragile.

## 2. `status --max-age` exit semantics: only the passing branch is tested

`commands.rs::status` has five outcomes: unreadable status (error, exit 1), no
`last_success` (exit 1), unparsable time (exit 1), future time (exit 1), too old
(exit 1), fresh (exit 0). README: "fails unless a complete backup is under 24h old".
`e2e.rs::full_cycle` only runs `status --max-age 1h` right after a successful backup,
expecting 0, and `status --json` expecting 0. No test covers:

- `last_success` null (after `hook_abort_and_partial` it is null, an obvious place to
  assert exit 1);
- an old `last_success` (write a status with a 2-day-old time, or use `--max-age 0s`
  if the parser allows it);
- a future time;
- a missing or version-mismatched status file.

An inverted comparison (`age >= max`) would fail `full_cycle`. But a `max_age` that is
ignored when `last_success` is null (returning Ok) would pass every test. That is the
monitoring contract operators rely on, so it is the most important reporting behaviour
to pin. The checks also need not be e2e: `status()` takes a path and a duration, so a
unit test over a written status file with an injected `now` would cover every branch
in milliseconds. That needs the clock passed in instead of `Timestamp::now()` inside
the function, which is the right refactor anyway.

`status --json` is asserted only for its exit code. Its stdout is never parsed. The
text formatter `report::status` and `report::snapshots` (text mode) have no test at
all. Every e2e check reads `status.json` directly or uses `snapshots --json`.

## 3. Tests that pass whatever the code does

### 3a. `rest.rs::read_partial_refuses_an_empty_range`

The backend points at `http://127.0.0.1:9/repo/`. If the empty-range guard were
removed, the request would go to port 9, which is normally closed, and `read_partial`
would still return `Err` (connection refused, after retries with backoff). The test
asserts only `is_err()`, so it cannot tell the guard from a failed connection. It
should use the `serve` helper and assert zero requests, or assert the specific error
code.

### 3b. Windows cache stale-temp traversal (`scripts/windows-cache.ps1`)

The six cases "cache stale-temp traversal skips {Junction,SymbolicLink} at
{root,type,shard}" only assert that a sentinel behind the link survives. There is no
positive control: no real stale temp in an ordinary shard of the same cache that must
be removed by the same run. If `remove_stale_cache_temps` did nothing on Windows (an
early return, a wrong age comparison, a `read_dir` error swallowed as best-effort, or
`is_link` treating everything as a link), all six cases would stay green. The function
is best-effort and logs nothing the test reads, so nothing else catches that. Add a
stale `<64 hex>-tmp-x` file in a real shard, aged two days, and assert it is gone.

The `root` level does not test traversal at all. When the cache root is itself a
junction or symlink, `Cache::new`'s `check_root` refuses it, the repository runs with
"using no cache", and `remove_stale_cache_temps` is never called. The sentinel
survives because cleanup never ran. The test checks for the "using no cache" message,
so it does prove refusal. Its name claims a traversal skip. Rename it to "cache root
alias is refused" and leave the traversal claim to the `type` and `shard` levels.

### 3c. `cache replacement with a second process holding the damaged file open`

`$before` is hashed after the file is overwritten with zeros, so "Open reader did not
retain the old bytes" compares against the zeros, not against the good snapshot. That
is the right check for "the replacement did not write in place", but the message reads
as if it compared with the original. The `finally` block also runs `snapshots --json`
again, which repairs the cache whatever happened. A failure in the case leaves later
cases on a healthy cache, so a repair that only works on the second try would pass the
later cases unnoticed. That is minor, but it is coupling between cases.

### 3d. Tests that silently pass when privileged

`e2e.rs::unreadable_file_is_partial` and `missing_artifact_survives_file_error_cap`
`return Ok(())` when running as root (mode 000 is readable).
`journal.rs::confirming_a_binding_syncs_the_state_directory` skips its only failure
assertion under the same condition. In a root container or a CI runner as root, these
report PASS having proved nothing: the partial-run exit 3, the error cap, and the
`sync_dir` failure path go dark with a green tick. Make them fail loudly or mark them
ignored-with-reason when privileged. A better option is to drive the unreadable-file
path through a seam the test controls (a resolver or source that returns a read
error), so it does not depend on the uid at all.

### 3e. `eventlog::ids` and the event check on Windows

The unit test pins `event_for`, the pure mapping. The Windows e2e case "Application
event renders scheduled status JSON" checks only that some event from the provider
carries the run id, and that its message parses and matches `run_id` and
`snapshot_id`. It does not check the event ID (1000) or the level (Information), which
are exactly what monitoring filters on. Neither the partial, failed nor timeout events,
nor the truncation path in `message()`, are ever written through the real
`ReportEvent` call. `MAX_MESSAGE = 31_000` is justified by a comment about the
insertion-string limit. No test writes a message near that size to the real log to
prove it is accepted whole. As things stand, "1001 partial, 1002 failed, 1003 timeout"
is unproven on Windows. That is the shape AGENTS.md warns about (`cfg(windows)` is
unproven until run).

## 4. Fixtures that diverge from the real shape

### 4a. `reconciled_success_uses_snapshot_time` erases the journal binding

The test simulates "a worker that published but left its run unresolved" by
overwriting `runs.jsonl` with one `started` line. That also deletes the
`{"repository":...}` binding line the real journal starts with. The next run then goes
through the unbound-journal bind path, then reconciles. A real crash leaves a bound
journal. So the test exercises bind-then-reconcile, and the bound-journal reconcile
path (the production path) is covered only by `full_cycle`'s `ghost` (resolved as
`not`) and by the interop lost-reply test (REST only). Append to the journal instead
of overwriting it, as `full_cycle` and `state_directory_refuses_a_second_repository`
already do.

### 4b. Hand-written journal and manifest JSON in e2e

The e2e tests write journal lines and hook manifests as literal JSON strings. Journal
lines are fine as an on-disk contract test. But the schema has no shared constant
between `journal::Entry` and the tests. If a field is renamed (allowed, given no
backwards compatibility), the e2e literal silently becomes an unreadable line. The
test then exercises the "unreadable journal line" path instead of reconciliation, and
can still pass where it only asserts the absence of something. `full_cycle`'s ghost
check does assert `reconciled == true`, so it would catch this. Make sure each
injected line is asserted on positively.

## 5. Coupled and order-dependent tests

### 5a. `full_cycle` is eight tests in one

`full_cycle` chains: repository missing (10), init, manifest hook, incremental parent,
snapshot tags, ghost reconciliation, `--max-age`, run lock (11), wrong password (12),
VSS required (22) and `--no-vss`. Each step depends on the state the previous ones
left. A failure at step 2 hides steps 3 to 10, and a cause in step 4 shows up as a
symptom in step 8. The comment "VSS required cannot be met in M1" refers to a
milestone that no longer exists. Split it into independent tests over a shared
"initialised repository plus one good backup" fixture, which can be built once and
copied, since the repository is local.

### 5b. Global logger verbosity

`logging.rs` keeps verbosity in a process-wide static (`set_verbosity`). No unit test
covers it. `worker_inherits_verbosity` covers propagation end to end via a debug line
whose text (`debug: worker: running job for run`) is matched exactly, so the test is
coupled to a log message's wording. That is acceptable, but any in-process test that
calls `set_verbosity` would leak into others in the same test binary. None does today.

## 6. Expensive tests whose cost buys little

- `status.rs::write_waits_for_the_status_lock_and_then_fails` sleeps the full
  `LOCK_WAIT` (5 s) on every run, to prove a loop gives up. Make the wait a parameter
  of an inner function (or a `cfg(test)` constant) and test it with 100 ms.
- e2e deadline tests run against real wall-clock budgets:
  `expired_hook_budget_skips_vss_and_worker` (6 s), `worker_deadline_stop` (twice 6 s),
  `stalled_worker_stdin_is_supervised` (8 s for the non-interrupt pass, plus a 15 s
  stall guard), `vss_release_is_bounded` (at least 1 s), and the interrupt tests
  polling at 50 ms. Together that is well over 30 s of sleeping per `brokkr check`,
  each spawning the release binary. The properties are about the supervisor's state
  machine (which deadline fires, which release action follows). Most belong in the
  supervisor scope, but their reporting assertions (`commit`, `cleanup`,
  `vss_release`, journal state) are what this scope sees. A deadline clock injected
  through an env var, like the existing `HODD_FAKE_*` seams, would let each run in
  milliseconds. Keep one real-time e2e as a smoke check.
- `rest.rs` tests build a fresh `RestBackend` (a reqwest client with TLS setup) and a
  thread-per-server for each reply variant, about 40 in total. That is cheap enough,
  but `read_full_takes_only_the_file` and `read_full_into_streams...` cover the
  broken-body retry twice with identical replies.
- `rest_server.rs` spawns a real rest-server and restic for two tests. The cost is
  justified, but both tests repeat the setup. A shared server per test binary would
  halve startup, and the saving should go into the extra shapes from 1e.

## 7. Scripted backends: what `rest.rs` unit tests prove

The `serve` helper answers every request with one canned reply, regardless of method
or path. So `read_back_compares_without_buffering_more` proves that the comparison
logic works when the POST and the GET get the same 200 body. It does not model
rest-server's real append-only behaviour (POST to an existing name: 403; GET: the
stored bytes). The real-server behaviour that `write_new`'s doc comment relies on
("rest-server may acknowledge an upload whose name is already taken", "answers 500 when
it stored the file but could not sync it") is not exercised against rest-server
anywhere. `rest_server.rs` never publishes a duplicate pack or index file. The
`write_new` decision table (5xx then readable, lost reply then 403 then readable, 2xx
then different bytes) is tested only against a script that cannot tell a POST from a
GET. A method-aware scripted server (a reply per method and attempt), plus one
real-server test that re-uploads an existing index file, would close that.

`probe_classifies_status` counts requests with `rx.try_iter()` right after the call.
That is correct only because the server thread sends on the channel before writing the
reply. This is worth a comment, since reordering those two lines in `serve` would make
the counts racy.

`append_only_403_on_write_is_not_retried` uses `write_bytes` with
`BackendFile::Snapshot`. Combined with 1f, this pins the exact path the lost-reply bug
depends on.

## 8. Smaller items

- `status.rs::write_read_roundtrip` writes twice to check overwrite, then asserts
  equality and some JSON spellings. It never checks that `vss_release` appears when it
  is `Some`, or the `writer_findings` and `warnings` defaults on read. It is fine as a
  smoke test, but the `status.json` field set monitoring reads is not pinned anywhere
  as a contract. A golden JSON fixture would make field renames deliberate.
- `journal.rs::compaction_keeps_unresolved_and_good_runs_in_order` asserts
  `read_dir(...).count() == 2` (the lock file plus the journal). That counts unrelated
  files and breaks if the lock moves. Assert on names, as the `status.rs` test does.
- `repo.rs::local_probe_distinguishes...` is good. Note that the local `probe` treats
  an empty `list(Config)` as missing, while REST relies on a 404. The two backends'
  "missing" semantics are tested separately and never compared against each other.
- `units.rs` tests are adequate. `parse_duration` feeds `--max-age` through
  `SignedDuration::try_from`. The overflow branch in `cli.rs::parse_max_age` has no test.
- `e2e.rs` header says it "covers ... status, journal reconciliation". Stock restic is
  never pointed at its repositories (see 1d), so readers should not take it as
  interop evidence.

## Document disagreements

- AGENTS.md says the interop test "proves" restorability on Linux. Given 1a to 1e, the
  document overstates. I think the document is the wrong one until the test grows.
  Then the wording can stay.
- `eventlog.rs` module doc says one event per run with ids 1000 to 1003. Only 1000 has
  ever been seen on a real Windows log, and its id was not even checked. The doc is
  plausible but unproven, so the gap is in the tests.
- The README says restore is done "with stock restic, from any machine". On Linux,
  hodd-written snapshots restored as a whole may fail lchown on the synthetic
  ancestors (the test's own comment, 1b). If that is real, the README or the synthetic
  ancestor metadata is wrong. I lean towards the code: synthetic ancestors should carry
  metadata a non-root restore tolerates, as stock restic's do.
