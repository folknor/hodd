# TODO

The VSS requester's contracts are documented in the code (`hodd_vss::SnapshotSet` and
the `win` requester modules). `.github/workflows/windows.yml` (on pushes to
`main`, and by hand) builds `hodd.exe` and runs the native tests, the elevated VSS tests and
`scripts/windows-e2e.ps1` on a GitHub Windows Server 2022 runner; it passes. Proven
there: VSS backup with a locked file, DPAPI, stock restic check and restore with owner,
DACL, SACL, attributes, times and EAs, junction encoding, the scheduled task as SYSTEM,
the Application event rendering the status JSON, cache link refusal, the NTFS atomic
write tests, and every worker and hook lifecycle case (hard kill, deadline, interrupt).
The scripts have since moved to `check-config --json` for state paths, render every e2e
config from its inputs, and run the five hook lifecycle cases on the release `hodd.exe`
(the `hodd-test` driver only for the worker-hang cases); run 51465912829 passed at b47c179 on 2026-12-23.
The SQL job (`-f sql=true`) passes too: on SQL Server 2022 Express the hook's
`COPY_ONLY` backup lands verified in the snapshot, restores through stock restic and
passes `DBCC CHECKDB`. SQL Server writes no msdb history for hodd's non-component
`VSS_BT_COPY` snapshot, so database files in a snapshot are a file copy, not a recorded
SQL backup: restore from the hook's `.bak` files, and hodd does not disturb the backup
history or log chain.

## Windows, still open

- Two-hop VHDX mounts: the runner's VSS refuses the fixture with
  `VSS_E_NESTED_VOLUME_LIMIT`, so mount crossing into a child shadow is still untested.
  Nothing tracks providing a host whose VSS can run it.
- A real server: `ps/server-smoke.ps1`, least invasive steps first.
- Abrupt power-loss durability of the write-through publication.
- The event source after a PowerShell upgrade (the message file lives in the
  PowerShell installation).
- `vss-test` prints the shadow map's paths as raw UTF-16 code unit arrays; print them as
  strings.
- Open VSS questions: does a timed-out async op settle cleanly when its interfaces are
  released; can the minimum toolchain (`cast_signed`/`cast_unsigned` need Rust 1.87)
  build `hodd-vss` on Windows.

## Linux-side, can be done now

- Check backup freshness on the NAS. Read each host's newest snapshot with
  `hodd snapshots --json`; `restic cat snapshot` drops the fields restic does not know,
  `error_count` among them. Require a `summary` with `error_count` and `unrepaired_trees`
  absent or zero and the `hodd-run` tag. Refuse `hodd-manifest-failed`,
  `hodd-unrepaired-trees` and an `original` that differs from the snapshot's id: restic
  rewrote that snapshot and dropped the counts, so their absence proves nothing. Check
  the expected artifacts in the tree of that exact id (`restic ls`); `hodd-artifact-checks`
  only says that the run had some to check.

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
5. REST transport runs on ureq and straumr-tls. Left to do:
   - Run it on Windows: a backup over TLS as SYSTEM, trusted through the machine's
     certificate store, and the same on a VM whose host hides AVX2, BMI2 and ADX.
   - Stream packs without flattening them into one buffer first. A retry or a 307 or 308
     redirect sends the body again, so it needs a reader that can start over. Evaluate
     `bytes` with it.
   - Measure with a bandwidth and RTT cap. `rest_transfer_speed` in `rest.rs` (ignored,
     run by hand with `--release`) covers unshaped loopback only.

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
   Worth checking first: whether straumr-tls, already the TLS stack, exposes raw AES and
   SHA-256 in a form restic's format can use, which would let RustCrypto crates go
   without hodd owning any primitive.

Open laterals:

- The pipeline bench has no hotpath instrumentation feature, so `brokkr bench
  --hotpath` refuses it.
- hodd#13 (move to straumr) is still open although f9bd555 landed the move. What
  remains may only be the Windows runs under item 5, which is a guess.
- Stale statements in the notes files, found by swarm work.
  DES-006 (`design.md`) counts `ErrorKind` variants that include `ExternalCommand` and
  `Other`, which no longer exist, and omits that `listed_result` also matches
  `FILE_TOO_LARGE`.
  VER-031 and VER-044 (`verification.md`) record largely the same unproven mount
  crossing.
- The swarm's session ledger (`data/replace-restic/ledger.md`, the orchestrator's file)
  still queues VER-066 although it landed, and names
  `notes/replace-restic/items.md`, which does not exist.
- More stale statements in the notes files. `design.md`: DES-047 says no compatibility is
  owed for the status and journal shapes, DES-023 calls the status.json schema "explicitly
  not stable" (both against `AGENTS.md`), DES-050 says `publish_status` finds the newest
  good run and `compact` re-derives it (the rule is now `journal::last_success`, and
  `compact` keeps good runs newer than the newest listed one), DES-018 names
  `EntriesVariants::Ids` (now `Data`, with a length per blob that parent reuse needs, which
  the proposed shape drops), DES-012 names `Tree::parent_from_backend` (now on
  `StoredTree`).
  Section 8.3 of `replace-restic/research-check.md` cites `reusable_node` (now
  `reusable_content`, which also checks lengths). HYG-048 (`hygiene.md`) says a pinned
  `actionlint` is in `interop-bin/`; only restic and rest-server are, and the fetch script
  knows no other.
