# Verification hunt: hodd-source

Scope: the tests and checks of `crates/hodd-source` (unit tests in every module,
`tests/walk.rs`, `tests/restic_windows_node.rs` and its fixture) and the Windows CI
steps that exercise this crate's Windows behaviour (`.github/workflows/windows.yml`,
`scripts/windows-e2e.ps1`, `scripts/windows-ea.cs`, `ps/smoke-compare.ps1`,
`scripts/windows-vss.ps1`).

The short version: the pure parsers and classifiers are well tested on Linux. But the
crate's real job happens on Windows: classifying a stat into `Kind`, masking provider
state, reading SDs and EAs, opening relative to a handle, crossing mounts through a
`ShadowMap`. Almost none of that is reached by any test. The Linux tests reach the walker
by making up `Kind` values under `cfg(test)`. The Windows CI drives the walker only through
the binary, over a tree with one interesting file and no reparse points except a single
junction. The restic-compatibility claim for Windows nodes rests on a fixture we built by
hand, not on bytes stock restic wrote.

---

## 1. The walker's Windows paths are only reached through `cfg(test)`-only enum variants

**What:** `sys::Kind::{FilterFile, OpaqueDir, MountPoint}`, `Stat::blocked_mount`,
`resolve_mount`, `ShadowWalk::mount`, `WinMeta::notes` and `Notes::windows_metadata` are
all `#[cfg(any(windows, test))]`. The unit tests in `source.rs`
(`mount_points_use_the_mapping_and_keep_their_original_paths`,
`recall_vetoes_crossing_a_mount`, `unread_entries_keep_their_kind`) take a real Unix
`stat` of a plain directory or a symlink. They then overwrite `st.kind` with a hand-built
`Kind::MountPoint { .. }` / `Kind::OpaqueDir(..)` / `Kind::FilterFile(..)` and call
`visit_stat` directly.

**Claims:** that mount points use the mapping, that recall vetoes crossing, and that
unread entries keep their kind.

**Actually proves:** the `match` in `visit_stat` dispatches correctly when given those
`Kind`s. Nothing produces those `Kind`s from a real filesystem in any test. The mapping
that matters, `classify()` -> `Kind` plus the mode and size choices in
`sys/windows.rs::stat_basic`, is untested anywhere. `reparse::classify` is tested on its
own, but the glue that turns `EntryClass` into `Kind` and `ModeKind` and picks `size` is
not. A few more gaps follow from the same setup:
- `blocked_mount()` rewrites `kind`, `mode` and strips `PROVIDER_STATE` from
  `file_attributes`. The `Blocked { at_entry: true }` case only asserts
  `node_type == Dir`. On Unix `win.attrs.file_attributes` is `None`, so the attribute
  strip and the mode rewrite are never observed.
- The `filter` tag check on open (`sys/windows.rs::check_file` / `content`) is the only
  thing that gives `FilterFile` its safety. The Unix `open` ignores `_filter`, so the
  `FilterFile` test proves only that the file is opened, not that the tag is checked.
- These tests build a variant of the program that the Linux production build does not
  have: the Linux `lib` compiled for `tests/walk.rs` has no such variants. So the unit
  tests and the integration test exercise two different `Kind` enums.

**Structural fix:** replace the `cfg(any(windows, test))` variant trick with a `sys`
backend trait (stat_at, open_at, read_dir, open_dir) plus a scripted in-memory "NTFS"
backend. The scripted backend returns raw `FILE_BASIC_INFO`-style attributes, reparse tags,
reparse buffers and EA buffers. The *real* `stat_basic` / `stat_full` / `classify` /
masking code then runs on Linux, and only the thin syscall layer stays Windows-only. Today
the portable logic is trapped in `sys/windows.rs` (classify-to-Kind mapping, the
`PROVIDER_STATE` mask in `stat_full`, the `with_sd` kind list, the High/Low/None SD
fallback in `open_meta`, the `SdPolicy` one-shot report, and the EA buffer-growth loop).
None of it has a test, and all of it is logic, not syscalls.

## 2. `sys/windows.rs` (about 900 lines) has no tests; Windows CI runs almost none of this crate natively

