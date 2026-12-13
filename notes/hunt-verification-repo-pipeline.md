# Verification hunt: repo-pipeline

Scope: the tests and checks of the path from a `ReadSource` stream to packs, indexes and
the snapshot file (hodd-repo `archiver*`, `blob*`, `chunker*`, `index*`, `pipeline.rs`,
`commands/backup.rs`, `parallelism.rs`), plus the places outside the crate that claim to
prove that path: `crates/hodd/tests/rest_server.rs`, `crates/hodd/tests/e2e.rs`,
`tools/hodd-verify` with `hodd-repo/src/verify*`, and the Windows workflow.

Summary: the in-crate tests are mostly honest about what they check, but the one test
that carries the central invariant (stock restic restores what hodd writes) feeds the
pipeline an input so degenerate that it exercises almost none of the pipeline. The
strongest pipeline checks (hodd-verify) are not part of `brokkr check`, read back through
hodd-repo's own code, and only ever see one-chunk files. Several unit tests pin dead
options, and a handful of tests buy confidence with seconds of sleep or tens of MiB of
debug-mode data generation.

## 1. The interop test proves restorability of a near-empty pipeline run

`restic_reads_what_hodd_wrote` (crates/hodd/tests/rest_server.rs) is the only check of
the AGENTS.md invariant "the interop test proves stock restic can restore what hodd
writes". Its input is `a.txt` (5 bytes, later 6) and `sub/b.bin` = 3 MiB of the byte
`0x07`.

- A constant non-zero byte gives a constant Rabin hash, so the chunker never finds a
  boundary before the 8 MiB max: `b.bin` is one chunk. It compresses to a few hundred
  bytes. The whole repository is one small data pack, one tree pack and one index file
  per run.
- So stock restic never sees: a file split into multiple chunks (content-list ordering,
  the Rabin boundaries hodd emits), a data pack filled to its target size and cut
  (`PackSizer`, many-blob pack headers), an uncompressed blob (only compressible data is
  used), blobs deduplicated across files, the zero-chunk shortcut in
  `file_archiver.rs`, more than one index file (`Indexer` `MAX_COUNT`/`MAX_AGE` split),
  index files listing duplicate copies of a tree (the repair path in
  `tree_archiver.rs`), and a tree large enough to matter.
- `restic check --read-data` would catch most format errors in those paths if they were
  reached. The fix is cheap: feed the interop backup tens of MiB of seeded random data
  across several files, some duplicated, one with a long zero run, one incompressible,
  with a small `set_datapack_size` repository so several packs are cut, and compare the
  restored tree byte for byte (it already does this for two files). That turns the
  invariant from "a trivial snapshot round-trips" into "the pipeline's output
  round-trips".
- Restored metadata is not compared at all (mode, mtime). The test restores only the
  file contents. hodd records mode/owner/times on Linux; nothing checks restic restores
  them as recorded.
- "second run is incremental" is asserted only as `status["parent_id"].is_string()`.
  It proves a parent was named, not that any node was reused (see 3).

## 2. Windows trees are never restored by stock restic in any automated check

The interop test is `#![cfg(all(target_os = "linux", target_arch = "x86_64"))]` and
asserts `generic_attributes` are absent ("on Linux nodes carry no generic attributes").
The production artifact, a Windows tree with ACLs in generic attributes, xattrs, and
drive-letter roots synthesised as `C`/`D` directories with mode `0o755` (see
`archiver/snapshots/tree-windows.txt`), is never parsed or restored by restic in CI.
`.github/workflows/windows.yml` (manual `workflow_dispatch`) runs `cargo test` and the
VSS scripts but not `ps/server-smoke.ps1`'s Restore step, which is the only place
README.md says a Windows restore happens, and that runs by hand on a real server. The
invariant as written in AGENTS.md ("On Linux x86_64, the interop test proves it") is
accurate but the README's framing ("Every repository hodd writes must stay restorable")
is untested for the repositories that matter. A Windows CI step that runs a backup of a
directory with a non-default ACL and an ADS/xattr, then `restic.exe restore` and
`restic.exe ls --json` / `cat tree`, would close it. Until then the doc should say the
Windows tree shape is proven only by the manual smoke run.

