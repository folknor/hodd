# Design hunt: repo-verify scope

Scope: `crates/hodd-repo/src/verify.rs` and `verify/`, `bench.rs` and `bench/`,
`lib.rs`'s public surface, `tests/guidance_placeholders.rs`, `tools/hodd-verify`,
`crates/hodd/src/bin/hodd-bench.rs`, `benches/`, `brokkr.d/`.

The short version: this scope holds three test harnesses that grew independently and
now overlap (a fault-injection verifier, a pipeline benchmark, a CLI benchmark), each
with its own synthetic source, its own instrumented backend, its own scenario enum and
its own instrumentation channel into production code. None of them checks the central
contract - restorability by stock restic - although the verifier's name and README
suggest it does. The right end state is one in-crate instrumentation seam, one test
backend, one fixture model, fault cases that run under `brokkr check`, and a stock-restic
oracle applied to every repository any harness produces.

---

## 1. The "parity verifier" verifies self-consistency, not restorability

**Now.** `tools/hodd-verify/README.md` is titled "Backup pipeline parity", the repo
password is "disposable parity verifier password", and the error text says "the parity
verifier". What the cases actually do (`verify.rs`, `verify/fixture.rs`) is inject faults
into `Repository::archive` and then read the result back with hodd-repo's own decoder:
`Tree::from_backend`, `read_first`, `GlobalIndex`, `storage::read_index` over
`DecryptReadBackend::stream_all`. The expected trees are built with hodd-repo's own
`Tree::serialize` and `Node`. So the oracle and the system under test share the
serializer, the node model, the index reader and the crypto. A bug in `Node`'s JSON
shape, tree ordering, or pack framing would be reproduced identically on both sides and
pass.

Restorability by stock restic is proven elsewhere: the interop test in
`crates/hodd/tests/` drives the `hodd` binary end to end. That covers the happy path of
one CLI run. No fault case (skipped source file, a successful backup after a failed one in
the same repository, an incremental with reused blobs, the repo left after a dropped
packer) is ever handed to restic.

**Cost.** The name promises the central invariant; the code checks internal
consistency. A reader of the README believes the faulty-run repositories are proven
restorable. They are not. The repositories most likely to be subtly wrong (after a
cancelled pack write, after a skipped file, after an incremental that reused a parent)
are exactly the ones that never meet restic.

**Right shape.** Split the two questions explicitly:

- *Pipeline behaviour* (cancel, first cause, no snapshot after failure, thread joins,
  ordering under a slow head, open set of an incremental): what verify does now. Rename
  it to say so (fault cases, not parity).
- *Restorability*: one reusable oracle, "given a repository directory and password,
  run `restic check --read-data`, `restic restore` the latest snapshot, and diff against
  the expected tree", living next to the existing interop test machinery and applied to
  every repository a fault case leaves behind (when `interop-bin/` is present). The
  fixture already knows the expected plaintext and metadata, so the diff is cheap.

The in-crate structural comparison is still worth keeping (it pins exact blob-id sets,
which restic will not tell you), but it should be described as what it is.

Reach: README rename, a shared oracle helper (probably in `hodd-test-fixture` or a new
test-support crate), and one call per case.

---

## 2. Fault cases are not part of `brokkr check`

**Now.** The cases are a library module behind the `verify-pipelines` feature, driven by
a separate binary (`tools/hodd-verify`) that re-execs itself per case with a 60 s
watchdog, exposed as `brokkr run verify` (`brokkr.d/programs.toml`). `brokkr check` runs
tests, not this program. The most important concurrency properties of the archive
pipeline (first-cause preservation, no pack write after failure, no live threads after
return, panic propagation) are therefore gated on someone remembering to run a separate
command.

Why it is shaped this way: the cases need `pub(crate)` internals (`Packer`, `Indexer`,
`PackSizer`, `Cancel`, `DecryptBackend`, `TreeItem`, `GlobalIndex`), so they cannot be
integration tests; and they need process isolation for the `/proc/self/task` thread-leak
check and for the watchdog. The answer chosen was a feature that turns a test module into
`#[doc(hidden)] pub mod verify`, plus a 97-line supervisor crate.

**Cost.** A third workspace member and a public-but-hidden API whose only purpose is to
let a test reach internals. Feature-gated hooks in `archiver.rs` and `tree_archiver.rs`.
The cases can rot unnoticed. The tool's thread-leak check is Linux-only and bails
elsewhere, so the cases do not even compile into anything useful on the platform hodd
exists for.

**Right shape.** Make them `#[cfg(test)]` unit tests inside hodd-repo. Process isolation
is achievable from a normal test: each case re-execs the current test binary with
`--exact <name> --nocapture` and an env var marking the child, the standard trick; the
parent applies the timeout. That removes the `verify-pipelines` feature, `pub mod verify`,
`tools/hodd-verify`, and the `program.verify` brokkr entry, and puts every case in the
gate. If a case is too slow for every check, mark it `#[ignore]` so `brokkr test`
(which passes `--include-ignored`) still runs it.

