# Verification

From the verification hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline,
repo-verify, source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter
each, asking what makes each scope's tests and checks misleading, entangled, or more expensive
than they need to be. Hunt reports are work documents: an entry may be wrong, and the work pass
judges before acting. The raw reports are in git history as
`notes/hunt-verification-<scope>.md`, removed in the commit that filed this. Findings that
describe the same mechanism as an entry in `bugs-defect.md`, `design.md`, `bugs.md`,
`hygiene.md`, `hygiene-policy.md` or `hygiene-values.md` are recorded there as addenda.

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

## VER-001 - The Windows workflow runs only on manual dispatch, so it gates nothing

`.github/workflows/windows.yml` has only a `workflow_dispatch` trigger; no push or PR runs it.
It is the only runtime proof of every `#[cfg(windows)]` path: job objects with kill-on-close,
the console control handler, the Windows hook environment allowlist, hook command-line quoting,
DPAPI, Task Scheduler, the event log, the Windows run lock, and all of hodd-vss's `src/win/`.
Every "proven on Windows" claim (the README's "Testing on Windows" section, the "Proven there"
list in `notes/todo.md`) dates from the last time someone dispatched it by hand, carries no
commit, and goes stale on the next commit that touches `cfg(windows)` code. There is no badge,
schedule or gate recording when it last ran. The AGENTS.md invariant says Windows code is
unproven until run on a Windows box; a regression in `src/win/` goes unseen until someone
remembers to dispatch. The vss hunter calls this the largest gap in its scope; the
binary-control hunter puts it first by false confidence. The windows-scripts hunter finds the
README section accurate and the todo claim acceptable for a notes file.

Proposed: run the workflow on push to `main` or nightly, or at least on pushes touching
`crates/hodd-vss`, `crates/hodd/src/vss.rs`, `crates/hodd-source`, `crates/*/src/**/win*`,
`ps/`, `hooks/` or `scripts/windows-*`; treat the recorded run as part of the definition of done
for any `cfg(windows)` change. (vss, binary-control, windows-scripts)

## VER-002 - No CI runs the Linux interop test

AGENTS.md says that on Linux x86_64 the interop test proves restorability against the binaries
in `interop-bin/`. The only workflow is the dispatch-only Windows one, and
`crates/hodd/tests/rest_server.rs` is `cfg(all(target_os = "linux", target_arch = "x86_64"))`,
so the Windows job's `cargo test --workspace` compiles it out. The invariant is checked only
when a developer runs `brokkr check` on a host with `interop-bin/` filled; nothing enforces it on
a commit. The Windows e2e runs stock restic `check --read-data` and `restore`, but only on
manual dispatch. Doc and setup agree with each other, but "proves" overstates a check that runs
only when someone remembers; the hunter thinks the document is the wrong side until the test
grows (see the interop entries below). Proposed: a Linux workflow that fetches the pinned
binaries and runs `rest_server.rs`, or reword the invariant as a local check.
(binary-reporting)

## VER-003 - The Windows native test step exercises almost no Windows-only code

The workflow's "Native workspace tests" step (`cargo test --workspace --all-features`) on
`windows-2022`:

- hodd-vss: there is not one `#[test]` under `src/win/` or in `path::win_path`, and every test in
  `tests/windows.rs` is `#[ignore]`. The step reruns the portable tests (plan, writer, retry,
  path, types, error, hodd's `vss.rs` tests, `bindings_are_current`) and so adds only "the
  portable tests also pass on MSVC" plus the drift test under CRLF. On Linux, `src/win/`,
  `path::win_path`, `hodd::vss::win` and all of `tests/windows.rs` are only clippy-checked. The
  only real VSS runs are the four or five ignored tests driven by `windows-vss.ps1` plus the
  single-volume, no-mount, `lenient` hodd backups in `windows-e2e.ps1`.
- hodd: every hook unit test is `#[cfg(all(test, unix))]`, including
  `windows_hook_environment_keeps_runtime_requirements_only`; the commands tests are
  `#[cfg(all(test, unix))]`; `e2e.rs` is `#![cfg(unix)]`. What runs on Windows for the hodd
  crate is config parsing, protocol serde, the pure `settle` and `release_action` rules,
  `lock.rs`, and the plain-format password tests. `platform.rs` (about 2100 lines, mostly
  `cfg(windows)` process, job, console and registry code) has no unit tests at all.

Proposed: move the pure `windows_hook_environment_*` assertion out from under `cfg(unix)` so it
runs where it matters; pull pure logic out of `cfg(windows)` modules so Linux covers it (see the
`hodd::vss::win` entry below). (vss, binary-control)

## VER-004 - Windows native tests exclude every hodd end-to-end Rust test

`crates/hodd/tests/e2e.rs` is `#![cfg(unix)]` and `rest_server.rs` is Linux x86_64 only, so on
Windows only hodd's unit tests run. Never run on Windows: `vss_modes_and_release`,
`vss_release_is_bounded`, `hook_abort_and_partial`, `unreadable_file_is_partial`,
`missing_artifact_survives_file_error_cap`, `repository_failure_keeps_run_history_in_status`,
`task_time_limit_refuses_an_outgrown_registration`, `root_alias_is_rejected_at_run_time` and
the rest. The PowerShell e2e covers a happy path plus lifecycle; it does not cover partial
quality on Windows (an unreadable file, an ACL read failure), hook abort, a lost snapshot reply,
or a repository failure. Many of these tests drive the binary through `std::process::Command`
and have nothing inherently Unix about them; the file-level `cfg(unix)` probably exists for a
few Unix-only helpers (chmod for unreadable files, signals). Proposed: split those helpers out
and let the rest run on the Windows runner, which is cheaper and stronger than porting them to
PowerShell. (windows-scripts)

## VER-005 - The interop test's input barely exercises the pipeline or the pack format

`restic_reads_what_hodd_wrote` (`crates/hodd/tests/rest_server.rs`) is the only Linux check of
the restorability invariant. Its input is `a.txt` (5 bytes, later 6) and `sub/b.bin`, 3 MiB of
the constant byte `0x07`. A constant non-zero byte gives a constant Rabin hash, so the chunker
finds no boundary before the 8 MiB maximum and `b.bin` is one chunk (or identical chunks that
dedup to one blob); it compresses to a few hundred bytes. Each run writes roughly two data
blobs, a couple of tree blobs, one small data pack, one tree pack and one index file, all
compressed.

Stock restic therefore never reads: a file split into several chunks (content-list ordering,
the Rabin boundaries hodd emits); a data pack filled to its target and cut (`PackSizer`, a
many-blob pack header with varied sizes); more than one data pack; an uncompressed blob (header
types 0 and 1; `pack_header_entries_match_restic_layout` covers the encoding of one entry, not
a whole header with its length trailer, encryption and position); a blob crossing the
compression-not-worth-it threshold; blobs deduplicated across files; the zero-chunk shortcut in
`file_archiver.rs`; more than one index file (the `Indexer` `MAX_COUNT`/`MAX_AGE` split); index
files listing duplicate copies of a tree (the repair path in `tree_archiver.rs`); a tree large
enough to split or matter. Node shapes are equally thin: no empty file, empty directory,
symlink (`Kind::Symlink` to `NodeType::from_link`), fifo, socket or device (`Kind::Special`),
non-UTF-8 or odd-character name, hard link, deep tree, sparse or zero-length data, excluded
entry, or file root (`OpenFrom::Path`). Everything `sys/unix.rs::lstat` produces except plain
file and directory is never read by stock restic. These are the shapes where restic's decoder
is strict (node `type` values, link targets, `content: null` against `[]` for empty files).

`check --read-data` is the right oracle and the strongest part of the test; it is fed nothing
interesting. Proposed: back up tens of MiB of deterministic pseudo-random data across many
files, some duplicated, one with a long zero run, one incompressible, at least one over 8 MiB,
plus the edge entries above (the `walk.rs` fixture already has symlink, odd name and empty
dir; the `backup-v1.py` small and large-mixed recipes are another source), with a small
`set_datapack_size` so several packs and index files appear; compare the restored tree byte for
byte. The cost is seconds. The storage hunter's structural summary: one cheap,
platform-independent, binary-free layer of restic-produced fixtures that hodd must read, and one
restic-run layer that reads what hodd wrote with realistic data, over both rest-server and a
local directory; today the middle is thick with self-round-trips and the only restic oracle is
fed two blobs. The repo-verify hunter would fold the interop test into a merged verifier that
ends every case with stock `restic check --read-data` and `restore` (the verifier-divergence
entry in `bugs-defect.md`). (repo-storage, repo-pipeline, repo-verify, source,
binary-reporting)

## VER-006 - The interop restore compares file bytes only, not metadata

README: on Linux hodd "records mode, owner and times". The interop test checks the contents of
`a.txt` and `sub/b.bin` only; nodes are checked only for the absence of `generic_attributes`.
Nothing compares restored mode, mtime, uid/gid or symlink target, or the node's
uid/gid/mode/mtime against the source or against what stock `restic backup` records for the
same tree. A regression that wrote mode 0 or mtime epoch would pass `check --read-data` and
this test. The Windows e2e has a stock-restic comparison for junction nodes; Linux needs the
same for plain files and directories. Proposed: compare `restic ls --json` metadata after
restore, and back up the fixture with both hodd and stock restic and diff the `cat tree` nodes
field by field, allowing only the documented differences. (repo-pipeline, repo-verify, source,
binary-reporting)

## VER-007 - The interop restore skips the snapshot root on Linux

The test restores `"{id}:{data}"`, the backed-up directory, with the comment that synthetic
path ancestors have no ownership metadata and restic's lchown can fail in a user namespace. So
on Linux the synthetic ancestor trees hodd invents are only parsed (`restic ls`,
`check --read-data`), never restored, and `restic restore <id>`, which is how an operator
restores (README "With stock restic"), is never run on Linux. `windows-e2e.ps1` does restore the
whole snapshot id, so the path is covered on Windows CI. The storage hunter reads it as the
Linux test's invariant wording overstating what it runs: either restore the whole snapshot
with tolerance for ownership failures (or assert only content and accept lchown warnings), or
narrow the AGENTS.md sentence. The reporting hunter reads the comment as a real restorability
hazard the test walks around rather than records: an operator restoring a Linux snapshot as
non-root may hit exactly that lchown failure, which contradicts the README's "with stock
restic, from any machine"; it leans towards the code being wrong, with synthetic ancestors
carrying metadata a non-root restore tolerates, as stock restic's do. (repo-storage,
binary-reporting)

