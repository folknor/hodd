# TODO

The VSS requester's contracts are documented in the code (`hodd_vss::SnapshotSet` and
the `win` requester modules). `.github/workflows/windows.yml` (manual, `gh workflow run
windows.yml`) builds `hodd.exe` and runs the native tests, the elevated VSS tests and
`scripts/windows-e2e.ps1` on a GitHub Windows Server 2022 runner; it passes. Proven
there: VSS backup with a locked file, DPAPI, stock restic check and restore with owner,
DACL, SACL, attributes, times and EAs, junction encoding, the scheduled task as SYSTEM,
the Application event rendering the status JSON, cache link refusal, the NTFS atomic
write tests, and every worker and hook lifecycle case (hard kill, deadline, interrupt).
The SQL job (`-f sql=true`) passes too: on SQL Server 2022 Express the hook's
`COPY_ONLY` backup lands verified in the snapshot, restores through stock restic and
passes `DBCC CHECKDB`. SQL Server writes no msdb history for hodd's non-component
`VSS_BT_COPY` snapshot, so database files in a snapshot are a file copy, not a recorded
SQL backup: restore from the hook's `.bak` files, and hodd does not disturb the backup
history or log chain.

## Windows, still open

- Two-hop VHDX mounts: the runner's VSS refuses the fixture with
  `VSS_E_NESTED_VOLUME_LIMIT`, so mount crossing into a child shadow is still untested.
- A real server: `ps/server-smoke.ps1`, least invasive steps first.
- Abrupt power-loss durability of the write-through publication.
- The event source after a PowerShell upgrade (the message file lives in the
  PowerShell installation).
- `vss-test` prints the shadow map's paths as raw UTF-16 code unit arrays; print them as
  strings.
- Open VSS questions: does a timed-out async op settle cleanly when its interfaces are
  released; can the minimum toolchain (`cast_signed`/`cast_unsigned` need Rust 1.87)
  build `hodd-vss` on Windows.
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
   Open option, undecided: support only rest-servers inside the tailnet and speak plain
   `http://` there. WireGuard already encrypts and authenticates the hosts, Tailscale
   ACLs decide who reaches the NAS, and restic data is end-to-end encrypted anyway, so
   TLS (rustls, graviola, certificate handling) could go entirely and the client gets
   much simpler. hodd could refuse URLs whose host is not a `*.ts.net` name or in
   `100.64.0.0/10`. rest-server's own login and append-only mode stay as a second layer.
   The cost: transport security rests wholly on Tailscale being up and configured right.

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
  only runs in the maintenance window with rest-server stopped. `no-start-after` exists
  only to keep hodd out of that window; with M4 it can go.
- Compatibility once deployed. Today hodd promises none (config keys, worker protocol,
  `status.json`, journal, cache layout); once servers run it, an upgrade must not break
  them. The config has a format version (`version = 1`, refused when unsupported);
  `status.json`, the journal and the worker protocol have none yet, and should get one
  before rollout so a new hodd can refuse or migrate an old file instead of misreading it.
- SQL through VSS component mode, as the built-in alternative to `hooks/sql-backup.ps1`:
  a component-mode backup of SQL Server's writer, the way Windows Server Backup does it.
  Large, Windows-only, and restoring it needs VSS restore support. Not chosen: the hook
  makes native `COPY_ONLY` `.bak` files any DBA can restore, without hodd speaking TDS.
- M6: `hodd restore` (stock `restic restore` covers it today).
- Undecided: how much of restic's CLI hodd should cover itself. hodd-repo has the read
  side (open, decrypt, index, snapshots, trees, blobs), but the fork removed upstream's
  maintenance, reporting, restore and VFS code, so it is nearer half than most of it:
  - `snapshots` (exists), `ls`, `cat`: small, on what is already there.
  - `restore` (M6): medium; writing files back with owner, DACL, SACL, attributes,
    times, EAs and junctions. Upstream rustic's restore code is a starting point.
  - `check`: medium; index against packs, optionally reading and decrypting all data.
  - `forget` and `prune`: large and dangerous; rewriting packs and indexes while other
    clients may write. Needs M4's locks first, and a bug destroys backups. Leave to
    restic until then.
  Whatever hodd covers, stock restic stays the disaster-recovery path: an independent
  implementation reading the repository is the proof the backups are good.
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
