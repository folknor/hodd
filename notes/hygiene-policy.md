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

The snapshot host, the repository library's host/argv defaults and its system-zone clock
are settled, and the root `clippy.toml` bans the wall clock (`Timestamp::now`,
`ZonedDateTime::now`, `SystemTime::now`), `Uuid::new_v4` and process argv, each remaining
read carrying an `#[expect]` that says why. What is left is injection, which the lint only
makes visible:

- **hodd:** the supervisor mints its run id and reads the wall clock and `Instant::now`
  itself, and reads `current_exe`, the FNTB environment, `vss::system()` and the global
  `interrupt::requested()` (also inside `hooks::run`), so its decisions are testable only
  through the e2e binary. A context handed in (clock, run id, env lookup, worker command,
  VSS provider, cancel token) is the shape.
- **hodd-repo:** the wall clock (`now_utc`) and `Instant` ages cannot be injected, so the
  pack/index age flush and `init` are not golden-testable; the summary durations are
  wall-clock differences and go wrong across a clock step. Randomness stays on the OS
  CSPRNG (`rng()` for keys, nonces, salts, ids and `random_poly`); not a target.
- **hodd-vss:** `Instant::now` in budgets, `RandomState` jitter, `thread::sleep`.
  Injecting `Clock`/`Sleep` would let the retry decision move to a portable, Linux-tested
  module like `plan` and `writer`. That logic is currently untested anywhere.
- **hodd-source:** `LiveResolver::verbatim` (`resolve.rs`) and `roots.rs` choose path shape
  with `cfg!(windows)`, which a pure function would avoid.

(hodd-operator, hodd-run, repo-storage, repo-datapath, vss-tooling, hodd-source)

## POL-020 - State that grows without bound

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

