# Verification hunt: repo-verify

Scope: `crates/hodd-repo/src/verify*`, `crates/hodd-repo/src/bench*`,
`crates/hodd-repo/tests/guidance_placeholders.rs`, `tools/hodd-verify`,
`crates/hodd-test-fixture`, `crates/hodd/src/bin/hodd-bench.rs`, `benches/`, `brokkr.d/`,
`scripts/fetch-interop-bins.sh`, `scripts/interop-versions.env`. To judge the restorability
claim I also read `crates/hodd/tests/rest_server.rs` and the Windows smoke script.

## Headline

Two separate machines sit side by side, and neither proves the central contract on its own.

- `hodd-verify` checks a lot (dedup, incremental reuse, failure recovery, thread leaks,
  first-cause errors). But every one of those checks reads the repository back through
  hodd-repo's own decoders, and it compares against expected trees built with hodd-repo's
  own `Tree::serialize` and `Node`. Stock restic never looks at any repository it produces.
  Nothing runs it automatically either: it is not part of `brokkr check`, and no CI job
  runs it.
- The stock-restic interop test (`restic_reads_what_hodd_wrote`) is the only Linux proof of
  the invariant. Its repository is two small files, each a single chunk, in one data pack.

The right structural move is to merge them. Every verifier case should end with stock
`restic check --read-data` and a stock `restic restore` of its repository. Those
repositories are the interesting ones: dedup, 2048-file incrementals, repos that took a
clean backup after a failed one, and leftover packs from injected write failures. Then make
the merged tool part of `brokkr check` on Linux x86_64.

## Findings

### 1. The verifier is a mirror, not an oracle (verify/fixture.rs `check_tree`, `verify`)

- **Claim (tools/hodd-verify/README.md):** "constructs expected trees from the fixture
  metadata and plaintext, reads back the published snapshots, trees, and data".
- **What it actually proves:** the expected tree comes from production `Node::new_node`,
  production `Tree::serialize` and production `hash`. The comparison then reads through
  production `DecryptBackend`, `GlobalIndex`, `read_first`, `Tree::from_backend` and
  `IndexFile` parsing. Suppose node JSON field naming, tree serialization, pack header
  layout or index encoding drifted away from the restic design. The writer and the
  checker would drift together, and every case would still pass. The verifier proves
  that hodd-repo agrees with itself.
- **Fix:** keep the structural checks (blob-set equality, opens, summaries, threads). Add a
  stock restic `check --read-data` and `restore` on every case's repo. That turns the
  checks into an external oracle and needs no second decoder.

### 2. Node metadata is tautological in the verifier (fixture.rs `walk`, verify.rs `Source`)

- **Claim:** the README says expected trees are built "from the fixture metadata".
- **What it proves:** the verifier's `Source` hands the archiver the very `Node` values that
  `Fixture::walk` built from `fixture.json`. `check_tree` then expects those same nodes
  back. The verifier never touches hodd-source and never stats anything. Mode, mtime and
  size come from the manifest and go back to the manifest. Owner, ctime, inode, ACLs and
  `generic_attributes` are never set, so they are never checked. The test proves that the
  archiver does not mangle nodes it is handed. It says nothing about metadata capture.
  That is fine for a pipeline-ordering tool, but the README framing ("parity") suggests
  more.

### 3. The verifier never exercises chunking or multi-blob files (fixture.rs `check_tree`)

- `check_tree` asserts `content.len() < chunk_min_size()` and models every file as
  exactly one blob (`node.content = Some(vec![hash])`). The `small-v1` fixture has 16 KiB
  files. So the content-list construction for files that span several chunks is never
  covered, and neither are the chunker boundaries and partial-chunk handling. Those carry
  the most risk to restorability. The `large-mixed-v1` recipe exists but only the backup
  bench uses it, and the bench checks nothing about content.

### 4. The interop test is too small to back the invariant (crates/hodd/tests/rest_server.rs)

- **Claim (AGENTS.md invariant):** "On Linux x86_64, the interop test proves" stock restic
  can restore what hodd writes.
- **What it proves:** the test backs up `a.txt` (5 bytes) and `b.bin`, which is 3 MiB of
  the constant byte 7. Constant data cut by a Rabin chunker below the 8 MiB maximum gives
  one chunk, and it compresses to almost nothing. So the repository has one data pack and
  only single-blob content lists. There are no empty files, empty directories, symlinks,
  non-UTF-8 or special-character names, or deep trees, and there is only one tree pack.
  After restore the test compares bytes only. It never checks mode or mtime, which hodd
  claims to record on Linux. `check --read-data` is the strongest part.
