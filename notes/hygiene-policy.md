# Hygiene: per-site policy, ambient dependencies, shared state, unbounded growth

From the hygiene hunt (six scopes, one Opus hunter each), questions 5-8. Hunt reports are
work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-channels.md`, `hygiene-dead.md`, `hygiene-host.md`, `bugs.md`.

```
1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.
```

## POL-001 - Two hand-rolled child supervision loops

`hooks::run` and `supervisor::run_worker` each implement "poll `try_wait`, check the
deadline, check the interrupt, kill, wait". They differ in reap bounding (see the bugs
document) and in containment. `hooks::run` with `budget == 0` still spawns and then kills,
which logs "timed out after 0s". Proposed fix: one supervised-child helper with a bounded
reap and job-object containment, checking the budget before spawning. (hodd-operator)

## POL-002 - "Worker is gone" is a convention spread over five booleans

`worker_stuck`, `stuck`, `stopped`, `started` and `fatal` decide the commit state, and the
`Commit::Unknown if started else Not` rule is written three times in `run_worker`.
`release_vss` trusts `worker_stuck`. Proposed fix: `run_worker` returns a `WorkerOutcome`,
a pure function maps it to `(Commit, Quality, Exit)` (unit-testable without processes), and
`release_vss` takes a `&WorkerGone` token that only a reaped child can produce. The
deadline, stuck and interrupt-during-worker paths have no e2e coverage. A
`HODD_FAKE_WORKER_HANG` and a configurable reap timeout would give them some. Related: the
`Msg::Started` meaning carries the `Commit::Unknown` decision, and a comment at the `send`
site would protect it. (hodd-run)

## POL-003 - `retry` is the only backoff owner but knows no deadline or interrupt

It should also own the time budgets (the overrun defect is in the bugs document). The probe
does not go through `retry`, so one transient error at start is an immediate exit 1 where
the next request would have been retried five times. Proposed fix: probe via `retry`, with
404/401/403 permanent. (hodd-run)

## POL-004 - Four bounded body readers in `rest.rs`

`read_body`, `read_file_body`, `body_differs` and `ListingBody::refill` each re-implement
`take(max + 1)`, the `Interrupted` retry, a 64 KiB chunk and the whole-body deadline
(`check_deadline` and `ListingBody::deadline` duplicate each other). **Enforce:** one
`BoundedBody<R>` with its own test suite. (hodd-run)

## POL-005 - Whole-file read ceilings chosen per caller, mostly none

`stream_all` and `find_key` use the listed size. `Repository::open` reads the config with
`read_full` and no ceiling (`repository.rs:223`). `get_file` (and so the parent snapshot),
`stream_list` and `CachedBackend::read_full` use `u32::MAX`, so a misbehaving server can make
hodd allocate up to 4 GiB per file. **Enforce:** the ceiling becomes a required argument, and
the uncapped methods are removed or deprecated. (repo-storage)

## POL-006 - Range validation and shard-dir creation implemented per store

"`offset+length` inside the file" is checked at `local.rs:378-387`, `cache.rs:727-738` and
`cache.rs:266-278`, with different error kinds and texts (also `ErrorKind::Backend` vs
`InputOutput` for the same failed read). `io_err` exists twice as identical private copies
(`backend.rs:195`, `layout.rs:19`). Proposed fix: `check_range` beside `check_at_most`, and
one `io_err`. (repo-storage)

## POL-007 - "A listed file whose bytes are bad" decided per call site

`GlobalIndex::new_from_collector` fails the whole load on one bad index file, while
`SnapshotFile::list_all` tolerates bad snapshot files. Each choice may be right, but there is
no shared vocabulary. Proposed fix: `stream_all` returns a `Listing<T> { ok, unreadable }`.
(repo-storage)

## POL-008 - Damaged parent data handled four ways

`parent.rs` turns a dir node without a subtree into `NotFound`, a non-dir node into a
`warn!` plus `None`, and missing data blobs into a per-file `warn!` plus `NotFound`. The tree
archiver adds a fourth way. There is no single "parent node is trustworthy" predicate and no
degraded count in the summary. (repo-datapath)

## POL-009 - Stop checks spelled at seven sites by convention

Cancellation is checked in the source iterator, the walk, `run` (four times), the file
archiver, `Packer::add`, the packer loop and the Actor. Proposed fix: a `cancel.guard(iter)`
adaptor so a stage cannot forget. (repo-datapath)

## POL-010 - Size conversions with per-site errors

`config.rs` repeats `.as_u64().try_into().map_err(construct_size_too_large_error)` eight
times. `BasicPacker` converts usize→u64→u32 through separate error kinds. **Enforce:** typed
`PackSize`/`ChunkSize` fields. (repo-datapath)

## POL-011 - Hand-written little-endian parsers with different bounds rules

`dirinfo::u32_at`, `reparse::{u16_at,u32_at,wide}` and `winattrs::parse_full_ea` each handle
bounds their own way. `parse_full_ea` does not check that `NextEntryOffset` advances past the
record; it is safe, but for a different reason than `dirinfo`'s explicit check. **Enforce:**
one `LeCursor`, plus a property or fuzz test over all three (they are portable). The
`.`/`..` filtering contract for `Names` is held by convention on Unix. (hodd-source)

## POL-012 - Manifest validation split and incomplete

The run id is checked in `hooks.rs` and the artifacts in the worker. Nothing checks that
paths are absolute, under a configured root, or of the stated size. Validate once, at read.
(hodd-operator)

## POL-013 - hodd-vss budgets and free guards invented per site

`create`, `complete` (twice) and the Drop/abort path (no budget) build budgets differently.
Free guards come three ways (`with_free`, a local `Free`, and the `Find`/`Handle` structs),
each with its own failure policy. `CleanupIssue` for `DeleteSnapshots` and `AbortBackup` is
built in two places with different detail. `Budget::check("IsVolumeSupported")` runs once
before an unbounded planning pass. See the VAL entry on finish-phase budgets. (vss-tooling)

## POL-014 - Ambient clock, randomness, environment and process identity

- **hodd:** `Uuid::new_v4`, `Timestamp::now` (supervisor twice, `Entry::new`,
  `commands::status`), `ZonedDateTime::now`, `Instant::now`, `std::env::var` for FNTB,
  `current_exe`, `vss::system()`, `interrupt::requested()` read inside `hooks::run`, and
  `process::id()` in temp names. `config::default_host` reads `COMPUTERNAME` or
  `/proc/sys/kernel/hostname` inside `Config::parse`. The NetBIOS name is truncated to 15
  characters, and an empty value silently becomes `"unknown"`, which starts a fresh parent
  chain. Proposed fix there: resolve in `main`, use `GetComputerNameExW(DnsHostname)`, and
  refuse `"unknown"`.
- **hodd-repo:** `ZonedDateTime::now` in `SnapshotFile::default`, `SnapshotSummary::default`
  (twice, so start and end differ by construction), `finalize`, `from_options` and
  `KeyFile::generate`. Wall-clock `SystemTime::now` for ages in `Indexer` and the packer (a
  backwards step gives an error, which is warned). `Timestamp::now` for pack time.
  `gethostname()`/`args_os()` when unset. `rand::rng` in `random_poly`, and `Id::random` and
  `Key::new` in `init`. (Nonces and salts should stay on the OS RNG; `random_from_rng`
  exists but is unused.)
- **hodd-vss:** `Instant::now` in budgets, `RandomState` jitter, `thread::sleep`.
  Injecting `Clock`/`Sleep` would let the retry logic move to a portable, Linux-tested module
  like `plan` and `writer`. That logic is currently untested anywhere.
- **hodd-source:** `LiveResolver::verbatim` chooses shape with `cfg!(windows)`, which a pure
  function would avoid. No clock, rng or cwd use.

Proposed fix: a `RunContext`/`Clock`/`Rng` handed in. **Enforce:** `clippy.toml`
`disallowed-methods` (`ZonedDateTime::now`, `Timestamp::now`, `SystemTime::now`,
`TimeZone::system`, `Uuid::new_v4`, `rand::rng`, `dirs::cache_dir`, `gethostname`,
`env::args_os`), with per-site allows. (hodd-operator, hodd-run, repo-storage,
repo-datapath, vss-tooling, hodd-source)

## POL-015 - Hooks inherit the whole supervisor environment

The "never the password" promise holds only because the password never enters the
environment. Restic's `RESTIC_PASSWORD` convention or a future credential variable would flow
to every hook. **Enforce:** `env_clear()` plus an allowlist. (hodd-operator)

## POL-016 - Process-global state whose safety rests on one use per process

- `interrupt::{REQUESTED, DONE}` are never reset. `vss-test` releases without installing
  the handler, so Ctrl-C kills it mid-COM.
- hodd-source `LOW_PRIVILEGES` is a static `AtomicBool`. A second walk in the process would
  inherit "no SACLs" without the note. Move it into `Shared`.
- hodd-vss fault statics are covered in the bugs document.

(hodd-run, hodd-source)

## POL-017 - Ordering-only safety in shared structures

- `runs.jsonl` torn-line repair is safe only under the run lock, but `Journal` does not
  require it. Make `Journal::new` take `&RunLock`.
- `Notes` (`Arc<Mutex>`) is read after the walk by ordering. A consuming `finish()` would
  make that structural.
- `LiveReadFailures` has a walk-thread writer and a consumer-side reader, and is correct
  because `finalize` runs after the walk drains. Make `take` consume the handle.
- One `SharedIndexer` is used by both packers and `finalize`, which is safe because
  `finalize` runs after the joins. Have the packers hand back their contributions.
- hodd-vss `complete()` disarms the session by setting `creation = Failed`, which is false.
  Add a `Disarmed` state.
- The cache single-flight `lock_pool` is per `CachedBackend`, and every open builds a new one,
  so across opens only the atomic rename protects. It is keyed by `Id` alone. The comments
  should say this.

(hodd-operator, hodd-source, repo-datapath, vss-tooling, repo-storage)

## POL-018 - Locks held across blocking network work

- `Packer`: `raw_packer.write()` is held while `save()` hashes and sends into a `bounded(1)`
  channel. That waits for the NAS write, and every dedup `read().has()` waits behind it.
  `BasicPacker::has` is also a linear scan, O(n²) per pack.
- `Indexer::add` calls `save()` (a network write) under the `SharedIndexer` write lock.
- `CachedBackend::read_partial_checked` and `read_full_verified_at_most` hold the per-id lock
  across a whole pack transfer, which is single-flight by design.

Proposed fix: take the work out under the lock and send after releasing it. (repo-datapath,
repo-storage)

## POL-019 - Shared `[status] file` and `state_dir` from the config's directory

Two configs with different state dirs but the same `[status] file` run with different locks
and overwrite each other's status. Mutual exclusion rests on every invocation agreeing on the
config path. Proposed fix: derive the status file from the state dir only, or document it.
(hodd-operator, hodd-run)

## POL-020 - State that grows without bound

- `runs.jsonl` is append-only, and `latest()` parses all of it every run. Compact it.
- `<state>/runs/<id>/` is never pruned, and hook logs have no size cap. Add retention.
- `.status.json.tmp-<pid>` leftovers (see the bugs document).
- The supervisor's `warnings` is uncapped, and `status.json` grows with it.
- `sql-backup.ps1` keeps the `.bak` of every database ever seen. Stale ones are backed up
  nightly and are not in the manifest.
- The cache never evicts packs (only snapshot and index files are purged), not even after a
  prune, and never removes other repository-id directories. Proposed fix: purge packs
  against `list(Pack)`.
- `TreeArchiver::skipped` holds every unchanged tree id (possibly millions) for a rare
  repair. `LiveReadFailures` holds whole tree `Bytes` per failure.
- Worker per-file errors are logged at warn even beyond the 20 kept, which can be 10^6 lines.
- Supervisor stdout reader: `lines()` has no length cap, and the mpsc channel is unbounded.
- Open directory handles: every `BackupFile` holds its parent's `Arc` handle, bounded only by
  hodd-repo's read-ahead. Directory listings are held whole per stack level.
- In-flight chunk memory is about `chunk_max × workers × readahead` across three
  core-count-sized pools (see the HOST entry on parallelism).

(hodd-operator, hodd-run, repo-storage, repo-datapath, hodd-source)

## POL-021 - Three repository opens and three KDFs per run

The supervisor, the worker and `check_artifacts` each open the repository, and each runs
scrypt and logs `passed_over_keys_warning` its own way. Proposed fix: an index refresh on the
existing repository. This is structure and cost, not correctness. (hodd-run)

## POL-022 - Two `platform` modules and scattered `unsafe`

`crate::platform` and `password::platform` are both OS shims, and `interrupt.rs` and
`eventlog.rs` hold more `unsafe`. **Enforce:** fold them into one module, with
`#![deny(unsafe_code)]` everywhere else. (hodd-run)