`test_tree_iter_windows` (archiver/tree.rs) is `#[cfg(windows)]` and therefore runs only
in that manual workflow; the Linux lint sweep compiles it but never executes it.

## 3. "Incremental" checks that pass with parent matching broken

- `e2e.rs::full_cycle` asserts `s2["summary"]["files_new"] == 0` for the second run.
  With parent matching completely broken, every file is still present in the parent
  tree, so it is counted as changed, not new: `files_new` stays 0. The assertion cannot
  fail on the regression it appears to guard. Assert `files_unmodified` equals the file
  count and `files_changed == 0` (or `data_added == 0`).
- `rest_server.rs` asserts only `parent_id` is a string (see 1).
- The one check that does prove reuse is hodd-verify's `incremental` case
  (`verify/fixture.rs::check_incremental`: exact set of opened files, `files_changed` and
  `files_unmodified`). It does not run in `brokkr check` (see 4).
- `archiver/parent.rs` tests cover only inode, ctime and device_id comparison. The
  comparisons that actually decide reuse on Windows (mtime, size, and whatever
  hodd-source fills into inode/device_id/ctime there) have no unit test, and the
  Windows values are untested anywhere automated.

## 4. hodd-verify: the strongest pipeline checks are optional and self-referential

`tools/hodd-verify` (README: "Backup pipeline parity") runs via `brokkr run verify all`,
needs Python 3.11 and procfs, and is not wired into `brokkr check`, the brokkr test
config, or CI. Its README describes what it checks, not that it is run; nothing records
a last pass. Specific weaknesses:

- **Mirrored production logic.** `check_tree` builds the expected tree with production
  `Node`, `Tree::serialize` and `hash`, reads the actual tree with production
  `Tree::from_backend`, decrypts with production `DecryptBackend`, and parses indexes
  with production `IndexCollector`. A bug in node serialization, tree hashing, blob
  encryption or index parsing is on both sides and invisible. It proves "hodd-repo
  reads back what hodd-repo wrote, with the tree id hodd-repo would compute", which is
  not the restic-compatibility claim. Running `restic check --read-data` and
  `restic ls --json` against each case's repository (binaries are already in
  `interop-bin/`) would make it independent.
- **Sort key differs from production.** `check_tree` sorts by `node.name().into_owned()`;
  production sorts by decoded name bytes (`sort_tree_nodes`, tested by
  `tree_order_uses_decoded_name_bytes`). With the ASCII fixture they agree; any
  fixture with escaped or non-UTF-8 names would make the verifier wrong, not the code.
- **One chunk per file by construction.** `check_tree` `ensure!`s every fixture file is
  smaller than `chunk_min_size` and writes `content = [hash(file)]`. The chunker, the
  multi-chunk content list and the zero shortcut are outside its reach.
- **Odd coupling.** `check_incremental` writes a fake `state/status.json` containing the
  parent snapshot id before calling the Python generator's `mutate`. Either the generator
  reads hodd's status file format (a hodd-binary contract leaking into a hodd-repo
  verifier) or the write is dead. Worth resolving.
- **Duplication with unit tests.** `pack-write-failure`, `final-pack-write-failure` and
  `dropped-packer` re-prove what `archiver.rs::a_failed_pack_write_stops_the_backup`,
  `a_failed_last_pack_write_stops_the_backup` and the packer tests already prove. Either
  move the unique cases (incremental, slow-head ordering, thread-leak check,
  same-input-different-pack-size root equality) into `brokkr check` as ordinary
  integration tests and delete the rest, or make hodd-verify a CI step. As it stands the
  repo carries two harnesses for the same properties and only the weaker one runs.
- `slow-head` errors out (`ensure!(Parallelism::get().file_readers > 1)`) on a host with
  fewer than two cores, i.e. its availability depends on the host.

