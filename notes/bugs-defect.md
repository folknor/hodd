# Defects

From the defect hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline, repo-verify,
source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter each. Hunt
reports are work documents: an entry may be wrong, and the fix pass verifies before acting.
The raw reports are in git history as `notes/hunt-<scope>.md`, removed in the commit that
filed this. Findings that repeat an entry in `bugs.md` are recorded there as addenda; entries
that had been filed as hygiene and are the same mechanism were moved here with their whole
account. Defects demonstrated by the design hunt of the same day (`design.md`) are filed here
too and say so. Sibling documents: `bugs.md`, `hygiene.md`, `hygiene-policy.md`,
`hygiene-values.md`, `design.md`.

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

## DEF-001 - An empty blob is stored compressed but indexed as uncompressed

`DecryptBackend::encrypt_data` (`backend/decrypt.rs`) always zstd-encodes when compression
is on, but takes the uncompressed length as `NonZeroU32::new(data_len)`. For empty input that
is `None`, so the stored bytes are a zstd frame while the index entry, built through
`compress_blob` in `blob/packer.rs`, carries no `uncompressed_length` and so declares the blob
uncompressed.

Claim broken: the restic repository format (an index entry without `uncompressed_length` holds
plaintext directly), and `process_data`'s own doc ("when compression is used, the uncompressed
length"). Consequence: every reader, stock restic included, decrypts to the zstd frame, which
does not hash to the blob id (the hash of the empty string). With `extra_verify` the write
fails verification instead, so the failure mode depends on a config flag. Reachability is
latent: tree blobs are never empty and the chunker should not emit an empty chunk, so nothing
known feeds it an empty blob today, but the function accepts one and silently writes a damaged
entry. Proposed fix: store `data.is_empty()` uncompressed (restic marks a blob compressed only
with a non-zero uncompressed length), or reject it. (repo-storage)

## DEF-002 - The cache's "nothing is deleted" guarantee is false for the cache as a whole

`CachedBackend::read_full_verified_at_most` documents that nothing is deleted, so concurrent
readers in this or another process can never remove a good copy another reader just
published. The read path indeed never deletes, but two other paths do:

- `CachedBackend::list_with_size` calls `Cache::remove_not_in_list`, deleting every cached
  file missing from (or sized differently than) the store listing just taken. A process whose
  listing predates another process's write deletes the copy that writer just published. The
  cache root is shared across configs, and `hodd snapshots` opens the cache without the run
  lock, as `Cache::new`'s own comment says.
- `Repository::to_indexed_ids` evicts cached packs no index names; its doc already admits that
  a copy another process refills between the load and the removal can still go.

The consequence is lost cache hits only, never wrong data (every cache read is verified by id
or check), so the hunter calls this a documentation defect: reword the sentence to scope the
guarantee to the read path.

Related smell in the same place: `remove_not_in_list` goes through `Cache::remove`, which
reports `NotFound` as an error, so a removal by another process (or by the `to_indexed_ids`
eviction) surfaces as a "Failed to remove some files from the cache" warning for a file that
is already in the desired state. (repo-storage)

## DEF-003 - A failed CACHEDIR.TAG write is never repaired

`ensure_cachedir_tag` (`cache.rs`) creates the tag with `create_new` and `write_all`, without
temp-and-rename. If the write fails (full disk) or the process dies between create and write,
an empty or truncated `CACHEDIR.TAG` remains. That first `Cache::new` returns an error (the
cache is disabled for the run, with a warning); every later one sees `AlreadyExists` and
succeeds, so the cache stays untagged silently.

Claim broken: the function's name and the tag's purpose under the Cache Directory Tagging
spec (the file must begin with the signature). The doc comment says "whatever its content", so
doc and code agree; the `ensure_` name and the spec do not. Proposed fix: write it through
`write_atomically` with replace, or accept an existing file only if it starts with the
signature. (repo-storage)

## DEF-004 - Temporary files of killed writers accumulate in a local repository

`AtomicFile` names its temporaries `<id>-tmp-<random>` beside the target. A killed writer
leaves them behind; `remove_stale_cache_temps` cleans only the cache root, and in a local
repository (`LocalBackend`) nothing ever removes them. hodd's listing ignores them and stock
restic's backend layer skips names that are not ids, so restorability holds and no contract
breaks. The hunter flags it as a smell: unbounded garbage of up to one pack size per kill in
`data/`, relevant only to the local backend. (repo-storage)

The earlier hygiene account (growth bounded only by the input) adds: the leftovers are left
by design because restic shares the prefix, and nothing reports them; its proposal was a
report-not-delete check for repository temporaries. (pipeline, operator, repocore, source,
vss, storage, tooling)

## DEF-005 - Metadata-only files report a false size change every run and never match their parent

In `hodd-source/src/source.rs`, `Kind::MetadataOnly` emits a `NodeType::File` node whose
`meta.size` is the stat size but whose opener is `BackupFile::empty`, which reads 0 bytes.
`FileArchiver::process` then sees `filesize` (0) differ from `stat_size` and calls
`p.file_size_changed(path, stat, 0)`, which the worker files under changed files as "stat size
N bytes, read 0 bytes". `backup_reader` stores the node with `meta.size = 0`. On the next run
the stat size is N again and the parent says 0, so `Parent::is_parent` returns `NotMatched`:
the file counts in `files_changed` on every backup forever and is re-read (cheaply, but
counted).

Claims broken: `Progress::file_size_changed` and the worker's "changed files" group mean the
file changed between stat and read (the `file_archiver.rs` comment: live files and filters can
supply a different length from stat); and `Parent::is_parent` promises that an unchanged file
matches its parent and counts as `files_unmodified`. Consequence: every metadata-only file
(offline or recall files and similar) yields two diagnostics per run (the source's own
"metadata only" note plus the false size change) and inflates `files_changed`. The code is the
wrong side, not the docs: the archiver cannot tell a deliberately empty reader from a truncated
one. Proposed fix: let the source mark the entry as metadata-only (a node or entry flag, or an
`open` variant) so the archiver skips the size-change report and records size consistently, or
have the source set `meta.size = 0` on the node so stat, read and parent agree. (repo-pipeline)

## DEF-006 - A cancelled or failed backup drops the index entries of packs it already wrote

The packer `Actor` writes a pack and calls `SharedIndexer::add`, which only appends to the
in-memory `IndexFile`. That file is saved at 50 000 blobs, after 5 minutes, or in
`Indexer::finalize`. `Archiver::run` returns at the first `stopped()?` before
`self.indexer.finalize()`, and nothing else saves the pending `IndexFile`. Every pack written
since the last periodic index save (up to five minutes of uploads) stays in `data/` with no
index naming it.

Claims broken: the `Packer` docs and `crates/hodd-repo/README.md` ("waits for a write already
in progress and its index entry"), and the implication that a written pack is indexed. Stock
restic stays consistent (they are unreferenced packs and prune removes them), but the retry
after a transient failure re-uploads all of it. Proposed fix: save the pending index on the
stop path once both writers are joined (the packs are complete and written, so indexing them
is safe though no snapshot follows), or reword the docs to say the entry is recorded in memory
only. (repo-pipeline)

## DEF-007 - The Rabin chunker shrinks its read buffer for good after one short read

`ChunkIter::next` refills with `self.reader.read(&mut self.buf[..])` and then
`self.buf.truncate(size)`, and never grows the buffer back. After any read returning fewer than
4 KiB (pipes, network or filter readers, any `Read` with short counts), every later read for
the rest of the file is at most that size; one 1-byte read degrades the file to 1-byte `read`
calls.

Claim broken: `rabin::constants::BUF_SIZE` ("Buffer size used for reading"). Correctness is
unaffected, but throughput can collapse for readers that return partial reads. Proposed fix:
track a separate `filled` length, or `buf.resize(BUF_SIZE, 0)` before each read. Inherited from
upstream rustic. The hunter adds that the 4 KiB size is itself small for a byte-at-a-time loop
fed by VSS reads and worth a measurement. (repo-pipeline)

## DEF-008 - A file entry without a reader is swallowed as a per-file source error

`FileArchiver::process` builds an internal "Backup traversal did not provide a reader" error
for a `NodeType::File` entry with `open == None`, with `ErrorKind::Internal` and
`ask_report()`, but returns it through `?` as `FileError::Source`. `walk` counts that in
`error_count` and drops the file, so a walk-contract violation is handled like an unreadable
file: the backup succeeds with the file missing and only an error count.

Claim broken: the archiver's stance in the README (a walk that closes a directory it never
opened stops the backup with an internal error instead of dropping the entry) and the error's
own kind. Proposed fix: send it to `cancel.fail` like the directory-close case, or let the
source contract allow `None` and store an empty file. Latent: hodd-source never emits a file
with `open: None` today. (repo-pipeline)

## DEF-009 - A missing ctime (or mtime) on either side counts as a match

`Parent::is_parent` computes `match_ctime = ignore_ctime ||
p_meta.ctime.zip(meta.ctime).is_none_or(eq)`, so when the source omits ctime (hodd-source drops
out-of-range timestamps with a note) or the parent node has none, ctime silently stops being
compared. Device id, by contrast, forces a reread on a gap. `mtime` has the same shape through
`Option` equality, where two `None`s compare equal.

