# TODO

Design and milestones: `docs/design.md`, `docs/design-vss.md`. Everything under
`cfg(windows)` has only been lint-checked from Linux; nothing has run on Windows.

## Blocked on a Windows build

- Produce `hodd.exe`: cross build from Linux (`cargo-xwin` for msvc, or the `-gnu`
  target with mingw; `zstd-sys` and `ring` need a real cross C compiler, unlike the lint
  sweep's stubs), or build on a Windows box with the MSVC build tools.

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
- Add a `CLAUDE.md` containing `@AGENTS.md`.
- `docs/design.md:351` still calls hodd's cache directory "the rustic cache"; reword it
  to "the repository cache" (stale since the fork).
- `crates/hodd-repo/README.md` (the changelog against upstream) does not record the UP1
  change (a parent-matched tree is no longer assumed present; `backup_tree` falls through
  to the index check). Add a line; bundle with the next code change.

## Later

- M4: lock files in hodd-repo, so restic's prune sees hodd backups. Until then prune
  only runs in the maintenance window with rest-server stopped.
- rustls `ring` provider is deprecated in 0.23.48 (no post-quantum kex); revisit the
  REST backend's TLS provider once aws-lc cross-builds for the Windows target.
- M6: `hodd restore` (stock `restic restore` covers it today).

## Open questions for the owner

- Alternate data streams: restic's format has no place for them.
- Daily full `COPY_ONLY` SQL backups vs. differentials, given the uplink.
- wbadmin target volume on each DC.
- Maintenance window times on speilegg.
- Whether `hodd init` should exist, or repositories are created with restic from
  plantasjen only.