## VER-008 - Local-backend repositories are never shown to stock restic

`LocalBackend` is a production path (`repo.rs` accepts local paths and `local:`;
`local_backend`) and owns its own layout code in `backend/layout.rs`: type directories,
two-hex shards, `RENAME_NOREPLACE` or hard-link publication, temp names, file modes. The only
places that run stock restic (`rest_server.rs`, and `windows-e2e.ps1` on CI) go through
rest-server. `layout.rs`'s tests check the listing against the same layout code that wrote it,
so a layout mistake (a wrong shard for `data/`, a type directory name, temp files left where
restic lists) is mirrored on both sides and invisible. Every `e2e.rs` test writes a local
repository (tags, parent selection, reconciliation, partial runs) and none runs `restic check`
or `restore` on it, so the suite proves self-consistency, not interop; the `e2e.rs` header
says it covers status and journal reconciliation, and readers should not take it as interop
evidence. Proposed: run `restic check --read-data` and `restic restore` against a local
repository hodd wrote, in the interop file (a few lines, no server), and add a `restic check
--read-data` step to the e2e `Env` teardown; if local repositories are only a test convenience,
README and `repo.rs` should say so. (repo-storage, binary-reporting)

## VER-009 - Interop coverage silently disappears off Linux x86_64

`rest_server.rs` is `#![cfg(all(target_os = "linux", target_arch = "x86_64"))]`, and
`scripts/fetch-interop-bins.sh` downloads only `linux_amd64` assets. On an aarch64 Linux host or
macOS, `brokkr check` goes green with zero interop tests compiled and nothing says the invariant
went unproven. AGENTS.md is honest ("On Linux x86_64"), but a compile-time `cfg` turns "not
proven" into "pass". Proposed: a test that compiles everywhere and fails or prints a loud skip
off x86_64, or fetch the matching arch asset. (repo-verify)

## VER-010 - The interop binaries are checked against a same-origin checksum

`fetch-interop-bins.sh` downloads `SHA256SUMS` from the same GitHub release as the asset, on
every run, and `windows-e2e.ps1`'s `Get-ReleaseTool` does the same with `Invoke-WebRequest`.
That catches a truncated or corrupt download, not a substituted release: a replaced asset with a
matching SUMS file passes, so the binaries the invariant rests on are not pinned. Proposed: pin
the expected digests in `scripts/interop-versions.env`, making the version file the real pin
(two lines). (repo-verify, windows-scripts)

## VER-011 - Windows trees are restored by stock restic only for a tiny tree, or not at all

The repo-pipeline hunter: the interop test is Linux-only and asserts `generic_attributes` are
absent. The production artifact, a Windows tree with ACLs in generic attributes, xattrs, and
drive-letter roots synthesised as `C`/`D` directories with mode `0o755` (see
`archiver/snapshots/tree-windows.txt`), is never parsed or restored by restic in CI; the
workflow runs `cargo test` and the VSS scripts but not `ps/server-smoke.ps1`'s Restore step,
which is the only place the README says a Windows restore happens, run by hand on a real
server. The AGENTS.md wording is accurate, but the README's "Every repository hodd writes must
stay restorable" is untested for the repositories that matter; until a CI step closes it, the
doc should say the Windows tree shape is proven only by the manual smoke run.
`test_tree_iter_windows` (`archiver/tree.rs`) is `#[cfg(windows)]`, so it runs only in the
manual workflow; the Linux lint sweep compiles it but never runs it.

The windows-scripts hunter (and the storage and source hunters) read `windows-e2e.ps1` as
running stock restic `check --read-data` and `restore` on Windows CI, so the disagreement is
over whether the e2e restore counts. On that reading, Windows restorability is proven for one
tiny tree: three files of a few bytes, ASCII names, one directory name with a space. No
Windows-specific encoding path is exercised: multi-blob files (the chunker on a Windows-read
stream), non-ASCII or non-BMP names, names that are not valid UTF-16 (unpaired surrogates, for
which restic has a specific encoding), paths over 260 characters, hard links, sparse files,
alternate data streams (whatever hodd's policy is), or a junction inside the tree being restored
(the junction case compares nodes but never restores them). The Linux interop test cannot
cover any of these since the code is `cfg(windows)`.

Proposed: grow the e2e source tree with a few MiB of random data, Unicode names including an
unpaired surrogate (created with `CreateFileW`) and a long path; or a Windows CI step backing up
a directory with a non-default ACL and an ADS or xattr, then `restic.exe restore`, `ls --json`
and `cat tree`. (repo-pipeline, windows-scripts)

## VER-012 - The Windows rest-server runs without --append-only

The Windows e2e starts rest-server with `--no-auth` and without `--append-only`, while
`crates/hodd/tests/rest_server.rs` uses `--append-only`. If production runs append-only (the
hodd-repo README implies that is the protection model), the Windows run never proves that the
Windows build's write pattern is accepted by an append-only server. (windows-scripts)

## VER-013 - Incremental checks pass with parent matching broken

- `e2e.rs::full_cycle` asserts `s2["summary"]["files_new"] == 0` for the second run. With parent
  matching completely broken, every file is still present in the parent tree, so it counts as
  changed, not new, and `files_new` stays 0: the assertion cannot fail on the regression it
  appears to guard. Assert `files_unmodified` equals the file count and `files_changed == 0`
  (or `data_added == 0`).
- `rest_server.rs` asserts "second run is incremental" only as `status["parent_id"].is_string()`,
  proving a parent was named, not that any node was reused.
- The one check that proves reuse is hodd-verify's `incremental` case
  (`verify/fixture.rs::check_incremental`: exact set of opened files, `files_changed`,
  `files_unmodified`), which does not run in `brokkr check`.
- `archiver/parent.rs` tests cover only inode, ctime and device id comparison. The comparisons
  that decide reuse on Windows (mtime, size, and whatever hodd-source fills into inode,
  device id and ctime there) have no unit test, and the Windows values are untested anywhere
  automated.

(repo-pipeline)

## VER-014 - The verifier models every file as one chunk

`check_tree` `ensure!`s every fixture file is smaller than `chunk_min_size()` and models each
file as exactly one blob (`node.content = Some(vec![hash])`); the `small-v1` fixture has 16 KiB
files. The chunker, the multi-chunk content list, partial-chunk handling and the zero shortcut
are outside its reach, though they carry the most risk to restorability. The `large-mixed-v1`
recipe exists, but only the backup bench uses it, and the bench checks nothing about content.
(repo-pipeline, repo-verify)

## VER-015 - The verifier sorts expected nodes differently from production

`check_tree` sorts by `node.name().into_owned()`; production sorts by decoded name bytes
(`sort_tree_nodes`, tested by `tree_order_uses_decoded_name_bytes`). With the ASCII fixture they
agree; any fixture with escaped or non-UTF-8 names would make the verifier wrong, not the code.
(repo-pipeline)

## VER-016 - Weak or host-coupled verifier cases

- slow-writer: `check_gates` only asserts the first data write happened before the walk
  finished, which with 128 files of 16 KiB and 32 KiB packs is true whatever the 100 ms sleep in
  `Store::data_write` does. The only real assertion is `check_order`, and the tree assembler
  consumes an ordered map, so that order holds by construction. The case proves little beyond
  same-input.
- slow-head: errors out (`ensure!(Parallelism::get().file_readers > 1)`) instead of skipping on
  a host with fewer than two cores, so on a small VM it fails `verify all` for a reason
  unrelated to the code; its availability depends on the host.
- fatal-source-error: the fault is a source entry with an empty path, which the real hodd-source
  never produces. It proves the archiver's "no parent directory" branch and Cancel's first-cause
  rule, not a realistic fatal source error.
- same-input: tree ids are content hashes of serialized trees, equal across pack sizes and
  compression settings by construction, so the case catches only non-deterministic serialization
  or ordering; worth catching, but less than the README's "parity" framing suggests.
- Gate timeouts: `GATE_TIMEOUT` (5 s) inside the gates and the 60 s watchdog in `supervise` are
  timing-coupled; under a loaded host, slow-head or pack-write-failure can report "second reader
  did not finish" or "full pack did not reach the writer". These are false failures, not false
  passes.

(repo-verify, repo-pipeline)

## VER-017 - The pipeline bench never compares source work with the plan

In non-cancel scenarios of `bench/pipeline.rs::run_pipeline`, `source_work()` is reported but
never compared with `planned_files` and `planned_bytes`, so a pipeline that silently dropped
files would just look faster. The backup bench makes this check in `backup-v1.py summarize`;
the pipeline bench should do the same. (repo-verify)

## VER-018 - Bench contract tests echo their stubs

`benches/tests/bench-contracts.lua` are honest contract tests of argv and ordering with stubbed
children, but the record checks (`archive_seconds == 0.25`, `worker_peak_rss_bytes == 8192`)
only echo the stub. The real correctness gates live in `backup-v1.py summarize` and in
`run_pipeline`, which the contracts never exercise. The positional checks
(`origins[7] == "input"`, `argv[3] == "8"`) are tied to argument order, so a reordering breaks
them with no behaviour change. (repo-verify)

## VER-019 - Snapshot fixtures pin implementation output, not correctness

- `chunker/rabin.rs::chunk_random` compares against `snapshots/rabin-chunks.txt`. The hodd-repo
  README says the chunker tests moved to a deterministic in-tree generator and that the snapshot
  tests pin the boundaries. Changing the generator means the fixture was regenerated by the code
  under test, so it proves "unchanged since regeneration", not "the same boundaries as
  `rustic_cdc` or restic"; the README's "the arithmetic is unchanged" is asserted, not
  demonstrated. restic's own chunker vectors (the `chunks1`/`chunks2` tables in restic's chunker
  package, polynomial `0x3DA3358B4DC173`, with its seeded input) could be ported once and would
  pin real compatibility. Boundary equality is not needed for restorability, but it is what the
  README implies and it decides dedup against restic-written data.