Claims broken: the `is_parent` doc ("type, size, mtime, device id, and ctime and inode unless
ignored") and the device-id doc's own reasoning that a zero on one side is a gap, not a match.
Low impact. Proposed fix: make a one-sided `None` a mismatch, or document the wildcard as for
inode. (repo-pipeline)

## DEF-010 - Parent tree reads run inside the ordered_map input lock

`Parent::process`, including parent tree reads from the backend, runs inside the
`ordered_map` input lock, so every parent tree read stalls all file readers. On a slow NAS this
serialises the start of every directory. The hunter suggests prefetching parent trees in their
own stage. Not a claim break. (repo-pipeline)

## DEF-011 - Locks held across I/O: the indexer upload, the packer and the cache fill

The pipeline hunt reports that `Indexer::save` uploads the index file while holding the shared
indexer's write lock, blocking both pack writers for the duration of the upload. Not a claim
break, a throughput observation.

The earlier hygiene account of the same mechanism, moved here: `SharedIndexer::add` takes the
write lock and `Indexer::add` calls `save()` (a full index upload) inside it, so the other pack
writer blocks for the upload and a slow NAS stalls both; `finalize` does likewise. The
compression consumer holds `raw_packer.write()` across `save()`, which blocks on the
`sync_channel(1)` to the writer while the early-skip filter waits on `raw_packer.read()`; the
pack is also hashed under that lock. `CachedBackend` holds the per-id `KeyedLock` across the
whole store read, including REST retries and backoff, so a stalled fill blocks a remove of the
same pack. Proposed there: take the full `IndexFile` or pack out under the lock and upload or
send after releasing; give the filter its own copy of admitted ids; document `KeyedLock` as
held across network I/O. That entry's recommendation was to fix the indexer and packer locks
and measure with the pipeline bench, and to treat the `KeyedLock` part as a doc comment only.
(repo-pipeline; earlier hygiene: pipeline, storage)

## DEF-012 - Progress is finished only on success

`p.finish()` is called only on the success path of `Archiver::run`; a failed backup leaves the
progress open. Cosmetic, and dependent on the progress implementation. (repo-pipeline)

## DEF-013 - The pack size ceiling is far above what restic writes

`PackSizeLimit::MAX` (4076 MiB) is far above what stock restic writes (its `--pack-size` caps
at 128 MiB). restic reads larger packs, but `restic check --read-data` and prune repacking hold
whole packs in memory, so a config that grows packs to GiB sizes is legal for hodd and painful
for restic. Not a format break. (repo-pipeline)

## DEF-014 - The hodd-verify README names the wrong scratch location

`tools/hodd-verify/README.md` says scratch repositories live under `target/verify` and are
removed after each case. `supervise` takes its scratch from `hodd_test_fixture::TestDir::new()`,
rooted at `OUT_DIR.ancestors().nth(3)/fixtures/<pid>-<n>`, which resolves to
`target/<profile>/fixtures/...`; nothing creates `target/verify`. The code is right and the
README wrong. The removal half is accurate: the parent owns the `TestDir`, so a watchdog kill of
the child still cleans up. A SIGKILL of the parent leaves the directory, but nothing claims
otherwise. Proposed fix: describe the location as the shared fixture scratch directory.
(repo-verify)

The earlier hygiene account (errors with the wrong kind, stale doctrine and stale docs) carried
the same README line and adds that the README also asks for Python 3.11 although the verifier
never runs the generator's `preflight`. (tooling)

The 2026-12-13 verification hunt adds: the same README line, with the code right and the README
stale; reword to "under the build directory's fixtures folder". The hunter adds that the word
"parity" in the README title is also misleading, since the tool compares hodd-repo with
hodd-repo. (repo-verify)

## DEF-015 - The verifier cannot see restic-format divergence

Claim at stake: the central "restorable by stock restic" contract that the verify scope is
framed around. `Fixture::verify` and `check_tree` build the expected tree with hodd-repo's own
`Tree::serialize`, read it back with hodd-repo's own `Tree::from_backend`, and compare blobs
decrypted by hodd-repo's own `read_first`. Node metadata comes from the fixture and reaches the
archiver unchanged (`Source::entries` hands over `entry.node`), so the only thing checked is
how the pipeline routes that node. A serialization change that breaks restic compatibility
(field order, `generic_attributes` placement, time format, compression framing) passes every
verifier case, because both sides of the comparison move together. The README's own claims
(it constructs expected trees and compares the sets of indexed ids) are true; it is just not a
restorability check, and nothing in the scope invokes restic.

The restorability proof lives entirely in `crates/hodd/tests/rest_server.rs` (`restic check
--read-data`, `ls`, `restore`), which covers only the happy path. None of the verifier's fault
and recovery cases (the repository after a failed backup, after a panic, after a skipped source
error, an incremental run with a parent) is ever shown to stock restic. The hunter names that as
the real gap. Proposed fix: an optional per-case "restic check --read-data plus restore-compare"
step in the verifier when `interop-bin/` is present. (repo-verify)

The 2026-12-13 design hunt adds: the name promises the central invariant while the code checks
internal consistency. `tools/hodd-verify/README.md` is titled "Backup pipeline parity", the
repository password is "disposable parity verifier password", and the error text says "the
parity verifier", so a reader believes the faulty-run repositories are proven restorable; the
oracle and the system under test share the serializer, the node model, the index reader
(`GlobalIndex`, `storage::read_index` over `DecryptReadBackend::stream_all`) and the crypto, so a
bug in `Node`'s JSON shape, tree ordering or pack framing passes on both sides. The repositories
most likely to be subtly wrong (after a cancelled pack write, a skipped file, an incremental
reusing a parent, a dropped packer, a successful backup after a failed one) are exactly the ones
that never meet restic. Proposed shape: split the two questions. Pipeline behaviour (cancel, first
cause, no snapshot after failure, thread joins, ordering under a slow head, the open set of an
incremental) is what verify does now and should be renamed to say so (fault cases, not parity).
Restorability gets one reusable oracle ("given a repository directory and password, run `restic
check --read-data`, `restic restore` the latest snapshot, and diff against the expected tree"),
living next to the interop test machinery (probably in `hodd-test-fixture` or a new test-support
crate) and applied to every repository a fault case leaves behind when `interop-bin/` is present;
the fixture already knows the expected plaintext and metadata, so the diff is cheap. The in-crate
structural comparison is still worth keeping, since it pins exact blob-id sets restic will not
report, but it should be described as what it is. Reach: a README rename, a shared oracle
helper, one call per case. (repo-verify)

The 2026-12-13 verification hunt adds, from three scopes. Repo-verify: the README claims the
tool constructs expected trees from fixture metadata and plaintext and reads back the published
snapshots, trees and data; the expected tree comes from production `Node::new_node`,
`Tree::serialize` and `hash`, and the comparison reads through production `DecryptBackend`,
`GlobalIndex`, `read_first`, `Tree::from_backend` and `IndexFile` parsing, so drift of node JSON
field naming, tree serialization, pack header layout or index encoding away from restic moves
writer and checker together and every case passes. Two machines sit side by side and neither
proves the contract alone: the verifier checks a lot (dedup, incremental reuse, failure recovery,
thread leaks, first-cause errors) but never meets restic, and the interop test meets restic with
a two-file repository. The hunter's structural move is to merge them: every verifier case ends
with stock `restic check --read-data` and a stock `restic restore` of its repository (dedup,
2048-file incrementals, a clean backup after a failed one, leftover packs from injected write
failures), keeping the structural checks (blob-set equality, opens, summaries, threads), needing
no second decoder, and the merged tool joins `brokkr check` on Linux x86_64. Repo-pipeline: the
same mirror (`check_tree` with production `Node`, `Tree::serialize`, `hash`, `Tree::from_backend`,
`DecryptBackend`, `IndexCollector`) proves "hodd-repo reads back what hodd-repo wrote, with the
tree id hodd-repo would compute", not restic compatibility; run `restic check --read-data` and
`restic ls --json` against each case's repository with the binaries already in `interop-bin/`.
Repo-storage: tools/hodd-verify is the largest data-shape exerciser in the repository and never
invokes restic; its README does not claim restic compatibility, so no doc is wrong, but it is the
natural place for a final `restic check --read-data` per case, which would also cure the thin
interop input. (repo-verify, repo-pipeline, repo-storage)

## DEF-016 - The post-failure check passes with orphaned or duplicate packs

Claims at stake: the hodd-verify README ("verifies a subsequent backup in the affected
repository") and the archiver and packer doc's promise that a failed backup's dropped packer
writes no queued pack. `verify()` compares `locations.keys()`, the set of indexed `(type, id)`,
against the expected set, which misses packs in `data/` that no index references (a failed run
can write a pack and die before indexing it) and the same blob indexed in two packs (the set
collapses them). Only `dropped-packer` lists `FileType::Pack` to prove nothing was published;
`pack-write-failure`, `final-pack-write-failure`, `fatal-source-error`, `worker-panic` and
`pack-writer-panic` check `no_snapshot()` and nothing else. So "after a failed backup the
repository holds no stray packs and the recovery backup duplicates no data" is never asserted,
though the packer doc claims the first half. Orphan packs are legal in restic (prune cleans
them), so this is a test-strength gap against the documented abort behaviour, not a format
break. (repo-verify)

The 2026-12-13 verification hunt adds: `verify` asserts the indexed blob set equals the expected
set and never looks at unindexed packs left in `data/` after an injected write failure, and
`no_snapshot` checks only snapshots. Whether stock restic `check` accepts such a repository is
exactly what a per-case restic check would answer. (repo-verify)

## DEF-017 - The pipeline bench cancel scenario accepts a lost failure

Claim at stake: `run_pipeline`'s doc says it errors if the requested cancellation gate is never
reached, and the bench exists to measure the cancellation path. In `Scenario::Cancel` the
`outcome` is discarded and only `cancel_gate_reached` is checked. If the archive returned `Ok`
after the sink returned `INJECTED_FAILURE` (the writer's failure swallowed), the bench would
publish a normal-looking timing record with `cancel.request_to_*` filled in. It also never
checks that the error is the injected one rather than, for example, `Stopped`. Proposed fix:
`ensure!(outcome.is_err_and(|e| e.to_string().contains(INJECTED_FAILURE)))`. (repo-verify)

The 2026-12-13 verification hunt adds: the same finding, that `Scenario::Cancel` discards the
archive `outcome` and checks only `cancel_gate_reached`, so an archiver that swallowed the
injected failure and returned a snapshot would report success with plausible timings; assert the
outcome is `Err` with the injected cause. (repo-verify)

## DEF-018 - pack_queue_per_writer is a hard-coded literal in the bench report

Claim at stake: the report field's name asserts a property of the production packer.
`run_pipeline` emits a literal `1`; the real value is the `1` passed to `Actor::new` in
`blob/packer.rs`. `edges::writer_backlogged` bakes it in too through its `>= 2` threshold (one
in the channel plus one blocked sender). If the packer queue length changes, the bench keeps
reporting `1` and the cancel gate's meaning silently changes. Proposed fix: expose the constant
from the packer and use it in both places. (repo-verify)

The earlier hygiene account of the pipeline memory budget recorded the same thing: the writer
queue length `1` is a bare argument, restated as a literal in the bench report, and the bench's
cancel gate `>= 2` depends on it; it proposed naming it `PACK_WRITER_QUEUE` and having the
bench read it. (pipeline, tooling)

## DEF-019 - The hodd-repo README overstates what the pipeline bench drives

`crates/hodd-repo/README.md` says a synthetic source and a counting backend drive the
production archive path. `run_pipeline` calls `Archiver::new(...).archive(...)` directly with a
hand-made `ConfigFile`, an empty `GlobalIndex` and `Parent::new(..., None, ...)`, bypassing
`Repository::archive` and `commands::backup::archive`: no repository open, index loading,
parent selection or the backup command's finalization. The backup bench (`benches/backup`)
covers the full CLI path, so nothing is unmeasured, but the sentence reads as if the pipeline
bench uses production's entry point. Proposed fix: say "the production archiver and packers",
as `run_pipeline`'s own doc does. (repo-verify)

## DEF-020 - The guidance placeholder test does not reach tools or test directories

`guidance_placeholders_have_context` scans only `crates/*/src`; `tools/hodd-verify`,
`tools/vss-bindgen` and every `crates/*/tests` directory are out of its reach. Its module doc
names no scope, so the hunter does not call it a defect, but errors built in `tools/` go
unchecked. (repo-verify)

## DEF-021 - quoted_len mis-tokenizes raw byte strings

`quoted_len` treats `br"..."` as the identifier `br` followed by a cooked string, so a raw byte
string containing `\"` would mis-tokenize and could shift call boundaries. An edge case today.
(repo-verify)

## DEF-022 - A pack-write-failure gate timeout gives the wrong diagnostic

`pack-write-failure` gates file 16's first read on a pack write. On timeout the reader returns
an `io::Error`, which the archiver treats as a skippable source error rather than a harness
failure. The case still fails, through `check_gates`, but the diagnostic reads "failure did not
occur on the first in-walk pack write" instead of the clearer gate-timeout message.
(repo-verify)

## DEF-023 - check_failure's bound for pack-write-failure proves almost nothing

`check_failure` bounds `pack-write-failure` with `opens.len() < count`, which passes even if
127 of 128 files were opened after the failure. It does not prove the promise in
`Archiver::archive`'s doc that no source entry is pulled after the stop is seen. A bound tied to
readers plus readahead would. (repo-verify)

The 2026-12-13 design hunt adds: the bench's `after_request` counters measure exactly how much
work continued after the failure, so with one observer seam shared by verifier and bench (the
instrumentation entry in `hygiene.md`) the verifier could assert a real bound. (repo-verify)

## DEF-024 - Harness::archive resumes an unexpected panic with the fault still armed

`Harness::archive` resumes a panic with an unexpected payload while `ACTIVE` is still set and
the store still armed. Harmless because the child process dies, but any future in-process reuse
would inherit an armed fault. (repo-verify)

## DEF-025 - Fixture::walk takes metadata from the manifest, not from stat

`Fixture::walk` takes all directory and file metadata from `fixture.json` instead of `stat`.
That matches the generator today, but a generator change to modes or mtimes not reflected in
the manifest would go unnoticed, because the verifier feeds those same nodes to the archiver.
(repo-verify)

The 2026-12-13 verification hunt adds: node metadata in the verifier is tautological. Its
`Source` hands the archiver the very `Node` values `Fixture::walk` built from `fixture.json`, and
`check_tree` expects those same nodes back; the verifier never touches hodd-source and never
stats anything. Mode, mtime and size go from the manifest back to the manifest; owner, ctime,
inode, ACLs and `generic_attributes` are never set, so never checked. It proves the archiver does
not mangle nodes it is handed, nothing about metadata capture; fine for a pipeline-ordering tool,
but the README's "parity" framing suggests more. (repo-verify)

## DEF-026 - Unix setuid, setgid and sticky bits are stored as raw octal, not Go FileMode bits

In `sys/unix.rs` `lstat`, `let perm = m.mode() & 0o7777;` and then `mode: go_type | perm`. Go's
`FileMode` gives bits 9 to 11 (`0o7000`) no meaning; Go maps `S_ISUID` to `ModeSetuid` (`1 <<
23`), `S_ISGID` to `ModeSetgid` (`1 << 22`) and `S_ISVTX` to `ModeSticky` (`1 << 20`). restic
stores `fi.Mode()`, so a setuid binary that is `0o4755` in POSIX terms is `ModeSetuid | 0o755`
in a restic node, while hodd writes `0o4755` as a raw number. On restore restic calls
`os.Chmod(path, mode)`, and Go's `syscallMode` keeps only `Perm()` (`0o777`) plus the three Go
flag bits, so hodd's raw `0o4000`, `0o2000` and `0o1000` are dropped silently:

- setuid and setgid executables restore without the bits;
- sticky directories (shared `/tmp`-like ones) restore without the sticky bit;
- setgid directories lose group inheritance;
- `restic ls -l` and `restic diff` show modes that differ from a stock restic snapshot of the
  same tree.

Claims broken: `mode.rs` ("Go `os.FileMode` encoding, as restic stores `mode`"), `Stat::mode`'s
doc (Go `os.FileMode` encoding), and the restorable-by-stock-restic contract. Only Linux runs are
affected (the Windows mode is synthesized), but Linux runs are described as supported. Proposed
fix: translate the three bits into Go's flags, mask `perm` to `0o777`, and add a test with a
setuid file and a sticky directory checked against restic's encoding; the interop test could
prove it end to end with `restic restore`. The hunter ranks it the most severe in its scope.
(source)

## DEF-027 - A crossed mount folder is recorded with the target volume root's metadata

In `source.rs` `ShadowWalk::mount`, for `Resolved::Read(read)` the node's `Stat` is replaced by
`self.stat(&original, read, None)`, a stat of the mapped shadow volume's root, and `dir()` emits
that as the node at the mount folder's original path. So the node at `C:\Data\M` carries another
object's metadata:

- the `windows.file_attributes` of a volume root, which normally include `HIDDEN | SYSTEM` (0x16
  on a root); stock restic passes the mask to `SetFileAttributes` on restore, so the restored `M`
  becomes a hidden system folder;
- the target root's `windows.security_descriptor` (DACL and owner) instead of the mount
  folder's, so a restore puts the volume root's ACL on `M`;
- the target root's `windows.creation_time`, mtime and ctime.

The blocked branch (`st.blocked_mount()`) keeps the mount folder's own stat, but that stat was
taken as a `MountPoint`, so `stat_full` read no SD and no EAs for it (`with_sd` excludes
`MountPoint`); a blocked mount restores as an ordinary directory with only an inherited ACL.

Claims broken: the walker module doc (it switches volumes while retaining the original paths,
attaches Windows metadata from the handles it opened, and encodes it exactly as restic does),
and "Windows ACLs" in the project description (a directory node should carry its own ACL).
Proposed fix: always build the node from the mount folder's own handle and read its SD and EAs
even when it is a mount point emitted as a directory; use the target volume's root only as the
place to list from, identity-checked as now. (source)

## DEF-028 - FilesNotToBackup wildcards without /s prune whole subdirectory trees

`fntb.rs` `entry_to_globs` maps `dir\*.tmp` to `dir\*.tmp` ("`*` does not cross a separator")
and `dir\*` or `dir\*.*` without `/s` to `dir\*`, and its module doc says only `/s` means "and in
all subdirectories"; the Microsoft semantics it cites describe file names in that directory. But
the walker runs `is_excluded` on directories as well as files (`ShadowWalk::visit`) and never
descends an excluded directory. So the glob also matches directories directly in `dir`: `dir\*`
without `/s` removes every subdirectory of `dir` and everything below, exactly the recursive
exclusion `/s` is supposed to opt into. Likewise `dir\*.tmp` prunes a subdirectory named `x.tmp`
with its subtree, and the `/s` form `dir\**\*.tmp` prunes every directory below whose name ends
in `.tmp`. `$UserProfile$` entries, expanding to every profile, carry the same effect.

User globs are consistent with `excludes.rs` ("The walker prunes excluded directories"); the
contradiction is only with the FilesNotToBackup mapping, whose source has file-name-only
semantics. Proposed fix: a "files only" flag on globs (carried from FilesNotToBackup, arguably for
user globs too) that the walker checks only for non-directory entries; or emit directory-safe
patterns and test against a tree with both a file and a subdirectory matching the wildcard.
(source)

## DEF-029 - A root that is a junction or symlink is silently backed up as a link

In `source.rs`, `root` then `visit` then `visit_stat` with `is_root = true`: `Kind::MountPoint`
skips resolution (`!is_root && ...`), so a non-volume junction falls through to
`(NodeType::from_link(target), None)` with no note. A `Kind::Symlink` root (Linux, or a Windows
symlink root under live reads) is likewise recorded as just a link. A configured root such as
`D:\Shares\Timpex -> E:\Timpex` yields a snapshot with one symlink node and zero errors: the run
reports success having backed up none of the data. Only a volume mount gets even a
`BlockedMount` warning.

Claim broken: the walker's own rule for roots, stated twice in `visit_stat`: an explicit root
that cannot be listed is not a backup of it (`OpaqueDir`), and an explicit root whose content is
not read is not a backup of it (`MetadataOnly`); both are entry errors. The comment in `root()`
assumes VSS discovery refuses reparse-point roots, which covers `vss = required` but not live
reads (`vss = off`, the `preferred` fallback, `--no-vss`) or Linux. Proposed fix: make a link root
an entry error like the other unread-root cases, or, if following a root link is wanted, resolve
it explicitly and document it. (source)

## DEF-030 - Windows-shaped roots are accepted on Linux and walked as relative paths

In `roots.rs` `parse_one`, under `RootGrammar::WindowsOrUnix` any string not starting with `/`
goes through `hodd_vss::path::parse`, which yields `PathBuf::from("C:\\data")`, on Linux a
relative single-component path. `ShadowWalk::root` validates the drive prefix only under
`#[cfg(windows)]`, and `LiveResolver` returns the path unchanged off Windows. On Linux,
`C:\data` is then either stat'ed relative to the worker's cwd (backing up whatever is there under
a relative snapshot path) or fails as NotFound; either way it is not rejected at config time.
`original.parent()` of `C:\` on Linux is `Some("")`, so the volume-root branch is not taken
either.

Claim broken: the `roots.rs` doc ("Off Windows, absolute Unix paths are also accepted so the
walker can be tested on Linux") and `parse_roots` presenting its result as validated roots.
Proposed fix: on a non-Windows host, reject Windows-shaped roots in `parse_roots`, or convert
nothing and require `/`. (source)

## DEF-031 - PrefixResolver::block is a trap for tools that ask the resolver directly

`PrefixResolver::block`'s doc says a block on an ordinary directory has no effect there. That is
true of the walker, but `check-config`-style tooling asking the resolver directly would see a
block the walk ignores. Not a defect today, just a trap. (source)

## DEF-032 - An exclude glob with a trailing separator silently never matches

`D:\Timpex\Temp\` normalises to `d:/timpex/temp/`, whose final literal is `/`, and no walked path
ends in `/`, so the exclude is silently a no-op; `check-config` shows it compiled. Consistent
with globset, but nothing warns. The hunter calls it a usability gap, not a defect against a
stated claim. (source)

## DEF-033 - The Windows EA read stops at 1 MiB

`extended_attributes` stops doubling its buffer at 1 MiB and then turns
`STATUS_BUFFER_OVERFLOW` into an error. NTFS caps EAs at 64 KiB, so this is unreachable on NTFS;
on ReFS or another filesystem it is a warning, not silent loss. The hunter considers it fine as
is. (source)

## DEF-034 - Walker frames hold each ancestor's whole sorted listing

As documented, each active ancestor `Frame` keeps its whole sorted listing, so a single directory
with millions of entries is held fully in memory, twice over during the sort. The source hunter
notes this is documented as a choice, not a defect. (source)

The earlier hygiene account (growth bounded only by the input) listed the same thing: hodd-source
frames hold each active ancestor's whole sorted listing; its proposal for that list was caps
with a counted overflow. (pipeline, operator, repocore, source, vss, storage, tooling)

## DEF-035 - Parent matching across a reparse-class change depends on unproven filter bytes

A file that moves between `File` and `FilterFile` (for example when dedup optimises it) keeps
its size and mtime and is matched to the parent's content. That is correct because the logical
bytes are the same, but it depends on the filter serving identical bytes, which `sys/windows.rs`
calls unproven until run on Windows. (source)

## DEF-036 - complete() can signal AbortBackup after a repository commit while status says completed

The supervisor's `release_vss` (`crates/hodd/src/supervisor.rs`) `mem::forget`s the set instead
of dropping it because `SnapshotSet::drop` would signal AbortBackup, "the wrong operation after a
repository commit". But `worker::complete` (`crates/hodd-vss/src/win/worker.rs`) takes the abort
path after the caller committed in two cases:

- `run_async` returns `Err` before the initiating call, which is what happens when the deadline
  has already passed (`Budget::phase_deadline` returns `Timeout`). hodd's `vss::release`
  documents and tests this on purpose (a completion handed an expired deadline skips
  BackupComplete but still releases the set). The supervisor passes `Some(self.deadline())`, the
  max-runtime deadline, so any backup that commits close to max-runtime gets AbortBackup, not
  BackupComplete.
- BackupComplete's async status is a definite failure or cancellation.

In both cases `release_vss` still records `VssRelease::Completed`, because it decides from
`committed`, not from what the worker did; only a generic warning (`Finished.ok == false`)
reaches diagnostics. Writers (SQL Writer with a COPY backup, for example) are told the backup was
aborted while status.json says the release completed.

The code and comments disagree with each other. Either AbortBackup after a commit is acceptable
(then the supervisor comment and the `mem::forget` reasoning are wrong and should say process
exit and abort are equivalent here), or it is not (then `complete` must never abort and should
only delete and release on these paths). Either way, the status value should come from the
`Completion` (the notify result) rather than `committed`, for example a distinct "aborted after
commit" or "completion not delivered" value. (vss)

## DEF-037 - native_only does not reject x64 emulation on ARM64

The comment on `native_only` (`worker.rs`) says it rejects all emulation, including x64 on
ARM64. The code rejects only when `IsWow64Process2` reports a non-`UNKNOWN` process machine,
the WOW64 case (32-bit on 64-bit). An x64 process emulated on ARM64 is not WOW64:
`IsWow64Process2` returns `IMAGE_FILE_MACHINE_UNKNOWN` for `pProcessMachine` and
`IMAGE_FILE_MACHINE_ARM64` for `pNativeMachine`, and the `native` value is read and ignored. So
an x64 hodd on ARM64 Windows passes and runs the VSS requester emulated. Proposed fix: compare
`native` against the machine the binary was built for (AMD64 for x86_64, ARM64 for aarch64) and
fail with `NotNative` on mismatch; or, if emulation is acceptable, drop the claim. The hunter
judges the code the likelier wrong side, since the comment states a project requirement. (vss)

## DEF-038 - A mount below a directory whose name parse rejects is never crossed

Claims broken: `MountPolicy::Include` (the default, which hodd uses) promises that volumes
mounted below a source root are snapshotted and read through the shadow; the comment on
`RESERVED` in `crates/hodd-vss/src/path.rs` says source opens use `\\?\` and shadow results use
GLOBALROOT, which bypass Win32's DOS-device path parsing, implying such names are harmless.

The walker (`crates/hodd-source/src/source.rs`) calls the resolver at every mount point with the
original path built from enumerated names. `ShadowMap::resolve` starts with `parse()`, which
rejects components that are legal on NTFS and occur on disk: `aux.c`, `con.txt`, `com1.log`,
`nul` stems, and names with a trailing dot or space (creatable through `\\?\`). For a mount point
at or below such a directory, `resolve` returns `PathError`, the `ShadowMap` resolver in
`crates/hodd-source/src/resolve.rs` maps it to `Blocked { at_entry: false }`, and the walker
records the mount folder as a link. The mounted volume, though planned, added to the set,
snapshotted and verified by `verify_edges`, is not read; the only trace is the "path not
resolvable" reason on that entry.

Failing a whole configured root whose path contains such a component is a reasonable refusal at
config time; for walker paths it is not, since the resolver only needs to split on `\` and
compare components and never hands the string to Win32 parsing. Proposed fix: a lenient split for
the walker-path entry into `resolve` (drive prefix, `\`-separated non-empty components, no `.` or
`..`), keeping strict `parse` for configured roots only. (vss)

## DEF-039 - The writer inventory silently skips a writer whose metadata pointer is null

`status::inventory` `continue`s when `GetWriterMetadata` succeeds but returns no
`IVssExamineWriterMetadata`. Under `strict` that writer vanishes from the inventory, so its later
absence from a phase status is never reported as `MissingInstance`. A null out pointer on S_OK is
unlikely, but skipping without a finding is the quiet direction; treating it as a `Com` error
(E_POINTER) would match how `run_async` handles a missing `IVssAsync`. (vss)

## DEF-040 - Cleanup issues of a retried VSS attempt may never be reported

`retry::run` retries after an attempt whose teardown left `CleanupIssue`s (a partial
`DeleteSnapshots`, for example). The issues travel inside `prior_failures`, which hodd renders
with `Display` only ("VSS attempt failed and was retried: {e}"). If `Error`'s `Display` omits
`cleanup`, a leftover shadow from an earlier attempt goes unreported while the set is alive. The
hunter asks for `Error`'s `Display` to be checked and either to include cleanup or to report it
separately. (vss)

## DEF-041 - Post-complete writer statuses are rarely seen near the deadline

In `complete`, `Budget::until(deadline)` sets the per-phase limit equal to the whole budget, so a
slow BackupComplete can consume all of it and the following writer-status gather is then always
`Unavailable`. This matches the documented "both share the remaining time", so the hunter does
not call it a defect, but post-complete writer statuses are rarely seen near the deadline. (vss)

## DEF-042 - no-start-after does not keep a backup out of the prune window

README, Maintenance: `restic forget --prune` must never run while a backup does; prune only inside
the maintenance window, and `no-start-after` keeps hodd from starting during that window. The
README config pairs `max-runtime = "6h"` with `no-start-after = "04:00-07:00"  # the prune
window`.

`backup_inner` compares only the wall clock at lock time against the window
(`TimeWindow::contains(hour, minute)`); nothing relates the window to `max-runtime`, in
`Config::parse` or at admission. A run admitted at 03:59 (a manual run, a delayed task, or the
22:00 task with `max-runtime` raised past 6h) runs until 09:59 at most, overlapping the whole
prune window. That is the concurrent prune the README calls unsafe, with no repository locks to
catch it: prune can delete packs the running backup's index still refers to, and the snapshot it
then commits would reference deleted data, not restorable by stock restic.

The README sentence is literally true but the safety property it is offered for does not hold.
Either admission should refuse when `now + max-runtime` (plus the task margin) reaches into the
window, or the worker's deadline should be clamped to the window start; or the README must stop
presenting `no-start-after` as the prune guard. The hunter thinks the code should change, since
the window is configured for this purpose and the config holds everything needed to enforce it.
(binary-control)

## DEF-043 - always-after hooks do not always run

The phase name `always-after` (`HookWhen::AlwaysAfter`, `hooks::phase`) is the user-facing
contract, but the hooks are skipped when the run is interrupted (`finish` skips all after hooks on
`Exit::Interrupted`, and `run_hooks` skips any not yet started once `interrupt::requested()`), on
the task time-limit refusal (`run.publish` bypasses `finish`), and when the journal `started`
append fails (`publish_status` directly). The interrupt case matters most: the README's SQL hook
stages `COPY_ONLY` backups in a before-snapshot hook, and an operator would clean the stage in an
`always-after` hook, so a Ctrl-C or console close after the before-snapshot hook leaves the stage
behind. `interrupt.rs` documents "stops further hooks", so code and module doc agree; the phase
name is the wrong side. Proposed fix: rename the phase (for example `after`) and document the skip
cases, or run it on interrupt within the existing close grace. A refused run having run no
before hooks is a defensible skip; the interrupted one is not. (binary-control)

## DEF-044 - A before-snapshot hook cut off by the run deadline exits 21 instead of 20

`exit.rs` defines `Timeout` as "Deadline hit" and `HookAbort` as "A hook with on-failure = abort
failed". `run_hooks` caps a before-snapshot hook at `soft_deadline - now` (`hooks::run` uses
`hook.timeout.min(budget)`). When the cap is the run budget rather than the hook's own `timeout`,
the hook is killed with "timed out after ..." and recorded as a hook failure, so an `on-failure =
"abort"` hook ends the run with `Exit::HookAbort` (21). With no budget left it fails with "no
time left to start hook", also 21. The run's deadline was hit, so the exit should be `Timeout`
(20) through `deadline_before("before-snapshot hooks")`. Monitoring that tells 20 from 21 (run
too long versus hook broken) is told the wrong thing. Proposed fix: `hooks::run` reports which
bound stopped it. (binary-control)

## DEF-045 - --dry-run runs hooks and creates VSS for real

README: "`backup --dry-run`   # read everything, write nothing"; `cli.rs`: "Read and chunk
everything, write nothing to the repository". `main` runs every `before-snapshot` hook unchanged
in a dry run (so the README's SQL hook writes real COPY_ONLY backups of every database to the
stage), creates a VSS set with writer coordination (writers freeze I/O), and `finish` runs
`always-after` hooks with `HODD_RESULT=ok`. Hooks get no sign it is a dry run (no `HODD_DRY_RUN`;
phase and result identical to a real run). The CLI wording ("to the repository") is accurate; the
README's "write nothing" is not. Either the README says hooks and VSS run for real, or hooks are
told (an env var) or skipped; the hunter leans towards telling the hook, since the dry run is
meant to prove the whole pipeline. Related: a dry run overwrites `status.json` as the last run
and binds an unbound journal to the repository (`check_binding` then `Journal::bind`), both
writes. (binary-control)

The 2026-12-13 design hunt adds: on a SQL host `backup --dry-run` takes real COPY_ONLY backups of
every database and rewrites the stage; either the hook phase should be skipped or the README should
say hooks run. (windows-scripts)

## DEF-046 - after-success runs on runs that did not succeed

`finish` runs `AfterSuccess` whenever `self.commit == Commit::Committed`, which includes
`Exit::Partial` (source errors, missing manifest artifacts), `Exit::Timeout` (worker committed,
then was stopped before its result) and a worker `fatal` after commit (exit 3); `HODD_RESULT` then
says `partial` or `timeout`. Hooks that act on success (truncating SQL logs, deleting the stage)
act after a snapshot whose artifact check failed: with `manifest = true` the snapshot may be
missing exactly the SQL backups the hook then deletes. Claim broken: the phase name
`after-success`. Proposed fix: rename it (`after-commit`) or gate on `Exit::Ok`.
(binary-control)

## DEF-047 - manifest = true with on-failure = warn yields a complete run without any artifact check

`HookConfig::manifest` in `config.rs` says it requires a manifest for this run at
`HODD_MANIFEST`, and the README presents the manifest as what lets hodd verify the SQL backups
are in the snapshot. If such a hook fails, or succeeds but writes no or an invalid manifest,
`hooks::run` returns `ok: false` with no artifacts; `run_hooks` downgrades it to a warning, the
job carries no artifacts, the `r.artifacts.len() != self.artifacts.len()` check passes trivially,
and the run is `Exit::Ok` with `Quality::Complete`. `status --max-age` then counts it as a
complete backup. Proposed fix: a required manifest that is missing makes quality at least
`partial`, independent of whether the hook aborts the run. (binary-control)

## DEF-048 - Refusals before status reach neither status.json nor the event log

Claims broken: `StatusConfig::event_log` in `config.rs` ("Windows event log entry per run") and
the README ("Details of each run are in status.json and the Application event log"). A run refused
by the held run lock (exit 11), by the maintenance window (exit 1), or by a lock or run-id failure
writes neither status nor an event, deliberately per the comment in `backup_inner`. On a
scheduled box the only trace that tonight's backup refused to start because the window check
fired is Task Scheduler's last-result code. The control hunter calls the code's intent clear and
defensible (do not clobber the last status) and the "per run" doc claim the wrong side; at
minimum the event log, append-only and clobbering nothing, could take a line for refusals.
(binary-control)

The earlier hygiene account of the same mechanism, moved here: a held run lock (exit 11), a
`no-start-after` refusal, a config parse failure, a run id generation failure, and IO errors
creating or syncing the state directory all return before any status write or event. For a broken
state directory that means a server silently stops backing up while status keeps reporting the
last success, and with `event-log = true` the Application log is silent on exactly those nights.
Proposed there: a pre-run failure path that writes the event (it needs no state directory) and a
minimal status when the status directory is writable; enforce with an e2e test using an
unwritable state directory. Its recommendation was to fix, noting the item is already in
`todo.md` ("emit an event for refusals") and that the hunt added the broken state directory case.
(binary-control; earlier hygiene: supervisor, operator)

The 2026-12-13 design hunt adds: a run refused at admission still rewrites `status.json` with
the previous `last_success` carried over through the journal, so freshness keeps working; a run
that never gets that far (for example the config fails to load in the task) writes no status and
no event, and only `status --max-age` notices, and only once the window lapses. The `eventlog.rs`
module doc ("Runs that return before publishing status send no event") is true but hides this
case, which deserves a line in the README's monitoring section. (binary-reporting)

## DEF-049 - Huge durations panic the supervisor

`parse_duration` accepts anything that fits in `u64` seconds (`max-runtime =
"100000000000000d"`, for example). `Run::deadline()` computes `self.start +
self.cfg.max_runtime`, which panics on `Instant` overflow, and `task_time_limit_minutes` hands an
absurd number to register-task. `check-config` passes such a config. Claim broken: config
validation (`Config::parse` bails on bad input), meaning a config that parses is one hodd can run.
Low severity. Proposed fix: a bound in `deserialize_positive_duration`, or `checked_add` in
`deadline`. (binary-control)

## DEF-050 - The settle comment on a Ctrl-C reaching the worker is Windows-only

In `interrupt.rs` and `settle`, the comment "A worker killed by the same Ctrl-C (it shares the
console)" holds only on Windows. On Unix `prepare` puts the worker in its own process group, so a
terminal Ctrl-C never reaches it; the supervisor's own kill path stops it. Harmless, but the
reasoning in `settle` is platform-specific without saying so. (binary-control)

## DEF-051 - Three case-folding rules for one filesystem

The control hunter notes that `hooks::within_roots` compares components with `to_lowercase()` on
Windows, while NTFS case-insensitivity uses the volume upcase table, not Unicode lowercase; a few
characters (Turkish dotted and dotless i, final sigma) compare differently. Only a false refusal
is possible (an artifact reported "outside every configured root"), not a false pass.
(binary-control)

The earlier hygiene account of the same mechanism, moved here: excludes fold ASCII only
(`match_key`, `Matcher`, `excluded_by_marker`), root casing uses Unicode
`to_uppercase`/`to_lowercase` per character, hodd-vss path matching folds ASCII, and
`hooks::component_key` lower-cases with Unicode; none is NTFS's upcase table. So an exclude
`D:\<dir>\*` whose directory name begins with a non-ASCII capital (the example given was an
O with stroke) does not exclude the same path spelled with the lower-case letter on Windows
(under-exclusion), excludes fold case on case-sensitive Linux
(over-exclusion), the manifest-within-roots check can disagree with the filesystem for non-ASCII
roots, and hook names are deduplicated case-sensitively (the log collision is in `bugs.md`).
Proposed there: one `fold` owner in hodd-vss and textlint routing. Its recommendation was an owner
decision on Unicode folding, with one owner and the rule chosen once as the cheap step. See also
DEF-069, where admission and lookup use different equivalences. (binary-control; earlier hygiene:
source, operator)

The 2026-12-13 verification hunt adds: `match_key` folds ASCII only, so an exclude pattern with
U+00E9 does not match a name with U+00C9, while NTFS treats the two names as equal; an exclude
written with lower-case accented letters misses the upper-case spelling. The `globset_compatibility`
golden table pins that behaviour as "compatible" (filed as a verification finding); whether it is
acceptable is a product decision. (source)

## DEF-052 - Parent selection and reconciliation disagree about the host

`select_parent` filters on `Some(&s.hostname) == self.host.as_ref()` (`self.host` is `None` only
when the run already failed, which is fine), but `reconcile` matches run tags regardless of host.
A snapshot carrying this state directory's run tag but another host is reconciled as this run's
commit. Only reachable with hand-edited tags. (binary-control)

## DEF-053 - The run's fixed bounds have no home and the task margin is not derived from them

The control hunter notes that `release_vss` documents itself as bounded by `vss-cleanup-timeout`
and the run deadline, and `task_time_limit_minutes`' 30-minute margin assumes every wait ends by
`max-runtime`. After hooks in `finish` are bounded by `deadline()` too, but `HOOK_REAP_TIMEOUT`
(5 s per hook) and `REAP_TIMEOUT` (120 s) come on top. With many after hooks the margin is still
ample, so the hunter reports no defect, only that the margin is a hard-coded constant with no
check. (binary-control)

The earlier hygiene account of the same mechanism, moved here: `REAP_TIMEOUT` 120 s,
`HOOK_REAP_TIMEOUT` 5 s, `BACKSTOP_MARGIN_MINUTES` 30 (function-local), `CLOSE_GRACE` 4 s and
`CLOSE_RESERVE` 1 s (nested module in `platform.rs`), `CLOSE_POLL`, `status::LOCK_WAIT` 5 s,
`LOCK_RETRY`, `FRAME_MAX`, `QUEUE`, `ECHO` (function-local), `MAX_STORED_PARENT_SNAPSHOT`, the
64 KiB and 16 MiB registry buffers, `KEPT_RUN_DIRS`, `COMPACT_SLACK`, `eventlog::MAX_MESSAGE` and
the REST backoff (1 s doubling to 60 s) sit across five or more files. The margin's doc says it
absorbs the reap bounds, but nothing derives it: the hook reap is paid per timed-out hook, the
hook count is configured, and `max-runtime` is measured from after the lock and journal append
while Task Scheduler counts from process start. The reserve has already diverged from what it
covers (the console-close defect in `bugs.md`). Proposed there: a `RunBounds` built once from
config plus the fixed values, held by `Run`, with a `validate()` carrying the cross-checks, and
the task margin computed from it; enforce with a test on `validate()` and textlint against `const
.*: Duration` outside the module. It added that the README and `docs/` list none of the
configurable defaults (`cleanup-budget`, `vss-cleanup-timeout`, REST options, hook timeout and
`on-failure` defaults, `password-format`, `event-log`), and `check-config` prints neither budgets
nor REST options. Its recommendation was to fix the derivation and the reserve, with the
documentation half going with the `check-config --json` item in `todo.md`. (binary-control;
earlier hygiene: supervisor, operator)

## DEF-054 - Windows child handle inheritance is not limited to the three stdio handles

The control hunter: Windows `spawn_in_job` passes `bInheritHandles = 1` without
`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so any handle that happens to be inheritable in the
supervisor at spawn time leaks into the worker or a hook, and hooks run arbitrary operator programs
as SYSTEM. Rust opens handles non-inheritable and `lock_spawn` serialises hodd's own temporaries,
so nothing known leaks today; a handle list would make it a guarantee instead of a convention.
Unproven on Windows either way. (binary-control)

The earlier hygiene account of the same mechanism, moved here: `win::spawn_in_job` duplicates the
stdio handles as inheritable and calls `CreateProcessW(bInheritHandles = TRUE)` without the handle
list. `lock_spawn` serialises hodd's own spawns, but std's `Command::spawn` (in any dependency)
has its own lock, so any other inheritable handle at that moment leaks into the worker and hooks.
A hook that starts a long-lived service holding the worker's stdout write end would make the
supervisor's reader join wait on it. Latent while the supervisor serialises worker and hooks.
Proposed there: add `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` with exactly the three handles (the
attribute list is already built for the job list), after which the lock becomes unnecessary. Its
recommendation was to fix, since it is one more attribute on an existing list and hooks are
operator code. (binary-control; earlier hygiene: supervisor)

## DEF-055 - A status write whose directory sync fails leaves status.json contradicting the exit

`status::write` returns `Err` on `ReplaceError::NotDurable`, that is, after the new status.json
is already in place. `supervisor::publish_status` treats every `Err` as "not written": it turns
`Exit::Ok` into `Exit::Fatal`, pushes "writing status: ..." into `st.errors`, and sends that
amended status to the event log. The file on disk still holds the unamended status: `exit_code:
0`, no error. So status.json says exit 0, the process exited 1, and the event says 1002 with an
error status.json lacks. The two records disagree, and the visible one is stale.

Claim broken: status.json as the record of the run (`status` "Show the last run's status";
README "Details of each run are in status.json and the Application event log"). Proposed fix:
separate "published but not durable" from "not published" in the return type; on the former,
either keep the exit as written (the file is visible and correct) and warn, or rewrite status.json
with the amended exit before reporting. Today the one outcome the function can observe precisely
is collapsed into the generic failure. (binary-reporting)

## DEF-056 - Event log truncation drops the most important error lines first

`eventlog::message` trims an oversized status by popping from the end of `warnings`, then of
`errors` ("Preserve the earliest diagnostics"). But the supervisor appends its summary and fatal
lines last: `Diagnostics::write_status` appends "N more file errors not shown" and "N more warnings
not shown" as the final entries, and `publish_status` appends "run ...: writing status: ..." as
the final error when the status write failed, which is exactly when the event is the only
surviving record. So the first entries removed are the omission counts and the status-write
failure, and the trimmed event carries no marker or count of what was removed.

Claims broken: the `status.rs` module doc (the Application log receives the same report subject to
its size limit; truncation bounds size) and the "give errors priority" comment in `message`, since
it silently loses the errors that explain the exit code. Proposed fix: trim from the middle (keep
the first k and the last entry) or always append an explicit "... K errors trimmed for the event
log" entry; never drop the supervisor's own trailing lines. The hunter's remark on the fallback
notice is recorded with the overflow notice entry in `bugs.md`. (binary-reporting)

## DEF-057 - The --max-age boundary contradicts its help text

`cli.rs` says "Exit 1 unless the last complete backup is younger than this", and the README says
it fails unless a complete backup is under 24h old. `commands::status` returns `Exit::Ok` for `age
<= max`, so a backup exactly `max` old passes. Trivial, but a stated contract. Proposed fix: use
`<`, or reword to "at most". (binary-reporting)

## DEF-058 - rest.rs contradicts itself on what the reqwest timeout covers

`bounded` says the per-request timeout in reqwest also covers reading the body; `read_body` says
the reverse (the client's timeout applies to each read of a blocking body, not to the whole of it
as with `Response::bytes`). The blocking client applies the timeout per read, so `read_body` is
right and `bounded`'s doc is wrong. The code relies on the correct reading (the `BoundedBody`
deadline), so this is a doc defect, but the kind that leads someone to delete the body deadline as
redundant.

A related consequence the docs state but the `Budget` contract arguably does not: `BoundedBody`'s
start is set when the body read begins, after headers arrived, so one request can spend up to its
clamped timeout on headers and again on the body. The supervisor's `Budget` ("give up at
`deadline`") can thus be overrun by roughly one extra clamped timeout per request. The clamp is
recomputed in `RestBackend::timeout()` at body time, which narrows this, but the body window starts
fresh rather than at request send. (binary-reporting)

## DEF-059 - read_partial treats a short clean body as permanent, unlike every other read

`read_partial`'s doc: transport and body errors are retried; a complete reply that breaks the
rules is not. `read_body` turns a body that ends (n == 0) short of `length` into
`Attempt::Refused`, which `retry` never retries, while `read_file_body` and `ListingBody` treat the
same condition as `Attempt::Body`, retried. A short body is not a complete reply but a broken-off
one, so this contradicts the doc and the sibling readers. Low impact (hyper usually reports a
premature close on Content-Length or chunked framing as an error), but where it surfaces the read
fails on the first attempt. (binary-reporting)

## DEF-060 - status --max-age stays green for a repository nobody is backing up to

If the config is pointed at a different repository, every run is refused at the binding check, and
each refused run's status.json still carries `last_success` from the old journal binding (the
entries are attributable to one binding), so `--max-age` stays green until the old success ages
out. `repository_id` is in status.json but `status` compares it with nothing. The doc on
`repository_id` hints at this ("reports this binding unverified"), so it may be intended; the
README's "fails unless a complete backup is under 24h old" reads stronger. Flagged by the hunter
as not clearly a defect. (binary-reporting)