**What:** `windows.yml` "Native workspace tests" runs `cargo test --workspace` on
Windows. For hodd-source that means: `tests/walk.rs` is `#![cfg(unix)]` and does not
build; every walker test in `source.rs` is `#[cfg(unix)]`; `alias_through_symlink_is_rejected_at_run_time`
is unix-only; `live_resolver_is_identity_off_windows` is a no-op body on Windows. What
runs natively is the pure parsers, `rejects_nonlogical_windows_roots_before_resolution`,
and the compile-time offset asserts.

**Consequence:** `ShadowSource` never walks a real NTFS tree in any Rust test. Handle-relative
`open_dir_at`/`stat_at`/`open_at` and identity verification against `FILE_ID_INFO` are
untested on Windows. So are `enumerated_recall`, `check_shadow_ancestors`, `entry_name`
(root casing), `identity_chain` / `final_path` (alias detection: junction, 8.3, mount
folder), the `LiveResolver` verbatim prefixing, and the legacy (FAT) id scheme. The only
coverage is indirect, through `hodd.exe backup` in `windows-e2e.ps1` (see 4 and 5).

**Cheap fix:** an `#[cfg(windows)]` integration test (a Windows twin of `walk.rs`). It
would build junctions, symlinks (the runner is elevated), a hard link, a read-only file, a
WOF-compressed file (`compact /c /exe:xpress4k file`, which gives a real
`IO_REPARSE_TAG_WOF` -> `FilterFile`), an 8.3 alias root (`check_aliases`), and a file with
an EA. Then walk with `LiveResolver` and assert on `Kind`s, notes and node attrs. None of
this needs VSS.

## 3. The mount-crossing walk is never run against a real shadow, though the fixture already exists

**What:** `scripts/windows-vss.ps1` builds a nested VHDX mount fixture
(`mount\v1\v2\probe.txt`) and exports `HODD_VSS_MOUNT_FIXTURE`. Only `hodd-vss`'s
`--test windows` consumes it. Nothing walks that fixture with
`ShadowSource<ShadowMap>`, and no e2e backup contains a mount folder.

**Claims to prove:** the docs in `source.rs` ("Read paths are resolved for roots and verified
mount crossings...") and in `resolve.rs` (the `at_entry` semantics).

**Actually proven:** `resolve.rs::shadow_map_block_is_at_the_edge_only` feeds a
hand-written JSON `ShadowMap`. Its shape is copied from hodd-vss's serde layout (couples
the test to the internal serialization of another crate) and asserts the `depth()` heuristic.
`mount()` / `resolve_mount` on a real map, and the "ordinary directory replaced a planned
mount" case, have only the Linux simulation. Add one test in the VSS job that walks the
VHDX fixture through a real snapshot and asserts that `v2/probe.txt` is reached with
original paths.

## 4. The Windows e2e restore comparison mostly cannot fail

**What:** the `windows-e2e.ps1` cases 'restored owner and DACL', 'restored attributes and
timestamps', 'restored SACL' and 'restored extended attribute', via `Compare-SmokeTree -Acl`.

**Claims:** stock restic restores hodd's Windows metadata.

**Actually proves much less:**
- `$source` and `$restore` are both directly under the same `$root` (`C:\hodd-e2e-<guid>`).
  Every entry except the probe has only inherited ACEs, and the same account creates both
  trees. So owner, group and the inherited DACL come out the same even if hodd stored *no*
  security descriptor at all. Only `metadata.txt`, with its one explicit ACE, can fail the
  `-Acl` check. Put the restore target somewhere with different inheritance (or
  `icacls /inheritance:r` the source root). Then the check proves SDs on directories and
  on files with inherited ACEs.
- Attributes, creation time, mtime, SACL and EA are checked on the single probe file only.
  No directory node's `file_attributes`, creation time or SD is checked after restore.
- `Compare-SmokeTree` throws on any reparse point. So the restore fixture can never
  contain one, and restorability of links/junction nodes is checked only for node shape
  (5), never by restore.

## 5. The only hodd-vs-stock-restic node comparison checks two fields of one junction

**What:** 'junction encoding agrees with stock restic' backs up the same directory with
hodd and with stock restic, then compares the `junction` node's `type` and `linktarget`.