- `chunker/fixed_size.rs::chunk_random` and its two `chunk-size*.txt` fixtures: fixed-size
  chunking is checkable by construction (every chunk is `size` except the last, concatenation
  equals input) without any fixture.
- `archiver/tree.rs` fixtures (`tree-*.txt`) compare `format!("{:#?}")` of
  `Vec<TreeType<..Node..>>`. Every `Node`/`Metadata` field change rewrites all seven files and
  the diff is dominated by `None`s. The test is about NewTree/EndTree sequencing and synthesised
  ancestor names; asserting a compact `(kind, path, name)` list in code proves the same and fails
  only when sequencing changes.

(repo-pipeline)

## VER-020 - Pipeline tests: loose bounds, needless cost and sleeps

- `assert_backup_stops`'s `pulled < files / 2` bound is loose: with 1 MiB packs of 16 KiB files
  the first pack fills after about 64 files, and the test allows up to 2047 reads, so a
  regression letting the walk run 30 times further after a failure passes. Tighten to a bound
  derived from the window sizes.
- `a_failed_pack_write_stops_the_backup` generates 4096 x 16 KiB = 64 MiB byte by byte with
  xorshift in the debug profile (`brokkr.toml` `[test] debug = true`), then zstd-compresses what
  gets through. The property needs only enough distinct data to fill one pack; a 64 KiB pack
  limit and 64 files prove the same. `chunker/rabin.rs::chunk_random` hashes and chunks 32 MiB in
  debug for a fixture comparison; a small `RabinParams` (as
  `min_size_below_the_read_buffer_keeps_chunks_within_max_size` already uses) gives several
  chunks in KiB.
- Sleeps in `packer.rs`: `a_blob_sent_again_while_its_pack_is_being_written_is_not_stored_again`
  (1 s write delay), `dropping_a_packer_finishes_the_write_in_progress_and_skips_queued_ones`
  (1 s delay plus a 1.5 s sleep to show nothing else started), and
  `a_dropped_packer_records_the_failure_of_its_last_write` (200 ms). The first relies on the
  second `add` arriving inside the 1 s window, true in practice but a timing assumption; a gated
  store (block the write on a channel the test releases) makes both deterministic and instant.
  The 1.5 s negative sleep proves only that nothing started within 1.5 s; joining the writer
  thread, or a store that counts after drop returns, proves it outright.
- `archiver.rs::CountingSource` busy-polls with 1 ms sleeps and panics after 10 s inside a
  pipeline worker if no pack write fails. Its doc says copies are gated until the failure, but in
  `a_failed_pack_write_stops_the_backup` (`distinct == files`) the gate is never reached, so that
  test has no gate and depends purely on timing and backpressure.
- `pipeline.rs` tests use 5 s `recv_timeout`s as failure detectors, which is fine, but
  `dropping_output_does_not_drain_readahead` and `a_cancelled_map_never_refills_its_window`
  assert only upper bounds (`<= 6`, `<= 2`) that a broken implementation pulling nothing also
  satisfies. The first checks `Some(0)`; the second checks nothing about output.

The host core-count coupling of these tests is recorded with the ambient-dependencies entry in
`hygiene.md`. (repo-pipeline)

## VER-021 - Pipeline unit tests weaker than their names

- `tree_archiver.rs::skipped_tree_without_retained_bytes_is_written_from_marked_bytes` and
  `..._from_rebuilt_bytes` both use the empty tree, whose bytes are identical whichever source
  supplies them, and both assert only that the index lists two copies, so the distinction in the
  names is unproven. The `use_marked` arm reaches into `archiver.skipped` and decrements
  `archiver.skipped_bytes` by hand to model budget exhaustion, re-implementing the production
  bookkeeping it should exercise. Drive it with a real retention budget small enough to be
  exhausted, and a non-empty tree whose rebuilt and marked bytes would differ if wrong.
- `packer.rs` tests use `PackStore`, which discards content. They prove write counts and indexer
  bookkeeping (`pending_has`, a test-only view of the unsaved index file only), never that a
  pack's header, offsets or encryption are right. Pack format is covered only by the interop
  test, which writes one tiny pack.
- `index/indexer.rs` has no tests; the `MAX_COUNT`/`MAX_AGE` flush and `reset` are exercised
  nowhere, interop included.
- `index/binarysorted.rs::full_trees` is named after rustic's removed `IndexType::FullTrees`
  mode, and its body re-asserts what `lookups` already checks (data blobs present, no data
  locations kept). Rename or delete.

(repo-pipeline)

## VER-022 - a_stray_key_before_the_right_one_is_passed_over is vacuous about a third of the time

`repofile/keyfile.rs`. The test stores two strays and the good key under content hashes (random
order), then asserts `passed_over` equals the ids listed before the good one. `find_key` returns
at the first key that authenticates the config, so when the good key lists first (about one run
in three, decided by readdir order of random hashes) no stray is tried and the test asserts
`[] == []`; when it lists second, only one stray is exercised. Whether the name's promise holds
depends on the hash of a random salt. Proposed: a `ScriptedBackend` (already used in this
module) returning a fixed listing order, strays first. (repo-storage)

## VER-023 - No restic-produced key file or config in the unit tests

The crypto layer has proper restic vectors (`restic_known_answer`, `poly1305_aes_vectors`,
`counter_carries_into_high_64_bits`). The layer above has none: no test opens a key file restic
produced (scrypt plus JSON plus padded base64 plus sealed master-key JSON) with a known
password, and no test opens a restic config. Both are covered only by
`lost_snapshot_reply_is_reconciled` running `restic init` before hodd opens the repository, in
the slow, Linux-x86_64-only, binaries-required interop file. A checked-in restic key file and
config (tiny, with low scrypt N) would pin the read path in a millisecond on every platform,
Windows CI included. (repo-storage)

## VER-024 - Encrypt, decrypt and verify tests are self-consistency only

`encrypt_decrypt_hello`, `encrypt_decrypt_empty`, `decrypt_file_decodes_a_compressed_file`,
`read_encrypted_*` and `verify_encrypt_*` (`decrypt.rs`) all seal and open with the same code
and a fresh random key. A symmetric format mistake above the crypto primitive (the compression
header byte, the version-2 `[2, zstd...]` framing, length prefixes) passes them; only the
interop test catches it. `decrypt_file_decodes_a_compressed_file` does check that the first
plaintext byte is 2, which is good, but nothing checks that a restic-produced compressed file
decodes. Proposed: a few checked-in restic-produced blobs and files, as for the key file.
(repo-storage)

## VER-025 - verify_encrypt_file_no_test and verify_encrypt_data_no_test pin a non-feature

These upstream tests assert that with extra verification off, a corrupted ciphertext passes
`very_file`/`very_data`: "the check does nothing when disabled", true of any no-op. They prove
nothing and would fail only if verification became always-on, which would be fine.
`verify_encrypt_data_no_test` also flips byte 0 (the nonce), unlike its siblings that flip byte
5. Proposed: delete both. Separately, the `_nok` tests use the 6-byte `{test}`, and whether
`encrypt_file` at level 0 compresses that input or stores it raw is not asserted, so the test
does not say which framing it verified. (repo-storage)

## VER-026 - Timing-based concurrency tests in storage

- `a_stream_reads_no_more_files_at_once_than_its_limit` (`decrypt.rs`) sleeps 10 ms per read and
  asserts the observed maximum concurrency is `<= Parallelism::get().metadata_reads`: a one-sided
  bound that a fully sequential stream passes. `Parallelism::get()` is process-global,
  host-derived state, so the bound changes with the CI machine's core count.
- `paused_stream_is_independent_and_drop_joins_its_readers` waits for exactly `metadata_reads`
  reads, then asserts `try_iter().count() == 0` after drop. If the pool admits one read more than
  the limit, it can land after the waits and before the drop and the assertion flakes, or a fast
  scheduler hides it. Host-dependent again.
- `same_key_serialises` (`keyed_lock.rs`) uses 1 ms sleeps: fine as a smoke test, but its pass is
  probabilistic on a loaded host (a broken lock can still see a maximum of 1).
- `concurrent_writes_of_one_file_all_succeed_and_leave_the_content` (`cache.rs`) writes 1 MiB 80
  times and proves the end state, not that racing renames ever overlapped. Cheap enough to keep,
  but the name overclaims a race it does not force.

(repo-storage)

## VER-027 - No test drives a damaged cached file through the real read stack

Cache tests use `cached()`, a scripted store serving arbitrary bytes; cache verification is
`hash(content) == id`, the real check, so they are sound for what the cache does. What they do
not reach: in production the cache sits over a `DecryptBackend`, and no test drives a real
`Repository` read through cache plus decrypt plus `LocalBackend` with a damaged cached file.
`index_load_evicts_cached_packs_no_index_names` in `repository.rs` is the only stacked test. The
hunter rates it low risk, noted for completeness. (repo-storage)

## VER-028 - Durable writes: Windows paths, the hard-link fallback and directory sync

- `durable.rs` says "The Windows code has not yet been run on Windows." The workflow runs
  `cargo test --workspace` natively, and `atomic_replace_keeps_open_ntfs_reader_on_old_file`
  (`backend.rs`, `cfg(windows)`) drives `replace_by_path` through `write_atomically`. If the
  recorded CI results are green, the doc is stale; reword it to say which paths CI runs
  (`replace_by_path` through the atomic-file test) and which it does not. Nothing tests
  `publish_file` with `replace = false` (the no-clobber content-addressed write on Windows) or
  the legacy-rename fallback directly; `content_addressed_writes_preserve_an_occupied_path` is
  not gated, so on Windows CI it does exercise `publish_file(.., false)` through `LocalBackend`,
  which should be confirmed in the CI log rather than trusted.