## DEF-061 - last_success can name a snapshot that has been pruned

Journal compaction with a complete listing deliberately keeps the newest good run even when it is
not in the listing, so `last_success` can name a snapshot stock restic has pruned, and `--max-age`
counts a backup that no longer exists as fresh. Nothing claims otherwise explicitly, but
`LastSuccess`'s "Discovery of an old snapshot must not make it look fresh" is in the same spirit.
Flagged as not clearly a defect. (binary-reporting)

## DEF-062 - status without --max-age exits 0 whatever the last run did

`status` without `--max-age` exits 0 whatever the last run's `exit_code` was. This is documented in
`commands::status`, but the README's `status --config $c  # last run` beside the `--max-age` line
invites using it as a check. Flagged as not clearly a defect. (binary-reporting)

## DEF-063 - last_success.time may not be the newest good time

`Journal::latest` picks the newest good run by first-appearance order, and `publish_status` uses
the same order for `last_success`. A run whose `started` line is older but whose commit was
reconciled later sorts by its start: correct for lineage, but `last_success.time` may then not be
the maximum time among good entries. Harmless while runs are serialised by the run lock.
(binary-reporting)

## DEF-064 - A failed final journal append leaves status claiming a success the journal lacks

In `publish`, when the final journal append fails, `last_success` in status.json is computed from
in-memory entries that include this run, so status.json claims a success the journal does not
hold. The next run reconciles it from the `started` line and the run tag, so it self-heals, but in
between the two records disagree. (binary-reporting)

