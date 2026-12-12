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
- `register-task.ps1` under pwsh 7.1: `EventLog.CreateEventSource` registers the .NET
  runtime's message file, assumed to show the insertion string (hodd's status JSON) for
  every event id the way `EventLogMessages.dll` did under Windows PowerShell; check the
  Event Viewer shows the JSON and not "description cannot be found", and again after a
  PowerShell upgrade.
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

4. `globset`, `rand`, `uuid`, `tempfile` and `proptest` are done. `jiff` and `toml`
   stay: time-zone and offset handling is where a replacement would go subtly wrong,
   and config parsing runs once per process. At most, check whether `jiff`'s bundled
   tz database can give way to the system's. `clap` is undecided.
5. REST transport, agreed but not scheduled. `reqwest` alone brings 73 exclusive crates,
   a tokio runtime among them, for blocking HTTP/1.1 to one rest-server, and pack
   upload to the NAS is the real bottleneck: streaming packs without flattening,
   connection reuse, retry and timeout behaviour under hodd's control, lower worker
   memory. Before writing a client, look for a lighter blocking HTTP/1.1 crate that
   works with rustls and graviola and does not pull in tokio or hyper; adopting one may
   beat owning the code. Either way the order is: a `write-l2` REST bench first (a
   loopback rest-server from `interop-bin/`, unshaped and with a bandwidth and RTT
   cap), then a `write-l2` parity tool against today's reqwest client (the existing
   hostile-response REST tests are its base), then the client or the swap, on
   `write-l4` if written in-tree. Preserve redirect credential scope, framing,
   deadlines, retry rules, ranges, streaming and append-only behaviour. Evaluate
   `bytes` with it. Proxies and HTTP/2 are not needed.

6. Compression and crypto: keep the codec and the primitives. `mzstd` is already a safe
   Rust port with no C, its state reuse is done, a compatible rewrite is tens of
   thousands of lines behind a decoder that faces hostile input, and zstd is not the
   bottleneck against the NAS link. The RustCrypto AES, CTR, Poly1305 and SHA-256 crates
   are constant-time and hardware-accelerated; a second implementation buys little and
   fails silently. Two narrow items instead, both `write-l2`:
   - In-tree scrypt over the existing salsa20 and PBKDF2 pieces (a few hundred lines),
     so its password-derived work buffers are wiped and concurrent opens can be
     memory-bounded. The `scrypt` crate frees them unwiped today. Verify against the
     published test vectors and restic key files.
   - Profile the per-chunk hash, compress, encrypt and MAC passes on the pipeline bench
     and see whether fusing or batching them at hodd's call sites pays; no new
     primitives.
   Worth checking first: whether graviola, already the TLS provider, exposes raw AES and
   SHA-256 in a form restic's format can use, which would let RustCrypto crates go
   without hodd owning any primitive.

Open laterals:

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