- It is incremental, since the second run reuses b.bin through the parent. That is good.
- **Suggested fix:** generate the interop source with the `backup-v1.py` generator (small
  and large-mixed). Add at least one file larger than 8 MiB built from random data, plus
  the edge entries above. Compare mode and mtime after restore. Or fold this into the
  merged verifier described in the headline.

### 5. The interop coverage disappears on other hosts (rest_server.rs, fetch-interop-bins.sh)

- `rest_server.rs` is `#![cfg(all(target_os = "linux", target_arch = "x86_64"))]`, and
  the fetch script downloads only `linux_amd64` assets. On an aarch64 Linux host or on
  macOS, `brokkr check` goes green with zero interop tests compiled, and nothing says the
  invariant went unproven. AGENTS.md is honest about this ("On Linux x86_64"). A
  compile-time `cfg` still turns "not proven" into "pass", though. Use a test that
  compiles everywhere and fails or prints a loud skip off x86_64, or fetch the matching
  arch asset.

### 6. The fetch script's checksum is same-origin only (scripts/fetch-interop-bins.sh)

- `SHA256SUMS` is downloaded from the same GitHub release as the asset, on every run. That
  catches a truncated or corrupt download. It does not pin the binaries the invariant
  rests on, because a replaced release asset with a matching SUMS file passes. Pinning the
  expected digests in `interop-versions.env` would make the version file the real pin.
  `windows-e2e.ps1` does the same with `Invoke-WebRequest`.

### 7. The verifier is not part of any check, so its README is unverified (brokkr.d/programs.toml)

- `hodd-verify` runs only through `brokkr run verify`. `brokkr check` does not include it,
  and the Windows workflow has no step for it. `run_case` bails on non-Linux
  (`threads()`). None of its eleven cases protects anything continuously. The cases take
  seconds (128 files of 16 KiB, plus 2048 for incremental), so a Linux-only test wrapper
  in `brokkr check` would cost very little.

### 8. hodd-verify README disagrees with the code on the scratch location

- The README says "Scratch repositories live under `target/verify`". `TestDir::new` roots
  at `OUT_DIR.ancestors().nth(3).join("fixtures")`, which is `target/<profile>/fixtures`.
  The code is right and the README is stale. Reword it to "under the build directory's
  fixtures folder". The word "parity" in the README title is also misleading: it compares
  hodd-repo with hodd-repo (finding 1).

### 9. Weak or host-coupled verifier cases

- **slow-writer:** `check_gates` only asserts that the first data write happened before
  the walk finished. With 128 files of 16 KiB each and 32 KiB packs, that is true whatever
  the 100 ms sleep in `Store::data_write` does. The only real assertion is `check_order`.
  The tree assembler consumes an ordered map, so that order holds by construction. The
  case proves little beyond `same-input`.
- **slow-head:** the case fails rather than skips when `Parallelism::get().file_readers
  <= 1`, so it depends on how many cores the host has. On a small VM it fails
  `verify all` for a reason that has nothing to do with the code.
- **fatal-source-error:** the fault is a source entry with an empty path, a case the
  real hodd-source never produces. This proves the archiver's "no parent directory"
  branch and Cancel's first-cause rule. It is not a realistic fatal source error.
- **same-input:** tree IDs are content hashes of serialized trees, so they are the same
  across pack sizes and compression settings by construction. The case only catches
  non-deterministic serialization or ordering. That is worth catching, but it is less
  than the README's "parity" framing suggests.
- **Gate timeouts:** `GATE_TIMEOUT` of 5 s inside the gates and a 60 s watchdog in
  `supervise` are timing-coupled. Under a loaded host, slow-head or pack-write-failure can
  report "second reader did not finish" or "full pack did not reach the writer". These
  are false failures, not false passes.
- **Leftover packs:** `verify` asserts that the indexed blob set equals the expected set.
  It never looks at unindexed packs left in `data/` after an injected write failure, and
  `no_snapshot` only checks snapshots. Whether stock restic `check` accepts such a
  repository is exactly what finding 1's fix would answer.