## DEF-065 - A drive-relative repository path gets a misleading scheme error

`local_path` rejects a drive-relative Windows path such as `C:repo` as "unsupported repository
scheme \"C\"". Nothing is promised either way; the error text is misleading. (binary-reporting)

## DEF-066 - Event message sizing measures the pretty JSON first

`eventlog::message` measures the pretty JSON first and then the compact JSON. The pretty form
always loses, so the first check only saves a parse for small statuses; the trimming arithmetic is
done on the compact form, which is what is sent. Noted as fine by the hunter. (binary-reporting)

## DEF-067 - The README's example config fails the SQL hook every night

The README's "Configure" example sets `paths = ['C:\', 'D:\Shares\Timpex']` and the hook's
`-Stage 'D:\HoddStage\sql'`, a stage under neither root. `hooks::read_manifest` refuses any
artifact outside every configured root ("manifest artifact path ... is outside every configured
root"), so the hook fails after the SQL backups ran, and with the example's `on-failure = "abort"`
the run aborts before VSS. Copied as is, the README config never produces a backup on a SQL host,
yet spends the hook's SQL time and leaves fresh `.bak` files in the stage every night.

Claims broken: the README presents a working config and says the SQL hook writes COPY_ONLY
backups to `-Stage` before the snapshot. The code is right and the document wrong: put the stage
under a root (for example under `D:\Shares\Timpex`, or add `D:\HoddStage` to `paths`), or state
that the stage must sit under a root. The hook's header comment gives the same `-Stage` without
mentioning the root requirement. (windows-scripts)

## DEF-068 - The config.rs EXAMPLE omits the mandatory -Stage

The `EXAMPLE` config in the `crates/hodd/src/config.rs` tests omits `-Stage` entirely. `-Stage`
is `Mandatory`, so under `-NonInteractive` that hook would fail at parameter binding. Harmless as
a parse fixture, but drifted from the README. (windows-scripts)

The 2026-12-13 verification hunt adds: `config::tests::design_example_parses` parses this inline
`EXAMPLE`, which has drifted from the README's example both ways (the README hook passes
`-Instance . -Stage D:\HoddStage\sql`; `EXAMPLE` adds `cleanup-budget`, `vss-cleanup-timeout` and
`tags`, which the README lacks), so the README block users copy is never parsed. Proposed: extract
the fenced `toml` block from `README.md` in the test, as `hook_context_names_match_power_shell_hooks`
already does with `hooks/*.ps1`. (binary-control)