**Gap:** this test already has both trees in hand. Comparing *every* node of both trees
would be cheap: `generic_attributes`, `mode`, `extended_attributes`, `links`, `inode`
excluded or normalised. That one diff would replace the hand-built fixture claim (6) with
a real oracle. Today nobody checks whether hodd's `windows.file_attributes` for a file
with an EA matches restic's. `handle_attributes` strips `0x40000` (FILE_ATTRIBUTE_EA), and
restic gets attributes another way. The same goes for whether junction/symlink nodes
should carry `generic_attributes` at all, and for the SD flags restic requests. Extend the
case to the main source tree (probe with EA, SACL, hidden/archive) and diff whole trees.

## 6. `restic_windows_node.rs`: "restic-format" fixture that restic never wrote; tests hodd-repo more than hodd-source

**What:** `restic_windows_nodes_round_trip` and `fixtures/restic_windows_tree.json`.

**Claims (module doc):** restic-format Windows nodes decode and re-encode byte for byte,
and "Hodd's encoder reproduces the generic attributes exactly".

**Actually proves:**
- The fixture is "hand-built" from restic's test SDs and *our reading* of `node.go`. The
  layout (field order, `content:null` for dirs, `uid`/`gid` zero present, timestamp
  format) is whatever the author typed. The `subtree` id is not a real tree id. If our
  reading of restic's encoder is wrong, the fixture is wrong the same way. That is the
  mirrored-oracle pattern.
- The `to_generic` half feeds `creation_time` and `file_attributes` from a table in the test
  that duplicates the fixture's values. The SD is base64-decoded from the fixture and
  re-encoded. So for the SD this is `encode(decode(x)) == x`, a base64 round trip, and
  for the others it is hodd's encoder against a hand-typed expected value. `winattrs.rs::encodes_like_restic`
  already covers this with the same SD constant.
- The byte-for-byte round trip is hodd-repo's `Node` serde, not hodd-source. It belongs in
  hodd-repo, and it is the only reason hodd-source has a `serde`/`base64` dev surface here.

**Fix:** regenerate the fixture from stock restic: on the Windows runner, `restic cat tree`
after a backup of a known tree, commit the bytes, and record the restic version. Better
still, do the live diff in 5 and drop the hand-built fixture. Move the Node round trip to
hodd-repo.

## 7. `walk.rs` claims more than it checks

- **`rules()` includes the `windows-system` preset, but it can never fire on Linux.** All
  its globs are `?:/...` drive-anchored (`excludes.rs` `WINDOWS_SYSTEM`) or host-path
  rooted, and `host_paths` is empty. The fixture puts `pagefile.sys` in `data/b/`, where
  it would be kept on Windows too. So `/orig/data/b/pagefile.sys` being in the expected
  list proves nothing about the preset. The preset in this test is inert decoration.
  `excludes.rs::unix_shaped_paths_for_linux_tests` asserts exactly that inertness.
- **"replaced_mount" in `walk_order_excludes_and_replaced_mount`, and the "blocked" parts of
  `archive_records_original_paths`.** `PrefixResolver::block("/orig/data/blocked")` on an
  ordinary directory cannot have any effect, because the walker consults the resolver only
  for roots and `Kind::MountPoint`. The `PrefixResolver::block` doc says so. The test
  proves "the resolver is not consulted for directories", not anything about a mount
  folder replaced before the snapshot. That behaviour depends on the Windows stat seeing a
  plain directory where the map planned a mount edge, which needs a real shadow (3).