Reach: moderate. The case code moves nearly verbatim; the supervisor loop becomes a
twenty-line test helper.

---

## 3. Two instrumentation systems, two features, cfg in production signatures

**Now.** Production code carries two unrelated observation channels:

- `verify-pipelines`: a `thread_local!` `ACTIVE: Option<Arc<Probe>>` read by
  `verify::tree_item` (called from `tree_archiver.rs`), `walk_finished` and
  `archive_returning` (from `archiver.rs`).
- `bench-harness`: a process-global `OnceLock<Mutex<Measurements>>` in `bench/edges.rs`
  plus `OnceLock<SourceCounters>` in `bench.rs`, fed by `track`, `Work::yielded`,
  `Work::consume`, `joined`, `cancel_recorded`, `cancel_observed`, `file_opened`,
  `chunk_read` from `archiver.rs`, `file_archiver.rs`, `blob/packer.rs` and
  `pipeline.rs`.

The bench channel changes production *types and signatures*: `Pipeline::ordered_map`
gains a `#[cfg(feature = "bench-harness")] yielded: fn(T) -> T` parameter, so every
caller and every unit test in `pipeline.rs` writes `#[cfg(feature = "bench-harness")]
identity` at the call site; `packer.rs` has `type WriterLoad` defined twice under
opposite cfgs and a cfg'd struct field. Paired `#[cfg(not(feature = ...))]` /
`#[cfg(feature = ...)]` blocks appear around the same expression in several places.

**Cost.** Two compile configurations of the pipeline with different signatures; the
Windows lint sweeps and clippy must cover both or one rots. Each new pipeline stage must
remember to thread both kinds of hook. The thread-local in verify only works because the
tree assembler and the archive return happen on the thread that called `archive`; move
tree assembly onto a pipeline thread and the probe goes silent (most cases would then
fail loudly, but `check_order` and the walk-finished bookkeeping would fail for the wrong
reason, which is a confusing diagnosis). The bench globals can be enabled once per process
(`edges::enable` errors on the second call), which is the only reason `hodd-bench` must
be a single-run binary.

**Right shape.** One observer seam, owned by the pipeline, passed in rather than
ambient: an `Arc<dyn ArchiveObserver>` (or a generic parameter defaulting to a no-op
type) carried on `Archiver`/`Pipeline`, with methods for the events both harnesses need
(item submitted/started/completed/yielded/dropped per stage, walk finished, tree item
handed to the assembler, cancel recorded/observed, stage joined, file opened, chunk
read). The no-op impl inlines away, so the hooks can be unconditional: no features, no
cfg on signatures, `ordered_map` always takes its yield callback (identity by default).
Verify's `Probe` and bench's `Measurements` become two implementations. Because it is
passed per archive, both harnesses can run many archives per process and the
thread-affinity trap disappears.

Reach: touches `pipeline.rs`, `packer.rs`, `archiver.rs`, `tree_archiver.rs`,
`file_archiver.rs`. Large but mechanical; it deletes more cfg than it adds code.

---

## 4. The verifier's hook mutates production state

**Now.** `verify::archive_returning(&cancel)` is called by `Archiver::archive` just
before it returns and, if `Cancel` is set, calls `cancel.fail(...)` with a "verifier
secondary failure", to prove the first cause wins. That is a test that reaches into the
production object at a point chosen by production code, under a feature flag.

**Cost.** The production archiver has a call whose only purpose is to let a test
corrupt its state. It also only tests a second failure at one moment (after all joins),
not the realistic race (a second stage failing concurrently with the first).