## DEF-069 - Artifact paths are admitted case-insensitively and looked up case-sensitively

`hooks::within_roots` compares components with `to_lowercase()` on Windows, so a manifest path
`d:\hoddstage\sql\X.bak` passes against root `D:\HoddStage`. `worker::check_artifacts` then calls
`node_from_snapshot_and_path(snap, &a.path)`, and `Tree::node_from_path` matches every component
with `node.name() == p`, exact and case-sensitive; `comp_to_osstr` turns a drive prefix into
`char::from(p)`, keeping the letter's case. The snapshot tree stores on-disk casing (`D`,
`HoddStage`), and `sql-backup.ps1` builds `$final` with `Join-Path $Stage "$db.bak"`, keeping
whatever case the operator typed in `-Stage`. So `-Stage 'd:\hoddstage\sql'`, or any case
difference from the disk, gives "not in snapshot" for every artifact, and the run is marked
`partial` (the artifact loop in `supervisor.rs`) every night although the files are in the
snapshot. CI never catches it because `windows-sql.ps1` builds `-Stage` with the same `Join-Path`
as the root.

Claims broken: the hook header comment and `read_manifest`'s doc (absolute artifact paths inside a
configured root, so every listed file can be in the snapshot), and the worker's "checks their file
type and size in the committed snapshot tree". The fix belongs on the Rust side: resolve each
manifest path to its on-disk casing before the check (as the roots are already canonicalised), or
compare components case-insensitively in the lookup on Windows. Admission and verification must
use one equivalence. See also DEF-051 on the folding rule itself. (windows-scripts)