- `publish_noclobber`'s hard-link fallback (FAT, old kernels) is reached by no test, since
  renameat2 always succeeds on the test host. The fallback has a caller-side obligation (remove
  the original name before syncing the directory) that nothing checks. A test-only switch
  forcing the fallback would cover it.
- No test anywhere asserts that `sync_dir` is called after a publish. It is not testable by
  crash, but a scripted filesystem seam could pin the call order.

(repo-storage)

## VER-029 - The cache's Windows behaviour has no test

`cache_root_refuses_a_symlink_to_a_repository` is `cfg(target_os = "linux")` and
`written_files_get_the_mode_of_a_plain_file_creation` is `cfg(unix)`. The cache's Windows
behaviour (a reparse point as cache root, ACL inheritance of cache files under SYSTEM's profile)
has no test, and since the cache runs as SYSTEM on the target platform, that is the case that
matters. (repo-storage)

## VER-030 - hodd-source's Windows code has no tests and Windows CI runs almost none of the crate

`sys/windows.rs` (about 900 lines) has no tests. On Windows, `cargo test --workspace` builds
nothing of the walker tests: `tests/walk.rs` is `#![cfg(unix)]`, every walker test in
`source.rs` is `#[cfg(unix)]`, `alias_through_symlink_is_rejected_at_run_time` is unix-only, and
`live_resolver_is_identity_off_windows` has an empty body there. What runs natively is the pure
parsers, `rejects_nonlogical_windows_roots_before_resolution` and the compile-time offset
asserts. So `ShadowSource` never walks a real NTFS tree in any Rust test, and untested on
Windows are: handle-relative `open_dir_at`/`stat_at`/`open_at`, identity verification against
`FILE_ID_INFO`, `enumerated_recall`, `check_shadow_ancestors`, `entry_name` (root casing),
`identity_chain`/`final_path` (alias detection through junction, 8.3 name or mount folder),
`LiveResolver`'s verbatim prefixing, and the legacy (FAT) id scheme. The only coverage is
indirect, through `hodd.exe backup` in `windows-e2e.ps1`. Proposed (cheap): a `#[cfg(windows)]`
Windows twin of `walk.rs` that builds junctions, symlinks (the runner is elevated), a hard link,
a read-only file, a WOF-compressed file (`compact /c /exe:xpress4k file`, a real
`IO_REPARSE_TAG_WOF` giving `FilterFile`), an 8.3 alias root (`check_aliases`) and a file with an
EA, walks with `LiveResolver`, and asserts on `Kind`s, notes and node attributes. None of it
needs VSS. (source)

## VER-031 - The mount-crossing walk never runs against a real shadow, though the fixture exists

`scripts/windows-vss.ps1` builds a nested VHDX mount fixture (`mount\v1\v2\probe.txt`) and
exports `HODD_VSS_MOUNT_FIXTURE`, but only hodd-vss's `--test windows` consumes it. Nothing walks
it with `ShadowSource<ShadowMap>`, and no e2e backup contains a mount folder. The claims at stake
are the `source.rs` docs (read paths resolved for roots and verified mount crossings; a replaced
mount folder read from its parent volume) and the `at_entry` semantics in `resolve.rs`. What is
proven: `resolve.rs::shadow_map_block_is_at_the_edge_only` feeds a hand-written JSON `ShadowMap`
whose shape is copied from hodd-vss's serde layout (coupling the test to another crate's internal
serialization) and asserts the `depth()` heuristic. `mount()`/`resolve_mount` on a real map, and
the "ordinary directory replaced a planned mount" case, have only the Linux simulation. The
hunter thinks the code is probably right and the tests do not show it. Proposed: one test in the
VSS job that walks the VHDX fixture through a real snapshot and asserts `v2/probe.txt` is
reached with original paths. (source)

## VER-032 - The restored owner, group and DACL comparison mostly measures NTFS inheritance

`windows-e2e.ps1` calls `Compare-SmokeTree $source $restoredSource -Acl` (`ps/smoke-compare.ps1`),
comparing full SDDL (owner, group, access) for every entry; `notes/todo.md` lists owner and DACL
as proven, and the cases 'restored owner and DACL', 'restored attributes and timestamps',
'restored SACL' and 'restored extended attribute' stand for "stock restic restores hodd's
Windows metadata".

- Owner and group: the elevated runner account creates the source and restores it, so a restore
  that ignored the recorded descriptor gives the same owner and group, and hodd could record a
  wrong or empty owner and still pass whenever restic falls back to the creating token. Nothing
  in the fixture has a non-default owner.
- DACL: source (`C:\hodd-e2e-<guid>\source tree`) and restore target
  (`C:\hodd-e2e-<guid>\restore\...`) share a parent chain, so inherited ACEs come out the same
  whether restic applied the recorded descriptor or Windows re-derived them. Only the one
  explicit `BUILTIN\Users:Read` ACE on `metadata.txt` can fail the check; every other entry adds
  noise, not coverage. The same holds even if hodd stored no security descriptor at all.
- Attributes, creation time, mtime, SACL and EA are checked on the single probe file; no
  directory's `file_attributes`, creation time or SD is checked after restore.
- `Compare-SmokeTree` throws on any reparse point, so the restore fixture can never contain one,
  and links and junctions are checked only for node shape, never by restore.
- `ps/server-smoke.ps1`'s Restore step has the same flaw: fixture and restore sit under the same
  protected `$work` directory.

Proposed: discriminating values on several entries - a non-default owner (for example
`S-1-5-32-544` against `S-1-5-18`) and primary group, a protected DACL
(`SetAccessRuleProtection($true, ...)`) on a directory, explicit deny ACEs - and a restore
target whose inheritable ACEs differ from the source's (or `icacls /inheritance:r` on the source
root), asserting that an extra inheritable ACE does not appear on protected entries. Then the
comparison measures hodd and restic, not inheritance. (source, windows-scripts)

## VER-033 - The only hodd-versus-restic node comparison checks two fields of one junction

'junction encoding agrees with stock restic' backs up the same directory with hodd and with
stock restic, then compares only the `junction` node's `type` and `linktarget`. With both trees
in hand, comparing every node is cheap (excluding or normalising `generic_attributes`, `mode`,
`extended_attributes`, `links`, `inode` as needed) and would replace the hand-built fixture
claim with a real oracle. Today nobody checks whether hodd's `windows.file_attributes` for a file
with an EA matches restic's (`handle_attributes` strips `0x40000`, FILE_ATTRIBUTE_EA, while
restic gets attributes another way), whether junction and symlink nodes should carry
`generic_attributes` at all, or which SD flags restic requests. Proposed: extend the case to the
main source tree (probe with EA, SACL, hidden and archive attributes) and diff whole trees.
(source)

## VER-034 - restic_windows_node.rs checks a "restic-format" fixture restic never wrote

`restic_windows_nodes_round_trip` and `fixtures/restic_windows_tree.json`. The module doc claims
restic-format Windows nodes decode and re-encode byte for byte and that hodd's encoder reproduces
the generic attributes exactly. The fixture is hand-built from restic's test SDs and the author's
reading of `node.go`: field order, `content: null` for directories, `uid`/`gid` zero present and
the timestamp format are whatever was typed, and the `subtree` id is not a real tree id. If that
reading is wrong, the fixture is wrong the same way: a mirrored oracle. The `to_generic` half
feeds `creation_time` and `file_attributes` from a test table duplicating the fixture's values,
and the SD is base64-decoded from the fixture and re-encoded, so for the SD it is
`encode(decode(x)) == x`, and for the rest hodd's encoder against a hand-typed value;
`winattrs.rs::encodes_like_restic` already covers this with the same SD constant. The
byte-for-byte round trip is hodd-repo's `Node` serde, not hodd-source, and is the only reason
hodd-source has a `serde`/`base64` dev surface here.

Doc disagreement: `winattrs.rs` says "Everything here is portable and tested on Linux", true for
the encoder and EA parser, but the test's module doc claims restic equivalence, true only against
the hand-built fixture; the hunter thinks the doc is wrong and should read "checked against a
fixture transcribed from restic's sources" until the fixture is captured from restic. Proposed:
regenerate the fixture from stock restic on the Windows runner (`restic cat tree` after a backup
of a known tree, commit the bytes, record the restic version), or better do the whole-tree live
diff and drop the hand-built fixture; move the `Node` round trip to hodd-repo. (source)

## VER-035 - walk.rs claims more than it checks

- `rules()` includes the `windows-system` preset, which can never fire on Linux: its globs are
  `?:/...` drive-anchored (`excludes.rs` `WINDOWS_SYSTEM`) or host-path rooted, and `host_paths`
  is empty. The fixture puts `pagefile.sys` in `data/b/`, where it would be kept on Windows too,
  so `/orig/data/b/pagefile.sys` in the expected list proves nothing about the preset; the preset
  is inert decoration, as `excludes.rs::unix_shaped_paths_for_linux_tests` asserts.
- "replaced_mount" in `walk_order_excludes_and_replaced_mount` and the "blocked" parts of
  `archive_records_original_paths`: `PrefixResolver::block("/orig/data/blocked")` on an ordinary
  directory has no effect, since the walker consults the resolver only for roots and
  `Kind::MountPoint`, as `PrefixResolver::block`'s doc says. The test proves "the resolver is not
  consulted for directories", not anything about a mount folder replaced before the snapshot,
  which needs a real shadow.
