# TODO

VSS requester design is in `docs/design-vss.md`. Everything under
`cfg(windows)` has only been lint-checked from Linux; nothing has run on Windows.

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
- Open questions from the VSS design: does SQL Server write msdb history in
  `VSS_BT_COPY` non-component mode; does a timed-out async op settle cleanly on release.

## Linux-side, can be done now

- Freshness check for speilegg: read each host's newest snapshot raw
  (`restic cat snapshot`), require `summary` present with `error_count` absent or 0, the
  `hodd-run` tag, and the expected artifacts in the tree (`restic ls`). For
  `scripts/check.sh` in mgmt.

## Dependency removal queue

Policy: own the code instead of depending on it, so it can be optimized for our
workload. Codex agents through hrafnar: `write-l2` by default, the hardest parts on
`write-l4`. Every `write-l4` launch needs the owner's approval; only step 2 has it.

Step 1 (the small cleanup) is done.

2. Own the pipeline (`write-l4`): replace `pariter` and both direct
   `crossbeam-channel` uses (packer ingress, metadata enumeration) with in-tree code on
   `std::thread::scope` and bounded channels. Ordered map with a reorder window that
   counts queued, running and completed-but-unyielded items together (a bounded output
   channel alone leaves the reorder buffer unbounded when the first item stalls).
   Distinct close, cancel and panic outcomes; cancellation stops pulling new work.
   Preserve `Cancel`'s first cause and the packer's finalize and drop contracts. Test a
   stalled first item, receiver drop, worker panic, concurrent enumerations, a failing
   final pack write. Measure peak retained bytes, time to stop and throughput with the
   benches; anything that checks the replacement behaves like pariter (ordering,
   cancellation cause, outputs) is a separate parity harness or tests, never a bench. A
   parity or verification tool is an in-repo CLI binary registered as a brokkr
   `[program.NAME]` and invoked with `brokkr run NAME`, like pbfhogg's `pbfhogg-verify`.
   If the replacement needs a parity harness, a `write-l2` agent builds it first,
   against pariter; the `write-l4` agent only writes the replacement and uses it.
3. Small and test-only crates: `rstest`, `mockall`, the rest of `insta`, `serde_with`,
   `enum-map`, `itertools`, `bytesize`, `ecow`; `proptest` once seeded generators can
   replay failures.
4. `globset` against a differential corpus; one secure randomness and ID source
   (`rand`, `uuid`); shared atomic writes and test fixtures (`tempfile`); trim `jiff`
   features first; then `clap` and `toml`.

Steps 5 and 6 are undecided; they may not happen at all.

5. REST transport (`write-l4`): replace `reqwest` (73 exclusive crates) on the existing
   TLS stack. Preserve redirect credential scope, framing, deadlines, retry rules,
   ranges, streaming, append-only behavior. Evaluate `bytes` with it.
6. Compression and crypto last (`write-l4`). Primitive changes need known-answer tests
   and stock restic interop.

Found by the dependency sweep, not yet acted on:

- `hodd-source` builds extended attributes as a JSON `Value` and converts it, and a
  failed conversion silently yields no attributes.
- Metadata reads allow 256 MiB stored and 16 GiB decoded per file, four readers per
  enumeration: format limits, not a memory budget.
- `Key` is `Copy`, so call-site zeroizing cannot wipe every copy.
- The TLS provider setup discards the result of `install_default()`.
- 77 checked-in `.snap` files against 10 live snapshot cases.
- `zstd_encode_into` builds a compressor per call and decode a decompressor per frame;
  reuse them per worker (no codec rewrite needed). Measure first.

Found while dissolving `docs/design.md`, not yet acted on:

- An ancestor of a VSS root can turn into an unplanned reparse point without the
  resolver noticing.
- A Windows supervisor crash between creating the suspended worker and assigning it to
  the job object leaves the suspended child behind.
- A file read whose length differs from its stat size records the actual length
  silently, with no warning.
- `vss-test` canonicalizes roots without the supervisor's alias check; `check-config`
  does not canonicalize roots, and its machine-readable modes skip the hostname lookup.
- A failed initial journal append returns before status is published, so status says
  nothing about that run.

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