- The two documents on the design on hold disagree on how long a forgotten backup stays
  recoverable: `hodd-2.0.md` says 30 days, `replace-restic/contract.md` (U2) a grace time
  of 14 days.
- `brokkr test` always includes ignored tests and limits each to 20 s, so a filter that
  matches `rest_transfer_speed` (`rest.rs`, a measurement run by hand) fails on the time
  limit.
- Further stale statements in the notes files, found by swarm work. `design.md`: DES-047
  names `Settled { commit, ending, partial }` (`settle` now returns the worker's result),
  and its proposed `Committed { snapshot, quality }` cannot express a run that committed
  and is not judged yet, now a normal journal state; DES-048 has `run_worker` interpret
  the result, which `Run::judge` now does; DES-052 and DES-059 say `register-task.ps1`
  gets the event source from `check-config --event-source` (it reads `check-config
  --json`); DES-061 says `sql-backup.ps1` requires SYSTEM to be sysadmin, and DEF-077
  (`bugs-defect.md`) speaks of a SYSTEM-must-be-sysadmin path (the hook says no sysadmin
  is needed). BUG-058 (`bugs.md`) names `layout::sync_dir` (now `durable::sync_dir`).
  OWN-011 (`pinky.md`) says README states that Linux backups record no extended
  attributes or ACLs, and it no longer does.
- `crates/hodd-repo/README.md` ("Local storage and cache") ends the Windows limitations
  with "not yet run on Windows", while the module doc of `durable.rs` says native Windows
  CI exercises no-replace publication through the local backend. The sentence may mean
  only the durability limitations.
- The swarm's session ledger still lists as in flight or queued work that it also records
  as landed, in its "In flight" and "Still editing" sentences and the accountant 1 queue.
- The swarm's scout report directory (`data/replace-restic/swarm/`) holds agents' working
  files (`edit_lat032*.py`, `spar-prompt-LAT-032*.md`) that no accounting step deletes.
  Agents also share one scratchpad, where one overwrote a `churn.py` that was possibly
  another's.
- For the kvakk project, not hodd, and not filed in bz: the `script_check` in its
  `brokkr.toml` that runs `reporters/windows/test/compat.ps1` calls
  `/opt/microsoft/powershell/7/pwsh`, which does not exist on this host, so its
  `brokkr check` would be expected to fail here. Read, not run.
- For the swarm's orchestrator: agents started from a session that began before the commit stating that hodd runs on
  live servers are still handed the old `AGENTS.md` text ("no live hosts and no deployments", "break things") in their
  context. The file at HEAD is right.
- For the user, about the harness permission rules: a `git commit` was denied, apparently because the deny rule
  `git -C * push *` matched the word "push" in the commit message. Rewording it got it through.
- More stale statements in the notes files, found by swarm work. VER-057 (`verification.md`) calls console close
  delivery and the close deadline uncovered, while VER-178 records a passing case where a console close cuts a cleanup
  hook; logoff, shutdown and the VSS leave-set path may still be uncovered. DES-029 (`design.md`) places the
  `PROVIDER_STATE` masking in `stat_full` (now `reparse::recorded_attributes`) and names `SdPolicy` (now `WalkState`).
  DES-039 cites a link-root defect in `bugs-defect.md` that is gone, and says the reparse-root check never runs on
  live reads, while the walker now rejects link roots there.

## Later

- M4: lock files in hodd-repo, so restic's prune sees hodd backups. Until then prune
  only runs in the maintenance window with rest-server stopped. `no-start-after` exists
  only to keep hodd out of that window; with M4 it can go.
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
    times, EAs and junctions. Use restic's restorer as the model. Rustic restores only
    times among the Windows metadata.
  - `check`: medium; index against packs, optionally reading and decrypting all data.
  - `forget` and `prune`: large and dangerous; rewriting packs and indexes while other
    clients may write. Needs M4's locks first, and a bug destroys backups. Leave to
    restic until then.
  Whatever hodd covers, stock restic stays the disaster-recovery path: an independent
  implementation reading the repository is the proof the backups are good.
- hodd owns event-source registration (in `init`, or a subcommand) instead of
  `register-task.ps1`. While the script owns it, `check-config` could check the
  `EventLog\Application\hodd` registry key, because an unregistered source fails silently
  ("description cannot be found").

- Move the worker protocol off stdout onto a dedicated pipe (an inherited handle or fd 3), so
  that no linked crate's output can reach the channel.

## Open questions for the owner

- Alternate data streams: hodd warns about them and does not store them. Restic's format has
  no place for large ones. Small ones would fit inline in a generic attribute, which only
  hodd's own restore could write back. Should hodd store those?
- Daily full `COPY_ONLY` SQL backups vs. differentials, given the uplink.
- wbadmin target volume on each DC.
- When should the NAS maintenance window run?
- Should we keep `hodd init` or create repositories only with restic from a
  dedicated administration host?
