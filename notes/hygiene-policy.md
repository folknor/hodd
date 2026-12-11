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

## POL-009 - Stop checks spelled at seven sites by convention

Cancellation is checked in the source iterator, the walk, `run` (four times), the file
archiver, `Packer::add`, the packer loop and the Actor. Proposed fix: a `cancel.guard(iter)`
adaptor so a stage cannot forget. (repo-datapath)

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

## POL-005 - Some whole-file reads still trust a listed or maximal size

Buffered whole-file reads and exact snapshot reads now take an explicit ceiling. The config is
capped at 1 MiB and a parent snapshot at 64 MiB. Two paths still trust the server:
- Listing-based reads use the size the backend listed as their ceiling, so a server that
  misreports a size can still inflate the allocation.
- The `read_full_into` fallback for backends without streaming still buffers up to `u32::MAX`.

The 1 MiB config ceiling is a policy choice: a larger config is now refused even where another
reader would accept it. (repo-storage)