**Right shape.** First-cause semantics belong to `Cancel` and can be unit-tested on
`Cancel` directly. The pipeline-level property ("a later stage failure does not
displace the pack-write error") is better provoked from outside through the test
backend or source (fail a tree-pack write or a second data write after the first),
which needs no hook at all. With the observer seam from finding 3, an observer
callback could still provoke it, but observers that mutate should be avoided.

---

## 5. Two synthetic sources, two instrumented backends, two scenario vocabularies

**Now.**

| | verify | bench pipeline |
|---|---|---|
| Source | `verify::Source` over fixture entries read from disk | `bench::pipeline::Source` over a generated xorshift template |
| Backend | `verify::storage::Store` wrapping `LocalBackend`, arm/disarm fault | `bench::pipeline::Sink`, counts and drops bytes, gated fault |
| Scenarios | `Fault`: SlowHead, SlowWriter, PackWrite, ... | `Scenario`: SlowHead, SlowSink, Cancel, Steady |
| Gate primitive | `Probe::wait` condvar with timeout | `edges::writer_backlogged` polling every 250 us |
| Entry point | `Repository::archive` | `Archiver::new` directly with a hand-built `ConfigFile` and `Key::new()` |

"slow-head" and "slow-writer"/"slow-sink" are the same experiment in both. The cancel
scenario in bench and the pack-write-failure case in verify are the same fault.

The bench scenario names are written three times: `benches.toml` `choices`,
`Scenario::parse`, and `bench-contracts.lua`. The pipeline fixture's `recipe` string
is dispatched in Rust (`"pipeline-v1" => false, "nested-v1" => true`), so adding a
fixture JSON also requires a code change; the layout should be a field of the fixture,
not a name lookup.

**Cost.** Every pipeline change that affects gating (for instance the pack-queue depth
of one, which both harnesses depend on) must be re-reasoned in two places with two
different gate mechanisms. Bench's `Archiver::new` path skips `Repository::archive`'s
setup (config validation path, index load, parent resolution through the repository),
and verify uses `Repository::archive` while the worker uses
`archive_with_parent_outcome`: three entry points into archiving across harnesses and
production, so neither harness exercises exactly the production call.

**Right shape.** One `test_support` module (cfg(test) plus whatever the bench binary
needs) with: a scriptable source (entries from a fixture model or a generator, with
per-file read delays and failures), a scriptable backend wrapper (pass-through to
`LocalBackend` or to a counting null sink, with per-file-type delay/fail/panic rules),
and one gate primitive built on the observer from finding 3. Verify cases and bench
scenarios become configurations of the same parts. Both should enter through
`archive_with_parent_outcome`, the call the worker makes.

---

## 6. The verifier depends on the CLI benchmark's Python generator and forges hodd's status.json

**Now.** `verify/fixture.rs` shells out to `python3 benches/fixtures/backup-v1.py`,
locating it with `env!("CARGO_MANIFEST_DIR")` joined to `../../benches/fixtures` (a
build-machine absolute path compiled into the binary). It then re-derives node metadata
from a summary manifest (`mtime_unix`, `file_mode`, `directory_mode`, `mutation.regions`)
and from the file naming convention (`strip_prefix('f')` then parse), duplicating the
generator's knowledge of which files it edited. For the incremental case it writes
`state/status.json` with `{"snapshot_id": ...}` purely because the generator's `mutate`
subcommand reads hodd's binary-level status file to confirm a seed exists
(`backup-v1.py` `mutate` and `summarize` read `state/status.json` and the repository
layout).

**Cost.** A repository-library test depends on a CLI-benchmark script, on Python 3.11 at
test time, on the hodd binary's status.json schema (which is explicitly not stable),
and on a filename convention. Changing `status.json` breaks the verifier through a
Python script. The generator is a bench artifact versioned with `brokkr.d` changelogs;
the verifier silently rides on it.

**Right shape.** The fixture generator's contract should be a full manifest, not a
summary: one record per entry (path, kind, mode, mtime, size, content hash, edited
flag). Consumers load it; nobody re-derives. For hodd-repo tests, a Rust generator in
the test-support module produces the same model in memory (no Python, no disk walk), and
the bench keeps its Python script for the CLI benchmark only. `mutate` should take the
seed snapshot id (or nothing) as an argument rather than reading `status.json`.

---

## 7. `hodd-bench` lives in the wrong crate

**Now.** `crates/hodd/src/bin/hodd-bench.rs` is 23 lines that call only
`hodd_repo::bench::run_pipeline`. It touches nothing in `hodd`. It sits in `hodd`
because brokkr's bench definition needs a binary target, and `hodd` already has a
`bench-harness` feature that forwards to hodd-repo's.

**Cost.** Building the pipeline bench compiles and links the whole `hodd` crate's
dependency graph (CLI, Windows bindings on Windows, REST client) for no reason; the
dependency points from the bench through hodd to hodd-repo when it only needs hodd-repo.
It also forces `run_pipeline` and its JSON-producing report to be public API of the
library.

**Right shape.** Put the pipeline bench binary next to what it measures: a
`[[bin]]`/`[[example]]` of hodd-repo (requiring the bench feature until finding 3
removes it), or a `tools/hodd-bench` crate. With the observer seam, `run_pipeline` can
also leave the library's public surface: the binary owns the synthetic source, sink and
JSON report, and the library only exposes the observer trait.

The CLI-bench half (`HODD_BENCH_WORKER_REPORT` in `worker.rs`, global source counters
enabled by env var) is in the right crate but has the same global-state shape; the
counters it reports (`file_opens`, `chunks`, `chunk_bytes`) are close to what
`SnapshotSummary` already counts (`total_files_processed`, `total_bytes_processed`), and
the Python `summarize` recomputes expected opens itself. Consider whether file opens
belong in the summary or diagnostics permanently, which would remove that feature path
entirely.

---

## 8. `guidance_placeholders.rs` is a workspace lint compensating for a stringly typed API

**Now.** A hodd-repo integration test tokenizes every `crates/*/src/**.rs` with a
hand-written Rust lexer, finds `RusticError::new`/`with_source`/`*_guidance_line` calls
with literal templates, and checks that each `{key}` has a matching literal
`attach_context("key", ...)` on the same builder chain. It hard-codes an exemption for
one test in `error.rs`. Its own doc comment admits helper calls, computed arguments and
detached attachments are not checked. It does not scan `tools/`.

**Cost.** The invalid state (a template naming a key never attached) is representable
and is caught only by a heuristic lexer that must keep pace with Rust syntax and with the
builder's method names (the allow-list of chain methods is duplicated from `error.rs`).
A test in one crate polices the sources of sibling crates by walking `..`. Runtime
display leaves unmatched placeholders literal, so a miss ships silently.

**Right shape.** Make it unrepresentable: a `rustic_error!(kind, "template {path}",
path = value, ...)` macro (or a `const fn`/proc-macro check) that validates placeholders
against named arguments at compile time, the way `format!` does. Then guidance and
context are attached in one expression and the test, its tokenizer and its exemption go
away. If a macro is unwanted, at least move this check into brokkr's lint stage
(alongside gremlins and textlint), where workspace-wide source scans belong, and cover
`tools/`.

---

## 9. `lib.rs` public surface and docs are upstream-shaped

**Now.** The crate doc still describes rustic: "high-level actions ... like listing
snapshots and archiving data", and "`*Option` types ... implement
`serde::Serialize` and `serde::Deserialize`" (the README says `ConfigOptions` no longer
deserializes). The doc example's showcase is `get_all_snapshots`, while hodd's job is to
write. Under features the surface also grows `pub mod bench` and `#[doc(hidden)] pub
mod verify`, which are test seams, not API. `pub use jiff` is kept "for hodd's existing
callers", a backwards-compatibility reason the project says it does not honour; the
callers (`journal.rs`, `supervisor.rs`, `commands.rs`, `cli.rs`, `hodd-source`) could
depend on `jiff` directly at the pinned workspace version.