The 2026-12-13 design hunt adds: the same hunter, in its design report, calls it a latent false
Partial on any host where the hook's `-Stage` and the root in `[backup] paths` are typed with
different casing, and proposes resolving the on-disk casing at manifest read (as `validated_roots`
does for roots) and sending the worker an already-resolved snapshot path, so the post-commit check
is a pure lookup that cannot disagree with admission (the manifest-contract entry in `design.md`).
Lateral: `server-smoke.ps1` restores with `--iinclude` while `windows-e2e.ps1` and
`windows-sql.ps1` use `--include`; if on-disk casing is what the snapshot records, `--include` is
the stricter and more honest check, and the smoke script's case-insensitive include would hide
this mismatch. (windows-scripts)

## DEF-070 - Databases whose names differ only by case overwrite one .bak; device names are not refused

On a server with a case-sensitive collation, `Sales` and `sales` are distinct databases, but NTFS
is case-insensitive, so both map to `<Stage>\Sales.bak` and the second `Move-Item -Force` replaces
the first database's verified backup. The manifest then lists both entries with one path: if the
sizes differ the run goes `partial` with a size mismatch that blames the wrong thing; if they are
equal the run reports `complete` while one database has no backup in the snapshot. The script
rejects names containing `\/:*?"<>|` but not a case collision within the selected set.