- `archive_records_original_paths`' atime assertions: the test sets access times of `data`,
  `data/a` and `data/a/1.txt` to the epoch ("The first backup can advance these old access
  times") and then asserts `atime == mtime`, but `source.rs::node` unconditionally writes `atime:
  mtime`, so the assertion passes whatever the filesystem atime is. Keep the assertion if wanted,
  but drop the `set_times` setup and the misleading comment.
- The `\\?\GLOBALROOT` directory is a literal filename on Unix; it looks like a shadow path but
  exercises no VSS or prefix handling.
- Readback is by hodd-repo itself: `archive_records_original_paths` writes and reads back
  (`node_from_snapshot_and_path`) with hodd-repo, proving path placement and parent reuse within
  hodd's own reader. It is a hodd-repo archiver integration test sitting in hodd-source, costing
  a repository init plus two archive runs mainly to check that `entry.path` starts with `/orig`,
  which the first loop over `src.entries()` already shows for free.

(source)

## VER-036 - Parser tests share their buffer builders with the code's reading of the layout

- `reparse.rs::tests::buf` and the link builder in `le_cursor.rs` lay names back to back: print
  name right after substitute name, no NUL terminators, offsets equal to the running length. Real
  `FSCTL_GET_REPARSE_POINT` output from `mklink /J` and `CreateSymbolicLink` has NUL-terminated
  names and often puts the print name before the substitute name. A
  `hodd_vss::path::parse_reparse_link` that ignored the offset fields and assumed back-to-back
  layout would pass every test. The `reparse.rs` module doc ("Pure code, tested on Linux") is
  true, but the link parser lives in hodd-vss and its tests here use idealised buffers. Proposed:
  at least one captured real buffer each for a junction, an absolute symlink, a relative symlink
  and a volume mount point, as bytes; the Windows job could dump them once.
- `dirinfo.rs::tests::entry` and `winattrs.rs::tests::ea_record` have the same issue to a lesser
  degree. The dirinfo offsets are pinned by the compile-time `offset_of!` asserts in
  `sys/windows.rs`, which is good. The EA chain's only real-world check is the single-EA
  `windows-ea.cs` probe, which never produces a multi-record padded chain or a buffer over
  1024 bytes, so `extended_attributes`' growth loop and multi-record parsing never see real
  kernel output. `windows-ea.cs::Set` could write two EAs, one with a value over 1 KiB.
- `le_cursor.rs::record_bounds_hold_across_payload_lengths` sits in `le_cursor` but tests
  `dirinfo`, `reparse` (that is, `hodd_vss::path::parse_reparse_link` in another crate) and
  `winattrs`, reaching into `dirinfo::tests::parse_names` through a `pub(crate) mod tests`. That
  couples test modules, and a failure points at the wrong module. Move each part to the module it
  tests, or make it a property test per parser.

(source)

## VER-037 - globset_compatibility is a frozen snapshot of a dependency that is gone

`excludes.rs::glob_compatibility::globset_compatibility` holds about 120 patterns by 89 paths
"Captured from globset 0.4.22 after hodd's pattern and path normalization". It claims
compatibility with globset but proves only that hodd's matcher still gives the answers it gave
when captured: a golden file with no live oracle, nothing re-derives it, and nobody would notice
a row recaptured from hodd itself. It also pins intended Windows semantics as "compatible" where
they may be wrong for NTFS (for example `"\u{e9}"` does not match `"\u{c9}"`, so an exclude
written with the lower-case accented letter misses the upper-case name; whether that is
acceptable is a product decision, but the test makes it look like a compatibility requirement).
Proposed: keep globset as a dev-dependency and assert against it live (a real oracle,
proptest-friendly), or rename the test as a regression snapshot and add explicit NTFS-semantics
cases where hodd deliberately diverges.

Related: `matching_and_is_excluded_share_the_key_for_presets` derives its sample path from each
pattern by string substitution (`**` to `sample`, `*` to `candidate`), so the "pattern matches"
half is self-fulfilling. Its real value, the agreement between `matching` and `is_excluded` (the
last-byte index), is what the name says; the per-preset "missed" messages suggest more.
(source)

## VER-038 - live_resolver_is_identity_off_windows passes on Windows with an empty body

`resolve.rs::live_resolver_is_identity_off_windows` has an empty body on Windows, and the
Windows `verbatim` path (`\\?\` prefixing through `hodd_vss::path::verbatim_disk_path`) has no
native test. Proposed: make it `#[cfg(not(windows))]` and add a `#[cfg(windows)]` twin asserting
the prefix. (source)

## VER-039 - Root ordering is asserted for the wrong platform's Path

`roots.rs::windows_roots_parse_and_sort` runs on Linux, where `PathBuf` ordering of `C:\` against
`D:\Shares\Timpex` is plain byte order of single-component names. On Windows, `Path` ordering
compares components with a `Prefix`. The walker contract (siblings in `Path` order, roots sorted)
is therefore asserted for the wrong platform's `Path`, and since the e2e has a single root,
multi-root ordering on Windows is unproven. (source)

## VER-040 - overlaps_rejected treats D:\a and D:\A as distinct

`roots.rs::overlaps_rejected` asserts that `D:\a` and `D:\A` are accepted as distinct
("case-sensitive dirs stay distinct"). On default NTFS they are the same directory. The defence
is `canonical_roots` plus `check_aliases` at run time, which runs only on Windows and has no
Windows test; the comment reads as if the case were handled at parse time. (source)

## VER-041 - fntb multibyte_ending_does_not_panic discards its result

`fntb.rs::multibyte_ending_does_not_panic` discards the result of `g` on a drive path ending in
a multibyte character (an accented e) and proves only
"no panic", which is all its name claims; it could also assert the glob. (source)

## VER-042 - source.rs and walk.rs define the same ok() helper

The `source.rs` tests and `walk.rs` each define an identical `ok()` helper, minor duplication
coming from the cfg split; a shared test-support module would remove it. (source)

## VER-043 - Recorded file attributes of links and plain entries are unverified against restic

Lateral, not test-related: in `sys/windows.rs::stat_full`, a plain `Kind::File`/`Kind::Dir` keeps
its attributes as read (free of `FILE_ATTRIBUTE_REPARSE_POINT`), and a
`Kind::Symlink`/`MountPoint` node keeps `REPARSE_POINT` in its recorded attributes. That matches
restic only if restic does the same; restic's restore calls `SetFileAttributes` with the mask on
the restored link. Unverified either way; a whole-tree hodd-versus-restic node diff would settle
it. (source)

## VER-044 - The two-hop VSS test is green while proving nothing, and its fixture is expensive

`crates/hodd-vss/tests/windows.rs` `two_hop_mount_resolves_to_child_shadow` treats
`VSS_E_NESTED_VOLUME_LIMIT` from `AddToSnapshotSet` as a pass: it prints `SKIP` and returns
`Ok(())`. `notes/todo.md` records that the windows-2022 runner always hits that error for the
C to v1 to v2 VHDX fixture, so the test has been green on every run ever, libtest reports it
"ok" rather than ignored, and `windows-vss.ps1` prints `PASS VSS default`. Unproven on real VSS:
the planner walking a child volume's topology, `verify_edges` against real reparse data, and
`resolve_path` crossing into a child shadow; only a log line says so. The `>= 3` snapshot count is
also weaker than the name: one child proves a crossing, three only proves VSS added three
volumes.

Cost: the script builds two nested VHDX volumes for it, four `diskpart` invocations (two create,
two detach) each followed by a hard-coded `Start-Sleep -Seconds 15`, a fixed 60 s plus VHDX create
and format time, on every run, and paid again in the second test run (see the double-run entry).

Proposed: make the skip visible, either as a failure, as an `#[ignore]` with its own reason run
only behind an explicit flag, or as a distinct outcome the script greps for (`SKIP` printed
instead of `PASS`); use a one-hop fixture (C to v1) the runner can snapshot, since one hop
exercises every mount-crossing path (two hops is the same recursion in `plan::expand`), and keep
two-hop for a real server; drop the VHDX fixture from the default workflow until a runner accepts
it, and if it stays, replace the 15 s sleeps with a poll on volume state (the "DiskPart requires
a pause" comment is folklore costing 60 s per run). (vss, windows-scripts)

## VER-045 - drop_without_finish_cleans_up can pass vacuously

The test takes `set.snapshots()[0].device`, drops the set, and passes as soon as
`std::fs::metadata(&device)` returns any error. It never asserts that `metadata(&device)`
succeeds before the drop, so if the device path is not stat-able at all (the GLOBALROOT form, a
missing privilege, the trailing-backslash spelling), it passes on the first iteration with no
cleanup proven. `notes/todo.md` records half of this (any error is accepted instead of
not-found); the missing positive control is the other and more serious half. Proposed: assert
the device is readable before the drop (`exclusive_file_reads_frozen_content` already reads
through the shadow); then require `ERROR_FILE_NOT_FOUND`/`ERROR_PATH_NOT_FOUND`, or better query
VSS for the snapshot id (`GetSnapshotProperties` returning `VSS_E_OBJECT_NOT_FOUND`) as
`delete_set` itself verifies absence. The 60 x 1 s poll is a timing coupling encoding "the
worker cleans up within a minute", a bound nothing documents. (vss, windows-scripts)

## VER-046 - The VSS integration tests run twice for one extra test

`windows-vss.ps1` runs `cargo test -p hodd-vss --test windows -- --ignored` twice, once with
default features and once with `--features fault-injection`. The feature only adds
`failure_after_prepare_aborts`, and per the file header the injection is scoped to its request,
so it changes nothing for the other tests. The second invocation recompiles the crate under a
different feature set and reruns every real VSS test (create, BackupComplete, deletion; tens of
seconds each, three more real VSS sets) plus the nested-VHDX skip. Proposed: run once with
`--features fault-injection` (the feature is inert unless set per request), or run the
fault-injection binary with a name filter; if the point is that the default build has no fault
seam, a separate compile-only check gives that more cheaply. (vss, windows-scripts)

## VER-047 - The Linux VSS end-to-end tests run a resolver and a fake Windows never uses

`hodd::vss::fake` hands the worker `ResolverSpec::Prefix`, a wire variant that exists only for the
fake (as `protocol.rs` says); the real provider sends `ResolverSpec::Shadow { map: ShadowMap }`.
So `vss_modes_and_release`, `vss_release_is_bounded`, `worker_deadline_stop`,
`stalled_worker_stdin_is_supervised`, `expired_hook_budget_skips_vss_and_worker` and the
worker-hang tests prove the worker reads from a prefix-substituted directory, not the production
path: `ShadowMap` serde through the job, `validate` on decode, `Resolution::Blocked` handling,
"never fall back to the live path", and mount-edge classification in hodd-source. Their claims
(complete only after commit, abort otherwise, a bounded release, `required` giving 22,
`preferred` falling back) have been observed against real VSS only on the happy path: one `vss =
required` backup with a completed release, one dry run with abort, and `vss-test`. Never against
real VSS: `required` failure exiting 22, `preferred` falling back to live files, a hung release
producing `vss-unfinished`, a deadline stop releasing with abort. The Windows e2e uses `Shadow`
but with one root on C:, no mounts, no blocked edges, and the `MountPolicy::Include` and
`UnsupportedVolume::Fail` defaults, so blocked-mount and skipped-volume resolution is proven only
by `path.rs` unit tests on hand-built plans, never through the worker. The e2e module comment and
test names give no hint of the split.

`PrefixResolver` adds to it: a public, test-only resolver in the production API
(`hodd_source::PrefixResolver`) whose `block` semantics (subtree prefix, `at_entry` by equality)
re-implement what `ShadowMap` does without its case-insensitive, depth-based `at_entry`, so tests
built on it (all of `walk.rs`) cannot catch a `ShadowMap` `at_entry` bug.

Proposed: a fake that builds a real `ShadowMap` (mapping a volume to a directory standing in for
`\\?\GLOBALROOT\Device\...`, or a map carrying a test-only device prefix), covering the
production resolver end to end on Linux and letting `ResolverSpec::Prefix` and `PrefixResolver`
leave the production protocol and source crate; drive `walk.rs` with a real `ShadowMap` built
through hodd-vss's constructors (not JSON), with `PrefixResolver` behind a `test-support` feature
or in the test crate. Alternatively name the tests `fake_vss_*`, or add Windows cases; a
deadline stop with `vss = required` and the worker-hang seam would be cheap to add to the
lifecycle harness. (vss, binary-control, source)

## VER-048 - hodd::vss::win's status mapping is untested anywhere

`finished()` decides `Finished.ok`, which drives `vss_release` and `cleanup` in status.json:
`Deleted` against `Partial` against `NotAttempted`, the `cleanup` issues, and the `StatusReport`
rendering. The `Created` assembly (warnings from prior failures and skipped volumes, the
`phase_is_creation` writer filter) is the same. All of it is pure logic over portable `hodd_vss`
types, but it sits under `#[cfg(windows)]`, so Linux only lints it, and on Windows it runs only
on the happy path (`Assert-Backup` checks `vss_release == 'completed'`). A `Partial` deletion, or
`NotAttempted` treated as ok, would never be seen. Proposed: move `finished` and the `Created`
builder out of `mod win`, taking `Completion`, `&[WriterStatus]` and so on, and unit-test them on
Linux (`Completion`, `DeletionOutcome` and `CleanupIssue` are constructible there); more
generally pull every pure function out of `cfg(windows)` modules (including `LiveTopology`'s
normalisation behind a trait) so what stays is thin FFI. (vss)

## VER-049 - The SQL job never exercises a writer selector policy

The README says `-f sql=true` will "test the SQL hook and VSS writer". The config is
`vss-writers = "lenient"` (writer failures become warnings), and no run uses a list policy such
as `["SqlServerWriter"]` or the class GUID. The required-selector path (`WriterSelector::Name` or
`Class` matching a real inventory, `MissingSelector` at `Phase::Inventory`) is proven only by
`writer.rs` unit tests on fabricated identities, and neither is the README's own example default,
`strict` (`others: Fail`); whether `strict` even passes on a stock Server 2022 box is unknown.
The writer check proves participation, not policy. (vss)

## VER-050 - The SQL job's restore proves the hook's .bak, not the VSS-captured repository

- The restore and `DBCC CHECKDB` step proves the hook's native `.bak`, not VSS. The database's
  live `.mdf` sits under the SQL default data directory, not under the backed-up root; the script
  only checks it is on the same volume, enough to pull SqlServerWriter into the set, but the
  VSS-captured database file is never restored or checked. That matches the todo's conclusion
  (restore from the `.bak`), but "test the VSS writer" in the README oversells it. Proposed:
  reword to "SQL Writer participates and reports healthy", or put the data file under the root
  and attach the restored `.mdf` for `CHECKDB`.
- The SQL job runs `windows-e2e.ps1 -Sql`, which replaces the whole non-SQL block: no `restic
  check --read-data`, no SACL case, no lifecycle, no junction case, and it only `ls`/`restore`s
  the `.bak`. Fine as long as nobody reads "SQL job green" as "restorable", but the repository it
  writes, with a SqlServerWriter-coordinated snapshot, is the one most worth a
  `check --read-data`, and that costs one line.

The vss hunter's document recommendation: the claim is reasonable, so the script is the weaker
side and should add the assertion, or the README and todo wording should change. (vss,
windows-scripts)

## VER-051 - The locked-file e2e case proves the read succeeds, not that it is frozen

`exclusive_file_reads_frozen_content` (hodd-vss) is good: it changes the file after the snapshot
and reads the old content from the shadow. The e2e "hodd backup while a source file is locked"
never changes the file after the snapshot, so it proves only that a share-mode-0 file is readable
through hodd's real backup. It is not vacuous (a worker silently reading live files would fail on
a sharing violation), but it does not prove point-in-time content through the whole hodd
pipeline, which `notes/todo.md` claims ("VSS backup with a locked file"). The vss hunter
proposes a hook or a timed writer modifying `locked.txt` through the held handle after the
snapshot, comparing the restored content with the pre-snapshot bytes. The windows-scripts hunter
notes that writing through `$held` would close the gap only if timed after snapshot creation,
which the script cannot observe, and would accept the split as long as it is known which test
proves what. (vss, windows-scripts)

## VER-052 - inventory_contains_system_writer asserts the runner image, not hodd

The comment admits it: the test proves the runner image has a System Writer, not that hodd's
inventory parsing is correct (names decode, instance and class ids are not NIL or swapped).
Proposed: assert structural properties instead - non-empty, ids non-NIL, instance ids unique - so
it tests hodd rather than the image. (vss)

## VER-053 - The planner's fake topology and the real one compare differently

`FakeTopo` matches volumes and folders exactly, while `Plan::volume_index` matches volume names
ASCII case-insensitively. `overlapping_folders_fail_and_duplicates_coalesce` asserts that `M\`
and `m\` are two distinct edges. On default NTFS they are the same directory, and the real
`normalized_mount_folder` reads the handle's spelling, so the case arises only on case-sensitive
directories. The test is correct about the planner's exact-component rule but reflects no
topology the Windows CI produces, and `LiveTopology` (`win/volume.rs`), which does the
normalisation, has no test at all. `normalized_mount_preserves_scope_and_case_sensitive_siblings`
covers only the pure `mount_folder_components` helper, not the handle-based path. (vss)

## VER-054 - Nothing runs the VSS retry loop's real sleep and teardown

`retry.rs` tests are thorough on decisions, with a fake clock and scripted results. On Windows no
test ever triggers a retryable error, so unproven are: the real composition in
`requester::create` (jitter from `RandomState`, `std::thread::sleep`, and the claim that an
attempt has fully torn down its requester before returning), and `Error.attempts` /
`prior_failures` surfacing as hodd warnings. The second could be checked with an injected
retryable fault (`VSS_E_SNAPSHOT_SET_IN_PROGRESS`) and a status assertion. (vss)

## VER-055 - The lifecycle cases prove a debug, seam-enabled build, not the shipped binary

The workflow step "Build worker lifecycle test executable" builds `target/debug/hodd.exe` with
`--features windows-test-worker`, and `windows-e2e.ps1` sends the lifecycle cases
(`scripts/windows-lifecycle.ps1`) to it as `-LifecycleExe`; everything else uses the release exe.
`notes/todo.md` says every worker and hook lifecycle case (hard kill, deadline, interrupt) is
proven. But it is debug, not release, and `crates/hodd/src/worker.rs` compiles different code
under `cfg(any(not(windows), feature = "windows-test-worker"))`. The worker-hang cases need the
seam; the five hook cases (argv, normal, hard-kill, timeout, interrupt) never use
`HODD_FAKE_WORKER_HANG`, yet also run only against the seam build. So the release `hodd.exe`
uploaded as the artifact has no proven job-object reaping of hook descendants, argv quoting or
Ctrl-C handling, except incidentally through the happy-path backup and the scheduled run. The
build step may also be redundant: "Native workspace tests" (`--all-features`) already builds
`target/debug/hodd.exe` with `windows-test-worker` on, and the separate step recompiles with
different feature unification and overwrites the same path. Proposed: run the hook-lifecycle
cases against the release exe the workflow already builds and keep the debug build only for the
worker-hang cases, pick one build step, or better drop the feature split entirely (one seam
mechanism on every OS, recorded with the test-seams entry in `hygiene.md`).
(binary-control, windows-scripts)

## VER-056 - The hook environment test derives its expectation from the code under test

`hooks::tests::hook_environment_is_allowlisted` builds `expected` by filtering the test process's
environment through the production `inherited_hook_env_name`, so any change to that predicate
changes the expectation in lockstep; if it returned `true` for everything, the test would still
pass as long as the environment round-trips. The negative assertions are vacuous:
`!actual.contains("RESTIC_PASSWORD")` (never set by the test) and `test -z "$HODD_PASSWORD"` in
`failure_and_timeout` (nothing sets `HODD_PASSWORD`). `windows_hook_environment_keeps_runtime_requirements_only`
inspects only a constant list, on unix only, and cannot catch a leak. Proposed: spawn the hook
with a deliberately poisoned parent environment - `RESTIC_PASSWORD`, `HODD_PASSWORD`, an
arbitrary `SECRET_X` and a mixed-case `Path` (for Windows) set on the `Command`, or injected
through a seam rather than the process environment - and assert the exact literal set `PATH,
HODD_RUN_ID, HODD_PHASE, HODD_RESULT`. The Windows lifecycle `hook-argv` case already does this
properly with `HODD_TEST_PRIVATE`; mirror it on Linux. (binary-control)

## VER-057 - The interrupt paths the docs and exit enum claim are mostly untested

`exit.rs` says exit 130 covers "Ctrl-C, console close, SIGINT/SIGTERM", and `platform.rs`
implements "a second SIGINT/SIGTERM is a hard stop (`_exit(130)`)". Covered: on Linux, one SIGINT
delivered to the supervisor PID only (`interrupt_exits_130_with_status`, `interrupt_during_worker`,
`stalled_worker_stdin_is_supervised`); on Windows, one Ctrl-C on a private console (lifecycle).
Not covered:

- SIGTERM, which systemd, `timeout` and most supervisors send;
- the second-signal hard stop, including the claim (in the comment near the `_exit` handling in
  `platform.rs`) that it does not orphan the worker;
- `CTRL_CLOSE`, `CTRL_LOGOFF` and `CTRL_SHUTDOWN`: `release_rule` tests only the pure
  `release_action(.., Some(close), ..)` with synthetic `Instant`s; the handler,
  `close_deadline()` and the "leave the set" path never run;
- a Linux interrupt sent to the process group, as a terminal Ctrl-C does, where the worker sees
  the signal too, which is what the `WorkerOutcome::interrupted` branch of `settle` exists for;
  Linux tests only kill the supervisor PID, and only the unit test `stops_and_interrupts` covers
  the branch.

On Windows, `Send-Interrupt` calls `GenerateConsoleCtrlEvent(0, 0)`, reaching every process on
the console including the hook's own `pwsh`, and hooks are not spawned in a new process group
(`platform.rs` has no `CREATE_NEW_PROCESS_GROUP`). So in `hook-interrupt` the hook dying proves
nothing about hodd killing it; only the `Start-Process` descendant, which gets its own console,
proves job-object reaping. (binary-control)

## VER-058 - full_cycle is about ten tests in one

`e2e.rs::full_cycle` chains repository missing (10), init, manifest hook, incremental parent,
snapshot tags, ghost reconciliation, `status --max-age`, the run lock (11), wrong password (12),
VSS required (22) and `--no-vss`. Each step depends on the state the previous ones left, so a
failure at step 2 hides steps 3 to 10 and a cause in step 4 surfaces as a symptom in step 8. The
comment "VSS required cannot be met in M1 -> 22" refers to a milestone that no longer exists;
what the step actually proves is the Linux "VSS is only available on Windows" stub. Proposed:
split into independent tests over a shared "initialised repository plus one good backup" fixture,
built once and copied (the repository is local). (binary-control, binary-reporting)

## VER-059 - status --max-age is tested only on its passing branch

`commands.rs::status` has several outcomes: unreadable status (exit 1), no `last_success`
(exit 1), unparsable time (exit 1), future time (exit 1), too old (exit 1), fresh (exit 0). The
README says it "fails unless a complete backup is under 24h old" and the CLI doc says "Exit 1".
`full_cycle` runs only `status --max-age 1h` right after a successful backup (expecting 0) and
`status --json` (expecting 0). Untested: `last_success` null (after `hook_abort_and_partial` it is
null, an obvious place to assert exit 1); an old `last_success` (a status with a two-day-old time,
or `--max-age 0s` if the parser allows); a future time; a missing or version-mismatched status
file; and the "complete" qualifier, that a recent partial run must still fail. An inverted
comparison (`age >= max`) would fail `full_cycle`, but a `max_age` ignored when `last_success` is
null would pass every test; this is the monitoring contract operators rely on, so the reporting
hunter calls it the most important reporting behaviour to pin. The checks need not be e2e:
`status()` takes a path and a duration, so a unit test over a written status file with an
injected `now` covers every branch in milliseconds, which needs the clock passed in instead of
`Timestamp::now()` inside the function, the right refactor anyway. Also, `status --json` is
asserted only for its exit code and its stdout is never parsed, and the text formatters
`report::status` and `report::snapshots` (text mode) have no test; every e2e check reads
`status.json` directly or uses `snapshots --json`. (binary-reporting, binary-control)

## VER-060 - Weak or misdescribed assertions in e2e.rs

- `interrupt_exits_130_with_status`: `t.elapsed() < 25s`, labelled "hook was killed", proves only
  that hodd exited before the 30 s `sleep` would have; nothing checks the `sh`/`sleep` process is
  gone. `hooks::descendants_die_with_the_hook` does check this, but only for the hook-timeout and
  hook-exit paths, never on interrupt.
- Exit 11: the test takes `run.lock` with its own `File::try_lock`, re-implementing the lock path
  and mechanism. It does not prove two real `hodd` processes exclude each other, and there is no
  Windows check at all. Starting a hook-blocked `hodd backup` and then a second one would test the
  real thing for free.
- `HODD_RESULT` vocabulary: `manifest_checked` and `hook_environment_is_allowlisted` pass
  `"committed"` and `"success"`, while production passes `Outcome::hook_result` values (`ok`,
  `partial`, `failed`, `timeout`). Not wrong, but no test checks the value a real `always-after`
  hook sees end to end.
- Coupling to log text: `worker_can_finish_without_pidfd` and `stalled_worker_stdin_is_supervised`
  assert `"polling for exit"` appears exactly once in stderr, and `worker_inherits_verbosity`
  matches `"debug: worker: running job for run"`. Acceptable as an observable, but rewording a log
  line breaks three tests; a structured signal (a status field or exit) would be sturdier.
- `logging.rs` keeps verbosity in a process-wide static (`set_verbosity`) with no unit test;
  propagation is covered only end to end through that exactly matched debug line, and any
  in-process test calling `set_verbosity` would leak into others in the same binary (none does
  today).

(binary-control, binary-reporting)

## VER-061 - "Matches restic" password semantics are hand-asserted, not checked against restic

`plain_password_matches_restic_text_file_semantics` and its invalid-UTF-8 sibling claim restic
parity: BOM stripping, UTF-16LE decoding, Go `strings.TrimSpace` over Unicode spaces including
U+00A0 and U+3000, multi-line content kept. The expected bytes are written by hand; the hunter
believes they are right, but nothing compares them with restic. `interop-bin/restic` is already
present; writing each fixture file and running `restic --password-file <f> cat config` against a
repository whose password is the expected value would prove the claim. The Windows CI uses
`password-format = "dpapi"` and `RESTIC_PASSWORD` for restic, so plain-file parity is not
exercised there either. Separately, `plain_roundtrip` carries a regression check for "the old
pid-based" temp name, guarding a scheme the code no longer has: harmless noise. (binary-control)

## VER-062 - End-to-end tests wait out real deadlines

| Test | Deadline cost |
|---|---|
| `expired_hook_budget_skips_vss_and_worker` | 6 s max-runtime |
| `worker_deadline_stop` | 2 x 6 s |
| `stalled_worker_stdin_is_supervised` | 8 s for the non-interrupt pass, then the interrupt pass, plus a 15 s stall guard |
| `vss_release_is_bounded` | at least 1 s |

The interrupt tests poll at 50 ms. Together that is well over 30 s of sleeping per `brokkr check`,
each spawning the release binary. The lifecycle harness waits out 14 s worker deadlines and 10 s
hook timeouts plus `Assert-Exit` waits of up to 25 s, in about eight sequential cases. Every hodd
invocation also reruns the repository KDF on open, and `full_cycle` makes about 13 invocations.
The deadline arithmetic is already unit-tested in pure form (`settle`, `release_action`, the
`Deadline` tests in `deadline.rs`); the e2e
only needs to see a deadline fire, and their reporting assertions (`commit`, `cleanup`,
`vss_release`, journal state) are what matters at this level. Durations parse with sub-second
units, so `max-runtime` around 1500 ms with `cleanup-budget` around 500 ms would remove most of
the cost, unless worker start-up on a loaded CI box needs the margin; then a test-only clock scale,
or a deadline clock injected through an env var like the existing `HODD_FAKE_*` seams, is the
structural answer. Keep one real-time e2e as a smoke check. (binary-control, binary-reporting)

## VER-063 - Windows workflow steps are coupled through shared state and a missing guard

The "Build release executable" step has no `if: !cancelled()`, while every later step does. If
the release build fails, the e2e step still runs and reports a cascade of FAILs whose root cause
is only in `build.txt`: `resolve hodd executable` fails and every `Invoke-LoggedHodd` then throws
"Required hodd executable is unavailable"; tolerable but noisy. More generally, all three cargo
steps and the e2e share `target/`; the e2e's NTFS loop and the lifecycle exe depend on build
products and feature unification from earlier steps, and under `if: !cancelled()` a failure in
an early cargo step leaves later steps running against whatever binary is there. Today that is
the right binary or none, but the coupling is implicit. (binary-control, windows-scripts)

## VER-064 - Assert-Reaped identifies processes by PID only

`windows-lifecycle.ps1` `Assert-Reaped` identifies processes by PID only. The binary-control
hunter: `Get-Process -Id` after a reap could match a reused PID and falsely report "survived"; it
cannot falsely pass; low risk. The windows-scripts hunter: treating "no process with that PID" as
reaped is fine in a 5 s window, and the `finally` block force-kills the observed PIDs anyway, so
a leak in one case cannot contaminate the next. (binary-control, windows-scripts)

## VER-065 - hook-argv prints a check it does not assert

The lifecycle `hook-argv` case prints `Raw command lines identical` but does not assert it. That
is deliberate, since only the parsed argv must match, but a reader of the logs may take the
printed line as a check. (binary-control)

## VER-066 - lost_snapshot_reply_is_reconciled depends on the snapshot write path and a fragile proxy

The test's premise is that snapshots go through `write_bytes`, which retries and then gets 403
from the append-only server. If snapshots moved to `write_new` (which reads back), the run would
succeed with exit 0 and the test would fail on `assert_eq!(code, Some(1))`, so it does not pass
vacuously, but it couples a reconciliation test to the choice of write path. The property ("a
snapshot published without an acknowledgement is reconciled as committed by the next run")
deserves a test independent of how the write fails. The proxy also assumes one request per
connection direction ("HTTP/1.1 without pipelining: once a request is seen, the next server bytes
answer it"); with keep-alive, a late 100-continue or leftover bytes of an earlier reply would make
it drop the wrong reply. Today `dropped` plus the exit code catches a misfire; noted as fragile.
The hunter's question why snapshots skip the readback `write_new` gives every other file is
recorded with the write-contract entry in `design.md`. (binary-reporting)

## VER-067 - read_partial_refuses_an_empty_range cannot tell the guard from a refused connection

The backend points at `http://127.0.0.1:9/repo/`. Without the empty-range guard the request goes
to port 9, normally closed, and `read_partial` still returns `Err` (connection refused, after
retries with backoff). The test asserts only `is_err()`. Proposed: use the `serve` helper and
assert zero requests, or assert the specific error code. (binary-reporting)

## VER-068 - Cache stale-temp traversal cases pass if cleanup never runs

`scripts/windows-cache.ps1` has six cases, "cache stale-temp traversal skips Junction or
SymbolicLink at root, type or shard". Each plants a two-day-old `aaaa...-tmp-probe` behind a link
and asserts it survives `hodd snapshots`. There is no positive control: no stale temp in an
ordinary shard of the same cache that the same run must remove. If `remove_stale_cache_temps` did
nothing on Windows (deleted, gated off, an early return, a wrong age comparison or name pattern,
a `read_dir` error swallowed as best-effort, `is_link` treating everything as a link), all six
stay green; the function is best-effort and logs nothing the test reads. For the `type` and
`shard` levels the test proves "a file we created still exists". The `root` level does not test
traversal at all: a cache root that is itself a junction or symlink is refused by `Cache::new`'s
`check_root`, the repository runs "using no cache", and `remove_stale_cache_temps` is never
called; the sentinel survives because cleanup never ran. Its stderr check for `using no cache`
does prove refusal. Proposed: in each case also plant an identically named, two-day-old
`<64 hex>-tmp-x` in a real shard and assert it is gone; rename the root cases to "cache root
alias is refused" and leave the traversal claim to `type` and `shard`. (binary-reporting,
windows-scripts)

