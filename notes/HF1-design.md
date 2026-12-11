# HF1 design: own the rustic code

Settled with codex (spar session `01a26513-7caf-7550-b019-5b1be94fac00`). Links 1 and 2
are implemented; link 3 builds against this document.

## Rulings

1. **One crate, `crates/hodd-repo` (lib `hodd_repo`).** rustic_core 0.14.0 (with the
   `generic_attributes` change) plus only `rustic_backend` 0.8.0's `choose.rs`,
   `local.rs`, `util.rs` under `src/backends/`. Rejected: two crates mirroring upstream
   (the backend crate would be one file with one consumer; upstream split it for
   optional opendal/rclone, which we drop); keeping the name `rustic_core` as a path
   crate (it is ours now, and the name collides with crates.io); a from-scratch rewrite
   (restic-format correctness lives in this code, and HF2 needs recognisable provenance).
2. **Provenance baseline first, prune second.** Link 1 is a rename-only import so the
   diff against the patched upstream tree is reviewable; link 2 is the prune, so its
   commit shows exactly what was dropped.
3. Upstream's lint set stays in the crate manifest. Upstream licence files stay in the
   crate dir; `README.md` there records the commit (`bf1de630...`, both crates) and every
   change.
4. Log targets become `hodd_repo::...`; `crates/hodd/src/logging.rs` floors the prefix
   `hodd_repo` at warn.
5. Repositories stay restorable by stock restic; both ignored `rest_server` tests are the
   gate for each link.

## Links

### Link 1 (landed, this commit): cutover. Size: large but mechanical.

Crate created by copy; feature-gated rclone/REST/OpenDAL arms stripped from `choose.rs`
and `util.rs` tests; doctest and `id.rs` doctests renamed; insta snapshots renamed
`rustic_core__*` -> `hodd_repo__*` with `source:` fixed; `nix` moved to
`cfg(not(windows))`; newer-clippy findings fixed or locally allowed (`local_destination`
`#[allow(deprecated)]`, `ignore::mapper` Windows impl allows: both modules go in link 2).
`clap`/`merge`/`cli` features and their `cfg_attr` code still carried (optional
`clap`/`conflate` deps). All hodd imports switched; `[patch.crates-io]`, the patch file
and AGENTS.md recreate steps removed; design §1/§3/§7/§9/§11/§13, design-vss, todo
updated; `hodd-repo` added to the `windows-msvc` sweep.

### Link 2: prune. Size: large (several thousand lines removed, `Repository` edited).

Remove, with the `Repository` methods, re-exports, option fields and deps that reach
only them:
- `commands/{cat,check,copy,dump,forget,merge,prune,repoinfo,restore,rewrite}.rs`,
  `commands/repair/*`, and `commands::backup::backup` (keep `archive`,
  `BackupOptions`, `ParentOptions`; drop the `LocalSource` option fields).
- `vfs.rs` + `vfs/`, `backend/local_destination.rs` (M6 will write its own restore on
  this crate), `backend/{stdin,childstdout,ignore,ignore/*}.rs` (`LocalSource`),
  `blob/tree/{rewrite,modify,excludes}.rs` if nothing retained reaches them.
- Hot/cold: `backend/hotcold.rs`, the `open_only_cold` branch and the hot backend in
  `RepositoryBackends`. **Keep** the config `is_hot` field and the rejection of a
  hot-only repository on open, so such a repo still fails instead of opening as plain.
- Warm-up: `backend/warm_up.rs`, `repository/warm_up.rs`, the warm-up methods on
  `ReadBackend`/`WriteBackend`, their forwarding impls, and hodd's REST impl of them.
- `repository/command_input.rs`: keep only what `LocalBackend` uses for
  `post-create-command`/`post-delete-command` (hodd forwards `[repository].options`)
  and the existing hook test in `backends/local.rs`; drop `CredentialOptions` command
  readers and stdin handling.
- `backends/choose.rs` and `util.rs`: replace with path handling at hodd's boundary
  (`crates/hodd/src/repo.rs` `backends` and `probe` must agree): bare path and `local:`
  path -> `LocalBackend::new`. Decide and test: Windows `C:\repo`, `C:/repo` (the old
  parser rejected it), UNC, unsupported schemes (`s3:...` must be an error, not a
  directory named `s3:`), and a Unix path containing a colon.
- Features `clap`/`merge`/`cli`, every `cfg_attr(feature = ...)`, and the `clap`/`conflate`
  deps. `nix`/`xattr` and any other dep left without a user (the lint sweep reports
  unused deps).
- `program_version` in new snapshots: hodd's name and version, not rustic's.
  `error.rs` `DEFAULT_ISSUE_URL` and "`rustic_core` experienced an error" text: no
  upstream reporting destination.
- `jiff` re-export: hodd may keep using it or depend on `jiff` directly; pick one.
- Keep: archive path (archiver, `dry_run` backend, parent lookup, tree traversal),
  `node_from_snapshot_and_path` (worker's post-backup audit), both chunkers (config may
  select either), `Node` wire fields incl. `extended_attributes` and
  `generic_attributes` with its `Eq`/`Ord` and `serde_json/raw_value`, cache,
  decrypt/packer/index, key/config/init.
- Update `crates/hodd-repo/README.md` "Changes from upstream" with what went.

#### Link 2 implementation

The prune removed the listed commands and backends, their repository entry points and
options, and code that only served those paths, including pack copying and repair-only
pack header reads. Archive tree traversal and the worker's snapshot path audit remain.
The local backend still runs its hooks with shell-word parsing. A regression test opens
an encrypted hot-only config and checks that it is rejected. The upstream licenses and
lint set remain, and the crate README records the changes.

- Local path policy lives in hodd and is shared by backend construction and probing.
  Accept bare or `local:` paths, including absolute drive paths with either slash
  and UNC paths. Reject a colon before the first separator as an unsupported scheme
  unless it denotes an absolute drive path or follows an explicit `local:` prefix.
  This prevents routing `s3:bucket` to a local directory. On Unix, `/srv/repo:daily`,
  `./repo:daily`, and `local:repo:daily` work, while bare `repo:daily` is ambiguous
  and requires a path marker. Use `local:` to spell a drive-relative Windows path
  explicitly. Parser tests cover these forms on the host.
- Keep the `jiff` re-export because hodd already uses it. The worker sets the snapshot
  producer from its own package version, so it remains correct if the binary and library
  versions diverge. The library defaults the producer field to empty. The interop test
  checks the raw snapshot value through stock restic. It restores the whole backed-up
  data root directly and compares both files byte-for-byte. This avoids restoring
  synthetic ancestors above the data root, whose absent ownership fields caused
  stock restic's `lchown` to fail in the Linux user namespace. Use a writable
  `RESTIC_CACHE_DIR` when the default cache is read-only.
- `INSTA_UPDATE=no brokkr check` passed, and both ignored interop tests passed
  with restic 0.20.0 and rest-server 0.15.0.
  The Windows sweep cross-checks code on Linux; the Windows-only snapshot still
  needs a Windows run.
- No implementation work or open decisions carry over. Link 3 remains the small
  independent verification and closeout described below.

### Link 3: green agent. Size: small.

Fresh verification of the exact tree: `brokkr check`, the interop gate, `Cargo.lock` has
no `rustic_core`/`rustic_backend`, insta runs with updates disabled (a missed snapshot
rename fails), the Windows-only `tree_iter#windows` snapshot noted as unproven until a
Windows run. Then close HF1 in `notes/hardfork.md` and delete this document.
