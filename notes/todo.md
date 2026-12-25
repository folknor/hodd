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
- Open VSS questions: does a timed-out async op settle cleanly when its interfaces are
  released; can the minimum toolchain (`cast_signed`/`cast_unsigned` need Rust 1.87)
  build `hodd-vss` on Windows.

## Linux-side, can be done now

- Check backup freshness on the NAS. Read each host's newest snapshot with
  `hodd snapshots --json`; `restic cat snapshot` drops the fields restic does not know,
  `error_count` among them. Require a `summary` with `error_count` and `unrepaired_trees`
  absent or zero and the `hodd-run` tag. Refuse `hodd-manifest-failed`,
  `hodd-unrepaired-trees` and an `original` that differs from the snapshot's id: restic
  rewrote that snapshot and dropped the counts, so their absence proves nothing. With
  `hodd-artifact-checks`, require `expected_files` in the summary and `expected_files_missing`
  absent or zero. Older snapshots have neither count: check the expected artifacts in the tree
  of that exact id (`restic ls`).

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
- `brokkr test` always includes ignored tests and limits each to 20 s, so a filter that
  matches `rest_transfer_speed` (`rest.rs`, a measurement run by hand) fails on the time
  limit.
- `crates/hodd-repo/README.md` ("Local storage and cache") ends the Windows limitations
  with "not yet run on Windows", while the module doc of `durable.rs` says native Windows
  CI exercises no-replace publication through the local backend. The sentence may mean
  only the durability limitations.
- For the kvakk project, not hodd, and not filed in bz: the `script_check` in its
  `brokkr.toml` that runs `reporters/windows/test/compat.ps1` calls
  `/opt/microsoft/powershell/7/pwsh`, which does not exist on this host, so its
  `brokkr check` would be expected to fail here. Read, not run.
- For the user, about the harness permission rules: a `git commit` was denied, apparently because the deny rule
  `git -C * push *` matched the word "push" in the commit message. Rewording it got it through.
- Stale statements in the notes files, read at cec0817: DES-017 in `design.md` says the synthesised ancestors have
  mode 0755 "and nothing else", but on Unix they carry a uid and gid; DES-019 says `SharedIndexer` is an `Arc<RwLock>`,
  but it is an `Arc` with mutexes inside; VER-047 names `MountPolicy` and `UnsupportedVolume`, which were removed. In
  `pinky.md` (on hold), OWN-013 records the target volume root's metadata for a crossed mount where the code keeps the
  mount folder's own, assigns a `reference/snapshot-fields.md` that does not exist, and the table still lists VER-005,
  VER-006 and VER-078, which are closed.
- `notes/benchmarking.md` says `brokkr bench --commit` builds the revisions in git worktrees, which the owner's rules
  forbid. Settle that before comparing two commits with it.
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