## VER-069 - The cache replacement case compares against zeros and repairs the cache for later cases

In 'cache replacement with a second process holding the damaged file open', `$before` is hashed
after the file is overwritten with zeros, so "Open reader did not retain the old bytes" compares
against the zeros, not the good snapshot. That is the right check for "the replacement did not
write in place", but the message reads as if it compared with the original. The `finally` block
also runs `snapshots --json` again, which repairs the cache whatever happened, so a failure leaves
later cases on a healthy cache, and a repair that only works on the second try would pass the
later cases unnoticed. Minor coupling between cases. (binary-reporting)

## VER-070 - Privilege-dependent tests report PASS having proved nothing

`e2e.rs::unreadable_file_is_partial` and `missing_artifact_survives_file_error_cap` `return Ok(())`
when running as root (mode 000 is readable), and
`journal.rs::confirming_a_binding_syncs_the_state_directory` skips its only failure assertion under
the same condition. In a root container or a CI runner as root they go green while the partial-run
exit 3, the error cap and the `sync_dir` failure path go dark. Proposed: fail loudly or mark them
ignored with a reason when privileged; better, drive the unreadable-file path through a seam the
test controls (a resolver or source returning a read error), independent of the uid.
(binary-reporting)

## VER-071 - The event log ids and levels are unproven on Windows

