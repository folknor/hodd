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

Proposed fix: a `RunContext`/`Clock`/`Rng` handed in. **Enforce:** extend the root
`clippy.toml` `disallowed-methods` (it already bans `TimeZone::system`) with
`ZonedDateTime::now`, `Timestamp::now`, `SystemTime::now`, `Uuid::new_v4`, `rand::rng`,
`dirs::cache_dir`, `gethostname` and `env::args_os`, with per-site allows. (hodd-operator, hodd-run, repo-storage,
repo-datapath, vss-tooling, hodd-source)

## POL-020 - State that grows without bound

- Compacted `runs.jsonl` still keeps every committed-complete entry, one line per good run:
  entries name no repository, so none can be proven stale (the bugs document has the
  repository-identity gap).
- `.status.json.tmp-<uuid>` files a crash leaves between creation and rename are never
  swept. No sweep is safe: a status file's writers are tied to one run lock only by a
  config comment, so another writer's live temp cannot be told from a leftover, and an age
  cut-off can still hit a suspended writer. Needs a reserved temp namespace and a lock on
  the status directory.
- `sql-backup.ps1` leaves a run-id-named `<db>.<run>.bak.partial` for every failed or killed
  attempt, so a database that keeps failing grows the stage per run. Removing one needs
  evidence from SQL Server that its BACKUP has stopped.
- Supervisor stdout reader: a protocol line has no length cap, the mpsc channel is
  unbounded, and `drain()` empties the queue before the clock and interrupt are checked.
  `WorkerResult.artifacts` has one reply per manifest artifact. A bounded frame and queue
  would need a truncated frame to mark the report incomplete, and a full queue must not
  deadlock the reader join.
- Journal warnings (one per unreadable line) and preflight repository warnings are
  buffered whole before `Diagnostics` caps them.

(hodd-run, hodd-operator)