**Right shape.** Rewrite the crate doc for what hodd-repo is (init, open, archive,
exact snapshot read, the listing hodd's status command uses), drop the serde claim,
remove the feature-gated modules from the public surface (findings 2, 3, 7), and drop
the `jiff` re-export in favour of a workspace dependency. Doc wins over code here only in
the sense that the code is fine and the doc is stale.

---

## Lateral findings

- **README contradiction on init order.** `crates/hodd-repo/README.md` says `init`
  "writes like restic ... the config is published before the key", and later says
  "`init` writes the key before the config, restic's order, so an interrupted init can be
  retried". One of them is wrong; the code decides which, and the other bullet should go.
  (Outside scope; not checked against `commands/init.rs`.)
- **README contradiction on `tempfile`.** One bullet says local and cache writes go
  through `tempfile`; a later one says `tempfile` was removed and `AtomicFile` uses
  in-tree `<stem>-tmp-<random>` files; a third still describes
  `tempfile::Builder::make_in`. Stale history left in a document of record.
- **README mentions removed crates as bumped.** "bumped `enum-map` to 3.1.0 and `rstest`
  to 0.29.1" while earlier bullets say both were replaced; and "`serde_with` is built with
  its macros only" while an earlier bullet says `serde_with` was replaced. The README is
  accumulating a changelog rather than describing the current crate; it would be more
  trustworthy as a current-state description grouped by subsystem.
- **verify's `run_case` decides sizes by matching case-name strings** in three
  separate `if`/`matches!` blocks (file count, pack size, compression) after already
  mapping the name to `Fault`. A `Case` struct table (name, fault, count, pack KiB,
  compression, extra checks) would make `CASES` and the dispatch one thing; today a case
  added to `CASES` but not to the `match` fails only at run time.
- **`check_failure` asserts `opens.len() < count` for PackWrite**, which passes as long
  as one file was not opened; it does not bound how much work continued after the
  failure. The bench's `after_request` counters measure exactly that; with one shared
  observer the verifier could assert a real bound.
- **verify `Reader::drop` marks `SecondRead` only if file 1 was fully read**, so a
  regression where file 1 is never opened shows up as a gate timeout ("second reader did
  not finish") rather than a direct diagnosis.
- **bench `Sink::remove` returns "benchmark sink stores no payloads"** via
  `unexpected_read`, a misleading message for a remove.
- **`threads()` bails on non-Linux**, so the whole verifier refuses to run on Windows,
  the platform where the `#[cfg(windows)]` pipeline paths are otherwise unproven.