The unit test pins `event_for`, the pure mapping. The Windows e2e case "Application event renders
scheduled status JSON" checks only that some event from the provider carries the run id and that
its message parses and matches `run_id` and `snapshot_id`. It does not check the event ID (1000)
or the level (Information), exactly what monitoring filters on. The partial, failed and timeout
events and the truncation path in `message()` are never written through the real `ReportEvent`
call, and `MAX_MESSAGE = 31_000`, justified by a comment about the insertion-string limit, is never
proven by writing a message near that size to the real log. The `eventlog.rs` module doc says one
event per run with ids 1000 to 1003; only 1000 has been seen on a real Windows log, and its id was
not checked. The hunter reads the doc as plausible but unproven, the gap being in the tests, the
shape AGENTS.md warns about. (binary-reporting)

## VER-072 - reconciled_success_uses_snapshot_time erases the journal binding

The test simulates "a worker that published but left its run unresolved" by overwriting
`runs.jsonl` with one `started` line, which also deletes the `{"repository":...}` binding line a
real journal starts with. The next run then goes through the unbound-journal bind path and then
reconciles, while a real crash leaves a bound journal. The bound-journal reconcile path, the
production path, is covered only by `full_cycle`'s ghost (resolved as not committed) and the
interop lost-reply test (REST only). Proposed: append to the journal instead of overwriting, as
`full_cycle` and `state_directory_refuses_a_second_repository` already do. (binary-reporting)