- **`archive_records_original_paths` atime assertions.** The test sets the access times
  of `data`, `data/a` and `data/a/1.txt` to the epoch ("The first backup can advance these
  old access times"), then asserts `atime == mtime`. `source.rs::node` unconditionally
  writes `atime: mtime`, so the assertion passes whatever the filesystem atime is. The
  `set_times` setup buys nothing. The assertion just restates the production line; keep
  the assertion if wanted, but drop the setup and the misleading comment.
- **The `\\?\GLOBALROOT` directory** is a literal filename on Unix. It looks like a shadow
  path but exercises no VSS or prefix handling.
- **Readback is by hodd-repo itself.** `archive_records_original_paths` writes with
  hodd-repo and reads back with hodd-repo (`node_from_snapshot_and_path`). It proves
  path placement and parent reuse within our own reader. It is also a hodd-repo archiver
  integration test sitting in hodd-source, and it costs a repo init plus two archive runs
  for what is mainly a check that `entry.path` starts with `/orig`. The first loop over
  `src.entries()` already shows that, for free.

## 8. The Linux interop test does not exercise the node kinds this crate emits

**What:** `crates/hodd/tests/rest_server.rs::restic_reads_what_hodd_wrote`, the invariant
that "the interop test proves stock restic can restore what hodd writes". It is outside
scope, but it is the restorability proof for this crate's output on Linux.

**Its tree:** one small file, one 3 MiB file, one subdirectory. No symlink (`Kind::Symlink`
-> `NodeType::from_link`), no empty file, no empty directory, no fifo/socket/device
(`Kind::Special`), no non-UTF-8 or odd-character name, no hard link, no excluded entries,
no file root (`OpenFrom::Path`). It restores, but compares contents only: no mode, mtime,
uid/gid or symlink target. So everything `sys/unix.rs::lstat` produces except plain
file/dir is never read by stock restic. The `walk.rs` fixture has most of these shapes
already (symlink, odd name, empty dir). Point the interop test at an equivalent tree and
compare `restic ls --json` metadata, not only bytes.

## 9. Parser tests share their buffer builders with the code's own reading of the layout

- `reparse.rs::tests::buf` and the link builder in `le_cursor.rs` lay names out back to
  back: print name immediately after substitute name, no NUL terminators, offsets equal to
  the running length. Real `FSCTL_GET_REPARSE_POINT` output from `mklink /J` and
  `CreateSymbolicLink` has NUL-terminated names, and print name is often *before*
  substitute name. A parser in `hodd_vss::path::parse_reparse_link` that ignored the
  offset fields and assumed back-to-back layout would pass every test here. Add at least
  one captured real buffer (junction, absolute symlink, relative symlink, volume mount
  point) as bytes. The Windows job could dump them once.
- `dirinfo.rs::tests::entry` and `winattrs.rs::tests::ea_record` have the same issue, to a
  lesser degree. The dirinfo offsets are pinned by the compile-time `offset_of!` asserts in
  `sys/windows.rs`, which is good. The EA chain has only the single-EA `windows-ea.cs` probe
  as a real-world check, and that probe never produces a multi-record padded chain or a
  buffer over 1024 bytes. So `extended_attributes`'s growth loop and multi-record parsing
  never see real kernel output. `windows-ea.cs::Set` could write two EAs, one with a value
  over 1 KiB.
- `le_cursor.rs::record_bounds_hold_across_payload_lengths` sits in `le_cursor` but tests
  `dirinfo`, `reparse` (that is, `hodd_vss::path::parse_reparse_link`, another crate) and
  `winattrs`. It reaches into `dirinfo::tests::parse_names` through a `pub(crate) mod
  tests`. This couples test modules to each other. A failure here points at the wrong
  module. Move each part to the module it tests, or make it a property test per parser.

## 10. `globset_compatibility` is a frozen snapshot of a dependency that is gone

**What:** `excludes.rs::glob_compatibility::globset_compatibility`, with about 120 patterns
by 89 paths "Captured from globset 0.4.22 after hodd's pattern and path normalization".

**Claims:** compatibility with globset.

**Actually proves:** hodd's matcher still gives the answers it gave when the table was
captured. The table is a golden file with no live oracle. Nothing re-derives it, and
nobody would notice if a row had been recaptured from hodd itself rather than globset. It
also pins *intended* Windows semantics as "compatible" where they may be wrong for NTFS.
For example `"\u{e9}"` does not match `"\u{c9}"` (non-ASCII case folding is absent because
`match_key` folds ASCII only), but NTFS treats `e9`/`c9` names as equal. So an exclude
written `Résumé` misses `RÉSUMÉ`. Whether that is acceptable is a product decision. Today
the test makes it look like a compatibility requirement. Either keep globset as a
dev-dependency and assert against it live (a real oracle, proptest-friendly), or rename the
test to say it is a regression snapshot, and add explicit NTFS-semantics cases where we
deliberately diverge.

Related: `matching_and_is_excluded_share_the_key_for_presets` derives its sample path from
each pattern by string substitution (`**` -> `sample`, `*` -> `candidate`). It is
self-fulfilling for the "pattern matches" half. Its real value, which is real, is the
agreement between `matching` and `is_excluded` (the last-byte index). The name says that
part; the per-preset "missed" messages suggest more.

## 11. Smaller items

- `resolve.rs::live_resolver_is_identity_off_windows` passes on Windows with an empty body.
  The Windows `verbatim` path (`\\?\` prefixing via `hodd_vss::path::verbatim_disk_path`) has
  no native test. Make it `#[cfg(not(windows))]` and add a `#[cfg(windows)]` twin that
  asserts the prefix.
- `roots.rs::windows_roots_parse_and_sort` runs on Linux, where `PathBuf` ordering of
  `C:\` vs `D:\Shares\Timpex` is plain byte order of single-component names. On Windows,
  `Path` ordering compares components with a `Prefix`. The walker contract ("siblings in
  `Path` order", roots sorted) is therefore asserted for the wrong platform's `Path`. The
  e2e has a single root, so multi-root ordering on Windows is unproven.
- `roots.rs::overlaps_rejected` asserts that `D:\a` and `D:\A` are accepted as distinct
  ("case-sensitive dirs stay distinct"). On default NTFS they are the same directory. The
  defence is `canonical_roots` + `check_aliases` at run time, which only runs on Windows
  and has no Windows test (2). The comment reads as if the case were handled at parse time.
- `fntb.rs::multibyte_ending_does_not_panic` discards the result of `g("C:\\é")`. It proves
  only "no panic", which is all its name claims. Fine, but it could also assert the glob.
- `PrefixResolver` is a public, test-only resolver in the production API
  (`hodd_source::PrefixResolver`). Its `block` semantics (subtree prefix, `at_entry` by
  equality) are its own re-implementation of what `ShadowMap` does. The case-insensitive,
  depth-based `at_entry` in `impl Resolver for ShadowMap` is not mirrored. Tests built on
  `PrefixResolver` (all of `walk.rs`) therefore cannot catch a `ShadowMap` `at_entry`
  bug. Move it behind a `test-support` feature or into the test crate, and prefer driving
  `walk.rs` with a real `ShadowMap` built through hodd-vss's constructors (not JSON).
- `source.rs` tests and `walk.rs` each define an identical `ok()` helper. This is minor
  duplication that comes from the cfg split. The test-support module suggested in 1 would
  remove it.
- No test is timing- or order-coupled. Every filesystem test uses its own
  `hodd_test_fixture::TestDir`. `path_opened_directories_keep_their_identity` asserts its
  own precondition (new inode differs), which is good practice.
- Lateral, not test-related: in `sys/windows.rs::stat_full`, `file_attributes` for a plain
  `Kind::File`/`Kind::Dir` keeps `FILE_ATTRIBUTE_REPARSE_POINT`-free attrs as read, and a
  `Kind::Symlink`/`MountPoint` node keeps `REPARSE_POINT` in its recorded attributes. That
  matches restic only if restic does the same. Restic's restore calls `SetFileAttributes`
  with the mask on the restored link. Unverified either way; the whole-tree diff in 5 would
  settle it.

## Document disagreements

- `winattrs.rs` module doc: "Everything here is portable and tested on Linux". True for the
  encoder and the EA parser. But the module doc of `tests/restic_windows_node.rs` then
  claims restic equivalence, which is only true against our own hand-built fixture (6). I
  think the doc is wrong, not the code: reword it to "checked against a fixture
  transcribed from restic's sources" until the fixture is captured from restic itself.
- `reparse.rs` module doc: "Pure code, tested on Linux". True, but the link parser it
  relies on lives in hodd-vss, and its tests here use idealised buffers (9).
- `source.rs` module doc describes handle-relative traversal, verified mount crossings and
  a replaced mount folder read from its parent volume. All of that is Windows behaviour
  whose only evidence is the Linux simulation (1, 3, 7). The code is probably right; the
  tests do not show it.
