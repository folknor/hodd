# TODO

The VSS requester's contracts are documented in the code (`hodd_vss::SnapshotSet` and
the `win` requester modules). Everything under `cfg(windows)` has only been
lint-checked from Linux; nothing has run on Windows.

## Blocked on a Windows build

- Produce `hodd.exe`: cross build from Linux (`cargo-xwin` for msvc, or the `-gnu`
  target with mingw), or build on a Windows box with the MSVC build tools.

## Blocked on a Windows test VM

- `hodd vss-test`, then the ignored tests in `crates/hodd-vss/tests/windows.rs`
  (`-- --ignored`, also with `--features fault-injection`).
- M1 acceptance as a SYSTEM scheduled task (`ps/register-task.ps1`): `restic check`,
  `restic restore`, restore the SQL backup from `hooks/sql-backup.ps1` and run
  `DBCC CHECKDB`.
- M2 acceptance: open/locked files read from the shadow copy, event log entries seen by
  whistle, `complete()`/`abort()` timing, interrupt (exit 130) via the console handler.
- M3 acceptance: stock restic restore on Windows brings back owner, DACL, SACL,
  attributes, creation time and EAs. Check junction encoding against a restic-made
  fixture.
- `write_atomically` (`crates/hodd-repo/src/backend.rs`, `tmp.persist(target)`) replacing
  an existing cache or local file while another process has it open for reading: not
  exercised on Windows. Run the concurrent-write and cache-repair tests of `hodd-repo`
  there, with a second process reading the same cache file.
- Worker creation inside the job (`CreateProcessW` with `PROC_THREAD_ATTRIBUTE_JOB_LIST`,
  Windows Server 2016 or later): hard-kill the supervisor around worker creation and
  check any created worker is already in the job and exits with it; check stdin
  handoff, stdout to EOF, inherited stderr, environment and handle inheritance.
- In-tree atomic write on NTFS: an open reader with delete sharing keeps reading the old
  bytes, new readers see the replacement, no-replace keeps the existing file, and
  publication leaves neither a temporary sibling nor `FILE_ATTRIBUTE_TEMPORARY`. A
  separate abrupt power-loss test, with an already durable parent directory, for
  write-through durability.
- Cache root and stale-temp cleanup with junctions and symlinks at the cache root,
  type and shard levels: refused or skipped, never followed.
- A worker stalled before reading an oversized job on stdin: the soft deadline and
  Ctrl-C terminate and reap it.
- Hook launch inside the job (same `CreateProcessW` path as the worker): compare
  PowerShell's raw command line and parsed arguments with the old launcher (spaces,
  empty arguments, quotes, trailing backslashes, Unicode); stdout and stderr reach the
  hook log, stdin gives EOF, working directory and environment match; hard-kill the
  supervisor right after creation and check the hook dies; normal exit, timeout and
  interrupt clean up descendants.
- Open VSS questions: does SQL Server write msdb history in `VSS_BT_COPY` non-component
  mode; does a timed-out async op settle cleanly when its interfaces are released; can
  the minimum toolchain (`cast_signed`/`cast_unsigned` need Rust 1.87) build `hodd-vss`
  on Windows.
- The Windows integration test of `SnapshotSet`'s drop cleanup accepts any `metadata`
  error as proof the shadow disappeared; it should require not-found specifically.

## Linux-side, can be done now

- Freshness check for speilegg: read each host's newest snapshot raw
  (`restic cat snapshot`), require `summary` present with `error_count` absent or 0, the
  `hodd-run` tag, and the expected artifacts in the tree (`restic ls`). For
  `scripts/check.sh` in mgmt.

## Dependency removal queue

Policy: own the code instead of depending on it, so it can be optimized for our
workload. Codex agents through hrafnar: `write-l2` by default, the hardest parts on
`write-l4`. Every `write-l4` launch needs the owner's approval.

Benches only measure. Anything that checks a replacement behaves like the code it
replaces is tests or a parity tool: an in-repo CLI binary registered as a brokkr
`[program.NAME]` and run with `brokkr run NAME` (today `brokkr run verify`). When a
`write-l4` change needs such a tool, a `write-l2` agent builds it first, against the
old code; the `write-l4` agent only writes the replacement and uses it.

Steps 1 to 3 are done.

4. `globset`, `rand`, `uuid`, `tempfile` and `proptest` are done. `jiff`, `clap` and
   `toml` are undecided: the owner has not settled on replacing them.

Steps 5 and 6 are undecided; they may not happen at all.

5. REST transport (`write-l4`): replace `reqwest` (73 exclusive crates) on the existing
   TLS stack. Preserve redirect credential scope, framing, deadlines, retry rules,
   ranges, streaming, append-only behavior. Evaluate `bytes` with it.
6. Compression and crypto last (`write-l4`). Primitive changes need known-answer tests
   and stock restic interop.

Open laterals:

- `scrypt` keeps password-derived work buffers without wiping them; only owning the
  KDF (step 6) fixes that.
- The pipeline bench has no hotpath instrumentation feature, so `brokkr bench
  --hotpath` refuses it.

## Later

- M4: lock files in hodd-repo, so restic's prune sees hodd backups. Until then prune
  only runs in the maintenance window with rest-server stopped.
- M6: `hodd restore` (stock `restic restore` covers it today).
- A per-run log file. `logging.rs` writes only to stderr, which Task Scheduler discards, so a
  scheduled run's log lines (and the worker's) go nowhere. Proposal: the supervisor writes
  `<run_dir>/hodd.log` (tee stderr, pipe the worker's stderr into it), with RFC 3339 times
  and the run id on every line. Also emit an event for refusals that happen before status is
  written (`no-start-after`, lock held, config load failure).
- Distinct `hodd status` exit codes. Today a missing file, an unparsable file, a config
  error, and "too old" all exit 1, so a check script cannot tell "never ran" from "stale"
  from an unreadable report. Invalid CLI arguments already exit 2 through clap
  (see `exit::Exit`).
- hodd owns event-source registration (in `init`, or a subcommand) instead of
  `register-task.ps1`. While the script owns it, `check-config` could check the
  `EventLog\Application\hodd` registry key, because an unregistered source fails silently
  ("description cannot be found").

- `check-config` prints neither the durations nor `vss`, `vss-writers`, `tags`,
  `no-start-after`, `event-log` or the URL. A `check-config --json` dumping the validated
  `Config` via `Serialize` would show them.
- Move the worker protocol off stdout onto a dedicated pipe (an inherited handle or fd 3), so
  that no linked crate's output can reach the channel.

## Open questions for the owner

- Alternate data streams: restic's format has no place for them.
- Daily full `COPY_ONLY` SQL backups vs. differentials, given the uplink.
- wbadmin target volume on each DC.
- Maintenance window times on speilegg.
- Whether `hodd init` should exist, or repositories are created with restic from
  plantasjen only.