## VER-073 - Hand-written journal and manifest JSON in e2e share no schema with the code

The e2e tests write journal lines and hook manifests as literal JSON strings. As an on-disk
contract test that is fine, but nothing ties them to `journal::Entry`: if a field is renamed
(allowed, with no backwards compatibility), the literal silently becomes an unreadable line, the
test exercises the "unreadable journal line" path instead of reconciliation, and it can still pass
where it only asserts the absence of something. `full_cycle`'s ghost check asserts
`reconciled == true`, so it would catch this. Proposed: make sure each injected line is asserted
on positively. (binary-reporting)

## VER-074 - Smaller test cost items in rest.rs and rest_server.rs

- `rest.rs` tests build a fresh `RestBackend` (a reqwest client with TLS setup) and a
  thread-per-server for each reply variant, about 40 in total: cheap enough, but
  `read_full_takes_only_the_file` and `read_full_into_streams...` cover the broken-body retry
  twice with identical replies.
- `rest_server.rs` spawns a real rest-server and restic for two tests, each repeating the setup.
  The cost is justified, but a shared server per test binary would halve start-up, and the saving
  should go into the extra interop shapes.

(binary-reporting)

## VER-075 - The scripted REST server cannot model rest-server's append-only behaviour

The `serve` helper answers every request with one canned reply regardless of method or path, so
`read_back_compares_without_buffering_more` proves the comparison works when the POST and the GET
get the same 200 body. It does not model rest-server's append-only behaviour (POST to an existing
name: 403; GET: the stored bytes). The real-server behaviour `write_new`'s doc relies on
("rest-server may acknowledge an upload whose name is already taken", "answers 500 when it stored
the file but could not sync it") is exercised against rest-server nowhere; `rest_server.rs` never
publishes a duplicate pack or index file. The `write_new` decision table (5xx then readable, lost
reply then 403 then readable, 2xx then different bytes) is tested only against a script that
cannot tell a POST from a GET. Proposed: a method-aware scripted server (a reply per method and
attempt), plus one real-server test re-uploading an existing index file.
`probe_classifies_status` counts requests with `rx.try_iter()` right after the call, correct only
because the server thread sends on the channel before writing the reply; worth a comment, since
reordering those two lines in `serve` would make the counts racy. `append_only_403_on_write_is_not_retried`
uses `write_bytes` with `BackendFile::Snapshot`, so together with the lost-reply test it pins the
exact path the lost-reply case depends on. (binary-reporting)

## VER-076 - The status.json field set is pinned nowhere as a contract

`status.rs::write_read_roundtrip` writes twice to check overwrite, then asserts equality and some
JSON spellings. It never checks that `vss_release` appears when `Some`, or the `writer_findings`
and `warnings` defaults on read. Fine as a smoke test, but the field set monitoring reads is not
pinned anywhere; a golden JSON fixture would make field renames deliberate. (binary-reporting)

## VER-077 - The journal compaction test counts unrelated files

`journal.rs::compaction_keeps_unresolved_and_good_runs_in_order` asserts
`read_dir(...).count() == 2` (the lock file plus the journal), which counts unrelated files and
breaks if the lock moves. Assert on names, as the `status.rs` test does. (binary-reporting)

## VER-078 - The two backends' "missing repository" semantics are never compared

`repo.rs::local_probe_distinguishes...` is good, but the local `probe` treats an empty
`list(Config)` as missing while REST relies on a 404. The two backends' "missing" semantics are
tested separately and never compared against each other. (binary-reporting)

## VER-079 - parse_max_age's overflow branch has no test

The `units.rs` tests are adequate. `parse_duration` feeds `--max-age` through
`SignedDuration::try_from`, and the overflow branch in `cli.rs::parse_max_age` has no test.
(binary-reporting)

## VER-080 - server-smoke's production-endpoint guard compares URLs literally

`server-smoke.ps1` `Get-TestProfile` compares host, port and path literally, so an IP-versus-
hostname alias of the production rest-server passes the guard, and a non-`rest:` production URL
(a local path) is not compared at all. It is a safety guard, not a test, but it is the only thing
between the smoke backup steps and the production repository. (windows-scripts)

## VER-081 - server-smoke's Restore step proves less than CI on host-specific metadata

`server-smoke.ps1`'s Restore compares contents and owner/DACL only (with the inheritance weakness
of the CI comparison). It does not compare SACL, attributes, timestamps or EAs, which the CI e2e
checks. The README claims no more, so this is consistent, but a real-server run proves less than
CI on exactly the metadata that differs between hosts. (windows-scripts)