### 10. The pipeline bench's cancel scenario passes whatever the archive returns (bench/pipeline.rs `run_pipeline`)

- In `Scenario::Cancel` the archive `outcome` is discarded. The function checks only that
  `cancel_gate_reached` was set. If the archiver swallowed the injected
  `INJECTED_FAILURE` and returned a snapshot, the bench would report success with
  plausible timings. Assert `outcome` is `Err` with the injected cause.
- In non-cancel scenarios, `source_work()` is reported but never compared with
  `planned_files` / `planned_bytes`. A pipeline that silently dropped files would just
  look faster. The backup bench does make this check in `backup-v1.py summarize`, and the
  pipeline bench should do the same.

### 11. Bench contracts test the Lua wiring against scripted stdout (benches/tests/bench-contracts.lua)

- These are honest contract tests of argv and ordering with stubbed children, which is
  fine. But the record checks (`archive_seconds == 0.25`, `worker_peak_rss_bytes == 8192`)
  only echo the stub. The real correctness gates live in `backup-v1.py summarize` and in
  `run_pipeline`, and the contracts never exercise them. The positional checks
  (`origins[7] == "input"`, `argv[3] == "8"`) are tied to argument order, so a
  reordering breaks them without any behaviour change.

### 12. The feature-forked instrumentation changes the code under test (archiver.rs, blob/packer.rs, pipeline.rs)

- `bench-harness` changes types and control flow in the production pipeline:
  `WriterLoad = Work<PackLoad>`, the `item.run(..)` wrappers, and the `yielded` hooks in
  `ordered_map`. `verify-pipelines` adds `archive_returning`, which injects a secondary
  `cancel.fail` into the real Cancel. Two consequences:
  - The Windows workflow runs `cargo test --workspace --all-features`, so the Windows
    test run exercises the instrumented archiver and packer, not the shipped build.
    `brokkr test` also defaults to `--all-features`. The `windows-msvc-shipped` lint sweep
    lints the shipped feature set but never runs it.
  - The backup bench (`target = "hodd"`, `features = ["bench-harness"]`) times a binary
    whose pipeline types differ from the shipped one. The cost is small, because `sink()`
    returns `None` unless `edges::enable()` ran, but it is not zero, and the binary is not
    what ships.
- **Structural suggestion:** replace the `cfg` forks with one observer type parameter or a
  trait object that is always compiled. Give it a no-op default, and have verify and
  bench supply their own. That removes the dual code paths, so tests, lints and benches
  all exercise one pipeline. It also lets the verifier live as an ordinary integration
  test instead of a feature-gated module inside the library.

### 13. `hodd-bench` sits in the wrong crate (crates/hodd/src/bin/hodd-bench.rs)

- It only calls `hodd_repo::bench::run_pipeline`. Yet building the pipeline bench builds
  the `hodd` binary crate with `bench-harness`, and the `hodd` crate carries a
  `required-features` bin entry. Moving it next to `hodd-verify` under `tools/` would make
  the dependency direction honest.

### 14. guidance_placeholders.rs is a workspace lint living in hodd-repo (crates/hodd-repo/tests)

- The test scans every `crates/*/src` (hodd, hodd-source, hodd-vss), not just hodd-repo.
  So a hodd-vss edit can fail `brokkr check -p hodd-repo`, and `-p hodd-vss` never runs
  the check. It skips `tools/*/src`, although `verify.rs` lives in hodd-repo and is
  covered. It hard-codes one exemption by file path and exact template. The test is
  sound for what its module doc says (direct literal chains only). It belongs in a
  workspace-level lint or test, or in brokkr's textlint if that can express it.

### 15. Lateral: TestDir cleanup and the verifier's subprocess model

- `supervise` creates the `TestDir` in the parent and kills the child on watchdog
  timeout. Cleanup still happens because the parent owns the drop. That is good. A
  panicking parent, or a `brokkr` kill of the parent, leaves `target/<profile>/fixtures/<pid>-N`
  behind, with no sweep of stale entries. This is minor.
- Both the verifier and the benches shell out to `python3` (version 3.11 or later) for
  fixture generation. That adds a host dependency to the Rust tool. Porting
  `backup-v1.py` to a Rust fixture crate (the deterministic SHAKE-256 streams are trivial)
  would remove Python from the verifier and let the interop test reuse the same fixtures
  (finding 4).
