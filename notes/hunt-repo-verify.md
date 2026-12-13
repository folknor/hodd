# Hunt: repo-verify scope

Scope: `crates/hodd-repo/src/verify*`, `crates/hodd-repo/src/bench*`, `lib.rs` public
surface, `tests/guidance_placeholders.rs`, `tools/hodd-verify`, `hodd-bench`, `benches/`,
`brokkr.d/`.

Overall: the verifier and bench harness are mostly faithful to what their READMEs say.
The findings are one outright doc error, a couple of places where a check is weaker
than the wording around it suggests, and some lateral smells.

## Findings

### 1. hodd-verify README names the wrong scratch location

Claim broken: `tools/hodd-verify/README.md`, "Scratch repositories live under
`target/verify` and are removed after each case."

`supervise` takes its scratch from `hodd_test_fixture::TestDir::new()`, which roots
it at `OUT_DIR.ancestors().nth(3)/fixtures/<pid>-<n>`. That resolves to
`target/<profile>/fixtures/...`. Nothing ever creates `target/verify`. The code is
right and the README is wrong. Removal is accurate: the parent owns the `TestDir`,
so a watchdog kill of the child still cleans up. A SIGKILL of the parent leaves the
directory behind, but nothing claims otherwise. Fix the README by describing the
location in terms of the shared fixture scratch dir.

### 2. The verifier cannot see restic-format divergence; only `rest_server.rs` can

Claim at stake: the central "restorable by stock restic" contract, which this scope is
framed around.

`Fixture::verify` and `check_tree` build the expected tree with hodd-repo's own
`Tree::serialize`. They read it back with hodd-repo's own `Tree::from_backend`, and
they compare blobs that hodd-repo's own `read_first` decrypts. The node metadata
comes from the fixture and goes to the archiver unchanged (`Source::entries` hands
over `entry.node`). The only thing checked is how the pipeline routes that node.

So a serialization change that breaks restic compatibility (field order, the
`generic_attributes` placement, time format, compression framing) passes every
verifier case, because both sides of the comparison move together. The hodd-verify
README's own claims ("constructs expected trees ... compares the sets of indexed ...
IDs") are true. It is not a restorability check, and nothing in this scope invokes
restic.

The restorability proof lives entirely in `crates/hodd/tests/rest_server.rs`, which
runs `restic check --read-data`, `ls` and `restore`. That test covers only the
happy path. None of the verifier's fault and recovery cases (repository after a
failed backup, after a panic, after a skipped source error, incremental with
parent) is ever shown to stock restic. That is the real gap if this scope is meant
to back the central contract. The natural fix is a structural one: give the
verifier an optional "restic check --read-data + restore-compare" step per case
when `interop-bin/` is present.

### 3. The post-failure "subsequent backup" check passes with orphaned or duplicate packs

Claim at stake: the hodd-verify README says the tool "verifies a subsequent backup in
the affected repository", and the archiver/packer doc promises that a failed
backup's dropped packer writes no queued pack.

`verify()` compares `locations.keys()`, the set of indexed `(type, id)`, against the
expected set. These go undetected:

- pack files in `data/` that no index references. A failed run can write a pack and
  die before indexing it.
- the same blob indexed in two packs, which the set collapses.

Only `dropped-packer` lists `FileType::Pack` to prove that nothing was published.
The archive-level failure cases (`pack-write-failure`, `final-pack-write-failure`,
`fatal-source-error`, `worker-panic`, `pack-writer-panic`) check `no_snapshot()` and
nothing else. So "after a failed backup the repository holds no stray packs and the
recovery backup does not duplicate data" is never asserted, although the packer doc
claims the first half. Orphan packs are legal in restic (a prune cleans them), so
this is a test-strength gap against the packer's documented abort behaviour, not a
format break.

### 4. The pipeline bench `cancel` scenario accepts a lost failure

Claim at stake: `run_pipeline`'s doc says it errors "if ... the requested
cancellation gate is never reached". The bench exists to measure the
cancellation path.

In `Scenario::Cancel`, `outcome` is discarded. Only `cancel_gate_reached` is
checked. If the archive returned `Ok` after the sink returned `INJECTED_FAILURE`
(that is, the writer's failure was swallowed), the bench would publish a normal
looking timing record with `cancel.request_to_*` populated. It also never checks
that the returned error is the injected one rather than, say, `Stopped`. This is
cheap to tighten: `ensure!(outcome.is_err_and(|e| e.to_string().contains(INJECTED_FAILURE)))`.

### 5. `pack_queue_per_writer: 1` is a hard-coded literal in the report

Claim at stake: the report's field name asserts a property of the production packer.

`run_pipeline` emits the literal `1`. The real value is the `1` passed to
`Actor::new` in `blob/packer.rs`. `edges::writer_backlogged` also bakes it in
through its `>= 2` threshold (one in the channel plus one blocked sender). If the
packer queue length changes, the bench keeps reporting `1`, and the cancel gate
semantics silently change. Expose the constant from the packer and use it in both
places.

### 6. The hodd-repo README overstates what the pipeline bench drives

Claim: `crates/hodd-repo/README.md`, "A synthetic source and a counting backend drive
the production archive path."

`run_pipeline` builds `Archiver::new(...).archive(...)` directly with a hand-made
`ConfigFile`, an empty `GlobalIndex` and `Parent::new(..., None, ...)`. It bypasses
`Repository::archive` / `commands::backup::archive`, so it never touches repository
open, index loading, parent selection or the backup command's own finalization. The
backup bench (`benches/backup`) covers the full CLI path, so nothing is unmeasured.
But the sentence reads as if the pipeline bench exercises the same entry point
production uses. The README should say "the production archiver and packers"
(which is what `run_pipeline`'s own doc says).

## Lateral observations (no claim broken, flagged for attention)

- `guidance_placeholders_have_context` scans only `crates/*/src`. `tools/hodd-verify`,
  `tools/vss-bindgen` and every `crates/*/tests` directory are outside its reach.
  Its module doc does not name a scope, so this is not a defect. It is worth knowing
  that errors built in `tools/` are unchecked.
- `quoted_len` treats `br"..."` as identifier `br` followed by a cooked string. A raw
  byte string containing `\"` would mis-tokenize and could shift call boundaries.
  This is an edge case today.
- `pack-write-failure` gates file 16's first read on a pack write. On timeout the
  reader returns an `io::Error`, which the archiver treats as a skippable source
  error, not a harness failure. The case still fails correctly through `check_gates`,
  but the diagnostic would be "failure did not occur on the first in-walk pack write"
  rather than the clearer gate-timeout message.
- `check_failure`'s `opens.len() < count` bound for `pack-write-failure` is very weak:
  it passes even if 127 of 128 files were opened after the failure. It does not prove
  the "no source entry is pulled after the stop is seen" promise in
  `Archiver::archive`'s doc. A bound tied to readers plus readahead would.
- `Harness::archive` resumes a panic with an unexpected payload while `ACTIVE` is still
  set and the store still armed. This is harmless because the child process dies, but
  any future in-process reuse would inherit an armed fault.
- `Fixture::walk` takes all directory and file metadata from `fixture.json` rather than
  from `stat`. It is consistent with the generator today, but a generator change to
  modes or mtimes that is not reflected in the manifest would go unnoticed, because
  the verifier feeds those same nodes to the archiver.