## 5. Tests pinning options hodd never sets

`commands/backup.rs` `ParentOptions` has `skip_if_unchanged`, `ignore_ctime` and
`ignore_inode`. Nothing in `crates/hodd` sets any of them (`worker.rs` uses
`BackupOptions::default().dry_run(..)`). Yet:

- `parent.rs::is_parent_compares_inodes_unless_ignored` and
  `is_parent_compares_ctime_unless_ignored` spend half their cases on the `true` branch.
- `archiver.rs::a_parent_whose_root_cannot_be_read_is_not_the_parent` sets
  `skip_if_unchanged = true`, so its central assertion ("saved, not skipped") is about a
  mode production never runs. The part that matters to hodd (the unreadable parent root
  is not recorded as `parent`, the root is rewritten) would hold without the flag.

Delete the three options and the skip branch in the archiver, and reduce the tests to
the production configuration. Pre-1.0 with no consumers, these are pure surface.

## 6. Snapshot fixtures that pin implementation output, not correctness

- `chunker/rabin.rs::chunk_random` compares against `snapshots/rabin-chunks.txt`.
  hodd-repo README says the chunker tests were moved to "a deterministic in-tree
  generator" and that "the chunker snapshot tests pin the boundaries". Changing the
  generator means the fixture was regenerated by the code under test, so it proves
  "unchanged since regeneration", not "the same boundaries as `rustic_cdc`/restic". The
  README's "the arithmetic is unchanged" is asserted, not demonstrated. restic's own
  chunker test vectors (the `chunks1`/`chunks2` tables in restic's chunker package,
  polynomial `0x3DA3358B4DC173`, with its seeded input) could be ported once and would
  pin real compatibility. Boundary equality is not needed for restorability, but it is
  what the README implies, and it decides dedup against restic-written data.
- `chunker/fixed_size.rs::chunk_random` and its two `chunk-size*.txt` fixtures: same
  remark; fixed-size chunking is trivially checkable by construction (every chunk is
  `size` except the last, concatenation equals input) without any fixture.
- `archiver/tree.rs` fixtures (`tree-*.txt`) compare `format!("{:#?}")` of
  `Vec<TreeType<..Node..>>`. Every Node/Metadata field change rewrites all seven files,
  and the diff is dominated by `None`s. The test is about NewTree/EndTree sequencing and
  synthesised ancestor names; asserting a compact `(kind, path, name)` list in code
  would prove the same thing and fail only when sequencing changes.

## 7. Timing, host and cost couplings

- **Host core count.** Every archiver-level test goes through `Parallelism::get()`
  (process-global `OnceLock`, host `available_parallelism`). Window sizes in
  `assert_backup_stops`'s `pulled < files / 2` bound, and which stage ordering occurs,
  depend on the machine. The 1-core and 2-core configurations (the small Windows
  servers hodd targets) are exercised only on such hosts. `Parallelism::for_cores` is
  unit tested, but nothing lets an archive test pin it. Thread a `Parallelism` into
  `archive` (or a test override) and run the pipeline tests at 1, 2 and 4 cores.
- **The `pulled < files / 2` bound is loose.** With 1 MiB packs of 16 KiB files the
  first pack fills after roughly 64 files; the test allows up to 2047 reads. A
  regression that lets the walk run 30x further after a failure passes. Tighten to a
  bound derived from the window sizes.
- **Cost.** `a_failed_pack_write_stops_the_backup` generates 4096 x 16 KiB = 64 MiB
  byte by byte with xorshift, in the debug profile (`brokkr.toml [test] debug = true`),
  then zstd-compresses what gets through. The property needs only enough distinct data
  to fill one pack: with a 64 KiB pack limit and 64 files the test proves the same.
  `chunker/rabin.rs::chunk_random` hashes and chunks 32 MiB in debug for a fixture
  comparison; 32 MiB is needed only to get several 1 MiB-average chunks, which a small
  `RabinParams` (as `min_size_below_the_read_buffer_keeps_chunks_within_max_size`
  already uses) gives in KiB.