It also does not reject Windows reserved device names (`CON`, `NUL`, `AUX`, `COM1` and so on).
`NUL.<runid>.bak.partial` resolves to the NUL device under pre-Windows 11 Win32 path rules, so
BACKUP "succeeds" into nothing and VERIFYONLY fails; that one at least fails loudly, the collision
silently. Claims broken: the README ("writes COPY_ONLY backups of every online user database") and
the manifest's meaning of one verified artifact per database. (windows-scripts)

## DEF-071 - The task's time limit may not end hodd when registered with -LogDirectory

The register-task.ps1 header says Task Scheduler ends hodd without notice, the job object takes
the worker with it and the next run reconciles the journal; the README says the job object takes
the worker with it. With `-LogDirectory`, the task action is `pwsh.exe -EncodedCommand ...`, which
runs `Start-Process hodd.exe -Wait`. At `ExecutionTimeLimit` Task Scheduler terminates the task's
process, which is pwsh. As far as the hunter knows, Task Scheduler does not reliably terminate
descendants of the action process, and ending a task commonly leaves a wrapper's children running.
hodd.exe would then run past the backstop holding its VSS set and worker, and because the task is
now "not running", `MultipleInstances IgnoreNew` no longer protects the next day's start.

This is the only variant CI exercises (`windows-e2e.ps1` registers with `-LogDirectory`); the
production form (a direct `hodd.exe` action) is never run in CI, and the CI test never reaches the
time limit (max-runtime 5m, so the limit is 35 min), so neither variant's backstop is proven. The
hunter marks it unverified on a box: if Task Scheduler does kill the tree, the finding drops.
Otherwise the wrapper should place hodd in a kill-on-close job, or the diagnostic mode should go,
so the documented backstop holds for both forms. (windows-scripts)

The earlier hygiene account of the same mechanism, moved here: `register-task.ps1 -LogDirectory`
replaces the action with a pwsh wrapper running `Start-Process hodd.exe -Wait` with redirection.
CI uses it, so the shipped action is the one never registered and run. Whether
`ExecutionTimeLimit` termination reaches `hodd.exe` through the wrapper's separate process tree is
unproven; if not, the next run finds the lock held (exit 11) until the orphan finishes. The
wrapper's log files are fixed names truncated each run. `register-task.ps1` registers the task
before the event source, so a refusal at source creation leaves a half-configured host. Proposed
there: a CI case registering the production action, and registering the event source first. Its
recommendation was to add the production-action case to the workflow, and to drop the wrapper
entirely once the per-run log file exists. (windows-scripts; earlier hygiene: supervisor, tooling)