- **Sleeps.** `packer.rs` `a_blob_sent_again_while_its_pack_is_being_written_is_not_stored_again`
  (1 s write delay), `dropping_a_packer_finishes_the_write_in_progress_and_skips_queued_ones`
  (1 s delay plus a 1.5 s sleep to show "nothing else started"), and
  `a_dropped_packer_records_the_failure_of_its_last_write` (200 ms). The first relies on
  the second `add` arriving inside the 1 s window, which is true in practice but is a
  timing assumption; a gated store (block the write on a channel the test releases)
  makes both deterministic and instant. The 1.5 s negative sleep proves only "nothing
  started within 1.5 s"; joining the writer thread (or a store that counts after drop
  returns) proves it outright.
- `archiver.rs::CountingSource` busy-polls with 1 ms sleeps and panics after 10 s inside
  a pipeline worker if no pack write fails. Its doc says copies are gated until the
  failure; in `a_failed_pack_write_stops_the_backup` (`distinct == files`) the gate is
  never reached, so that test has no gate and is purely timing/backpressure dependent.
- `pipeline.rs` tests use 5 s `recv_timeout`s as failure detectors; fine, but
  `dropping_output_does_not_drain_readahead` and `a_cancelled_map_never_refills_its_window`
  assert only upper bounds (`<= 6`, `<= 2`) that a broken implementation which pulls
  nothing also satisfies. Neither checks output was produced beyond the first item; the
  first does check `Some(0)`, the second checks nothing about output.

## 8. Unit tests weaker than their names

- `tree_archiver.rs::skipped_tree_without_retained_bytes_is_written_from_marked_bytes`
  vs `..._from_rebuilt_bytes`: both use the empty tree, whose bytes are identical
  whichever source supplies them, and both assert only that the index lists two copies.
  The test cannot tell which bytes were written, so the distinction in the names is
  unproven. The `use_marked` arm also reaches into `archiver.skipped` and
  decrements `archiver.skipped_bytes` by hand to "model" budget exhaustion, re-implementing
  the production bookkeeping it should be exercising. Drive it with a real retention
  budget small enough to be exhausted, and use a non-empty tree whose rebuilt and marked
  bytes would differ if wrong.
- `packer.rs` tests use `PackStore`, which discards content. They prove counts of
  writes and indexer bookkeeping (`pending_has`, a test-only view that only sees the
  unsaved index file), never that a pack's header, offsets or encryption are right.
  Pack format is covered only by the interop test, which writes one tiny pack (see 1).
- `index/indexer.rs` has no tests; the `MAX_COUNT`/`MAX_AGE` flush and `reset` are never
  exercised anywhere, including interop.
- `index/binarysorted.rs::full_trees` is named after rustic's removed `IndexType::FullTrees`
  mode; its body re-asserts what `lookups` already checks (data blobs present, no data
  locations kept). Rename or delete.
- `blob.rs` tests are fine.

## 9. Lateral findings

- `brokkr test` defaults to `--all-features` and the Windows workflow runs
  `cargo test --workspace --all-features`, so the unit tests run with `verify-pipelines`
  and `bench-harness` compiled into the archiver (probe hooks in `archiver.rs`,
  `tree_archiver.rs`, `file_archiver.rs`). The shipped binary is built without them.
  The hooks are thread-local no-ops when inactive, so behaviour should match, but the
  configuration under test is not the shipped one; at least one test run without those
  features would remove the doubt.
- `verify::tree_item` relies on the tree archiver running on the thread that called
  `archive` (thread-local `ACTIVE`). If that ever moves to a pipeline worker, handoffs
  silently go empty and only the length check in `check_order` notices.
- Per-file stat-size vs read-size is tested (`a_file_node_records_the_bytes_read_as_its_size`),
  good, but `p.file_size_changed` reporting is not asserted.