The 2026-12-13 design hunt adds: because `windows-e2e.ps1` always passes `-LogDirectory`, CI's
"register and run scheduled backup as SYSTEM" proves a task whose action is pwsh, whose
`LastTaskResult` is pwsh's exit code, and whose process tree has an extra parent between Task
Scheduler's job and hodd; the production shape (hodd.exe as the action, quoting, hodd as the
task's direct process, Task Scheduler ending hodd at the limit) is exactly what the test bypasses.
The wrapper exists for a real reason: a production scheduled run's supervisor log (stderr) is
discarded, leaving operators only status.json, the journal and one event. Proposed shape: hodd
writes its own supervisor log to a file (for example `<state>/runs/<run_id>/supervisor.log`,
pruned with the hook directories by `prune_run_dirs`, or a rolling `<state>/hodd.log`); the task
action is then always `hodd.exe`, CI tests the production shape, and `-LogDirectory` goes from
`register-task.ps1`, which can copy the log from the state directory afterwards as it already does
for `runs`. Reach: `logging.rs`, `supervisor.rs` run-directory handling, `register-task.ps1`,
`windows-e2e.ps1`. (windows-scripts)

The 2026-12-13 verification hunt adds: CI's "register and run scheduled backup as SYSTEM" proves
SYSTEM, DPAPI, the event source and the backup through a pwsh intermediary. What ships differs in
four ways: the process tree (Task Scheduler's `ExecutionTimeLimit` kill would hit pwsh, and the
register-task comment's "the job object takes the worker with it" assumes hodd is the task process,
never exercised); command-line handling (the direct action's argument string goes through Task
Scheduler's own CreateProcess, not .NET `Start-Process`); the exit code (the direct path's is what
Task Scheduler shows as `LastTaskResult`); and quoting (`Quote-WindowsCommandLineArgument` is
reached in both shapes, but the test config path `C:\hodd-e2e-<guid>\hodd.toml` has no space,
quote or trailing backslash, so the edge cases it was written for are never hit). Proposed: let
register-task always register the production action and capture output another way (hodd already
writes `status.json` and `runs/`), or register both shapes in e2e, or put the config under a path
with a space; a production script that grows a CI-only branch is itself a smell. Nothing tests
`ExecutionTimeLimit` or the `--task-time-limit-minutes` refusal on Windows either:
`task_time_limit_refuses_an_outgrown_registration` lives in `e2e.rs`, which is `#![cfg(unix)]`.
(windows-scripts)

## DEF-072 - #Requires -Version 7.1 is lower than the scripts need

Claims broken: the README ("PowerShell 7.1 or later", "Run elevated in PowerShell 7.1 or later")
and `#Requires -Version 7.1` in register-task.ps1, server-smoke.ps1 and the CI scripts. Before 7.2,
where `PSNotApplyErrorActionPreferenceToStderr` became standard, a native command's stderr under
redirection (`2> file`, `2>&1`) with `$ErrorActionPreference = 'Stop'` turns its first stderr line
into a terminating NativeCommandError. Affected: `register-task.ps1` `Invoke-ConfigProbe` with
`-LogDirectory`; `server-smoke.ps1` `Invoke-SmokeHodd`, `Save-ConfigReport` and the event-source
probe; `windows-e2e.ps1` `Invoke-LoggedHodd`. hodd logs to stderr (the `validated_roots` warnings,
info lines from `init` and `backup`), so on 7.1 these steps fail on any log line. CI runs a newer
pwsh and cannot see it, and `$PSNativeCommandUseErrorActionPreference` (7.3+) is set as if a newer
runtime were assumed. Proposed fix: raise the floor to 7.2 in every `#Requires` and the README, or
stop combining Stop with stderr redirection. The hunter is confident about 5.1 and fairly confident
about 7.0 and 7.1. (windows-scripts)

The 2026-12-13 verification hunt adds: the 7.1 floor every script declares is never exercised
(the runner ships 7.4), and the same hunter, without having run 7.1, lists `Invoke-SmokeHodd` and
`Save-ConfigReport` in `server-smoke.ps1` (`2>&1`), `Invoke-ConfigProbe` in `register-task.ps1`
(`2> file`) and the hook pwsh scripts' callers as paths that would throw on 7.1 even on success.
Proposed: raise the floor to 7.2 (or 7.4, which CI proves), or say in the README that only the CI
version is tested; the README tells operators "7.1 or later". (windows-scripts)

## DEF-073 - The SQL hook enables compression on Web edition

The compression gate's comment in `sql-backup.ps1` says compression exists in
Enterprise, Standard and Developer but not Express (EngineEdition 4), and the code adds
`COMPRESSION` for every edition other than 4. SQL Server Web edition reports EngineEdition 2 and
does not support backup compression, so every BACKUP there fails with an unsupported-feature
error. Proposed fix: key the gate on the edition's capability, not on "not Express".
(windows-scripts)

## DEF-074 - A relative -Stage resolves two ways and fails late

With a relative `-Stage`, `New-Item` resolves it against the hook's cwd (the run directory) while
`BACKUP TO DISK` resolves it against the SQL Server service's default backup directory. The
manifest then carries a relative path, which `read_manifest` refuses: it fails closed, but late,
after the SQL work. Proposed fix: resolve `-Stage` to a full path up front. (windows-scripts)

## DEF-075 - The SQL hook's database parameter comment suggests system databases are included

The `sql-backup.ps1` parameter comment "Default: every online user database except tempdb"
suggests system databases are included, but the query `database_id > 4` also excludes master,
model and msdb. The README ("every online user database") matches the code; the parameter comment
is the misleading one. (windows-scripts)

## DEF-076 - server-smoke's Get-TestProfile rejects valid configs with nested arrays

`server-smoke.ps1` `Get-TestProfile` finds table headers with `(?m)^\s*\[+`, which also matches a
continuation line of a multi-line array that starts with `[` (a nested array) and then throws
"Unsupported TOML table". It fails closed, but rejects valid configs. (windows-scripts)

## DEF-077 - The msdb history measurement in windows-sql.ps1 asserts nothing

`windows-sql.ps1`'s "measure msdb history across a hook-free VSS COPY backup" prints the backupset
delta but never asserts it. The name suggests a check of the `VSS_BT_COPY` promise (the delta
should be one copy-only row, not a full backup that breaks the differential chain), but nothing
fails if the writer records a non-copy-only backup. Also, the hook and the backups run as the
runner's admin account, not SYSTEM, so the hook's "NT AUTHORITY\SYSTEM must be sysadmin" path
stays unproven, as the hook header admits. (windows-scripts)

The 2026-12-13 verification hunt adds, from two scopes: the case logs `before/after/delta` to a
file and passes whatever the value, asserting only SqlServerWriter participation, so if hodd ever
wrote a non-COPY or component-mode backup that SQL records, it would stay green. The
`notes/todo.md` conclusion that SQL Server writes no msdb history for hodd's non-component
`VSS_BT_COPY` snapshot was read off a log, not asserted, and the todo's "does not disturb the
backup history or log chain" goes further. Proposed: assert `delta -eq 0`, and if history does
appear, assert `is_copy_only = 1` on it. (vss, windows-scripts)

## DEF-078 - The hodd-repo README contradicts itself on init order

Filed from the design hunt of 2026-12-13. `crates/hodd-repo/README.md` has an entry starting
"`init` takes a password only" that says init "writes like restic ... the config is published
before the key ... A crash between the two writes leaves a config without a key, which init
refuses to reuse", and a later entry "`init` writes the key before the config" (restic's order,
so an interrupted init can be retried). The storage hunter checked the code: the later entry
agrees with `commands/init.rs` and `Repository::init`'s doc (key first, resumable), so the code
is right and the earlier entry is stale. The earlier entry's claim that "a losing concurrent init
leaves no stray key" also no longer matches the later "Run one initializer at a time". The verify
hunter reported the same contradiction without checking the code. Proposed fix: remove the stale
bullet. (repo-storage, repo-verify)

## DEF-079 - The hodd-repo README says durable is the crate's only unsafe code

Filed from the design hunt of 2026-12-13. `crates/hodd-repo/README.md` calls `durable` "the
crate's only unsafe code", but `layout.rs` (`CleanupDir::open`, `openat2`) is also
`#[allow(unsafe_code)]`. The code is right and the sentence is stale. (repo-storage)

## DEF-080 - The hodd-repo README describes removed dependencies as current

Filed from the design hunt of 2026-12-13. `crates/hodd-repo/README.md` says in one bullet that
local and cache writes go through `tempfile`, in a later one that `tempfile` was removed and
`AtomicFile` uses in-tree `<stem>-tmp-<random>` files, and in a third still describes
`tempfile::Builder::make_in`. It says "bumped `enum-map` to 3.1.0 and `rstest` to 0.29.1" while
earlier bullets say both were replaced, and "`serde_with` is built with its macros only" while an
earlier bullet says `serde_with` was replaced. The hunter reads the README as accumulating a
changelog rather than describing the current crate, stale history left in a document of record,
and says it would be more trustworthy as a current-state description grouped by subsystem.
(repo-verify)

## DEF-081 - A parent-matched symlink or device with a nonzero size is counted as bytes processed

Filed from the design hunt of 2026-12-13. `FileArchiver::process` treats a parent-matched node of
any type as having size `node.meta.size` and counts it into `total_bytes_processed`. A matched
directory never reaches there, but a matched symlink or device with a nonzero size would be
counted. (repo-pipeline)
