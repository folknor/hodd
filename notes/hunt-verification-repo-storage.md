# Verification hunt: repo-storage

Scope: hodd-repo's format, keys, crypto, cache, local backend and durable writes, and
every test or check that claims something about them, wherever it lives.

## 1. The restorability invariant is proven only for rest-server, never for a local repository

AGENTS.md: "Repositories must stay restorable by stock restic. On Linux x86_64, the
interop test proves it." The only file that runs stock restic is
`crates/hodd/tests/rest_server.rs` (plus `scripts/windows-e2e.ps1` on CI). Both go
through rest-server. `LocalBackend` is a production path (`crates/hodd/src/repo.rs`,
`local_backend`), and it owns its own layout code (`backend/layout.rs`: type dirs,
two-hex shards, `RENAME_NOREPLACE`/hard-link publication, temp names). Nothing ever
points restic at a directory hodd wrote locally. `layout.rs`'s tests check the
listing against the same layout code that wrote it, so a layout mistake (wrong
shard for `data/`, a type dir name, temp files left where restic lists) is mirrored
on both sides and invisible. Fix: run `restic check --read-data` and `restic restore`
against a local repo hodd wrote, in the same interop file; it is a few lines and
needs no server.

## 2. The interop test's data barely exercises the pack format

`restic_reads_what_hodd_wrote` backs up `a.txt` (5 bytes) and `sub/b.bin`, 3 MiB of
the constant byte 7. With rabin chunking, a constant stream either becomes one chunk
or identical chunks that dedup to one blob, and it compresses to almost nothing. So
the run that "proves" restorability writes roughly two data blobs, a couple of tree
blobs, one or two packs and one index, all compressed. It never makes restic read:
a pack holding many blobs of varied sizes; an uncompressed blob (header types 0 and
1; `pack_header_entries_match_restic_layout` covers only the encoding of one entry,
not a whole header with its length trailer, encryption and position); more than one
data pack; an index split across several files; a blob that crosses the
compression-is-not-worth-it threshold. `check --read-data` is the right oracle, it is
fed nothing interesting. Fix: back up deterministic pseudo-random data of tens of MiB
with many files, include incompressible files, and set a small pack size so several
packs and index files appear. The cost is seconds, not minutes.

## 3. The interop restore skips the snapshot root on Linux

The test restores `"{id}:{data}"`, the backed-up directory, with the comment that
synthetic ancestors have no ownership and lchown can fail in a user namespace. So on
Linux the synthetic ancestor trees hodd invents are only parsed by `restic ls`, never
restored. `windows-e2e.ps1` does restore the whole snapshot id, so the claim holds on
Windows CI, but the Linux test's invariant wording overstates what it runs. Either
restore the whole snapshot with `--no-ownership`-equivalent tolerance (or assert only
content and accept lchown warnings) or narrow the AGENTS.md sentence.

## 4. `a_stray_key_before_the_right_one_is_passed_over` is vacuous about a third of the time

`repofile/keyfile.rs`. It stores two strays and the good key under content hashes
(random order), then asserts `passed_over` equals the ids listed before the good one.
`find_key` returns at the first key that authenticates the config, so when the good
key lists first (about 1 in 3 runs, decided by readdir order of random hashes) no stray
is ever tried and the test asserts `[] == []`. When it lists second, only one stray
is exercised. The name promises strays are passed over; whether that happens depends
on the hash of a random salt. Fix: a `ScriptedBackend` (already used in this module)
returning a fixed list order, strays first.

## 5. Key-file tests build key files with a helper that duplicates `KeyFile::generate`

The `keyfile()` test helper re-implements `KeyFile::generate` (salt, `Key::derive`,
`seal_master_key`, struct fields, `kdf: "scrypt"`) only to use cheap scrypt params. Every
key-file test except the init tests then exercises the helper's output, not the
writer's. A bug in `generate` (n computed wrong, a field omitted, `created` format) is
not seen by any keyfile.rs test. The init tests do use `generate`, but only round-trip
through hodd's own reader. The cross-check with restic is the interop test alone,
Linux x86_64 only. Fix: give `generate` a params argument (or a `cfg(test)` cost knob)
and delete the helper, so tests and production build key files with one function.

## 6. No known-answer key file from restic in unit tests

The crypto layer has proper restic vectors (`restic_known_answer`,
`poly1305_aes_vectors`, `counter_carries_into_high_64_bits`). The layer above it does
not: no test opens a key file restic produced (scrypt + JSON + padded base64 + sealed
master-key JSON) with a known password, and no test opens a restic config. These are
covered only by `lost_snapshot_reply_is_reconciled` doing `restic init` before hodd
opens the repository, in the slow, Linux-x86_64-only, binaries-required interop file.
A checked-in restic key file and config (tiny, with low scrypt N) would pin the read
path in a millisecond on every platform, Windows CI included.

## 7. Encrypt/decrypt and "verify" tests are self-consistency only

`encrypt_decrypt_hello`, `encrypt_decrypt_empty`, `decrypt_file_decodes_a_compressed_file`,
`read_encrypted_*`, `verify_encrypt_*` (decrypt.rs) all seal and open with the same
code and a fresh random key. A symmetric format mistake above the crypto primitive
(compression header byte, the version-2 `[2, zstd...]` framing, length prefixes) passes
them. Only the interop test catches it. `decrypt_file_decodes_a_compressed_file` does
check the first plaintext byte is 2, which is good; nothing checks a restic-produced
compressed file decodes. Same fix as 6: a few checked-in restic-produced blobs/files.

## 8. `verify_encrypt_file_no_test` and `verify_encrypt_data_no_test` pin a non-feature

These upstream tests assert that with extra verification off, a corrupted ciphertext
passes `very_file`/`very_data`. That is "the check does nothing when disabled", which
is true of any no-op. They prove nothing and would fail only if verification became
always-on, which would be fine. Also `verify_encrypt_data_no_test` flips byte 0 (the
nonce), unlike its siblings that flip byte 5. Delete both. The `_nok` tests use the
6-byte `{test}`; whether `encrypt_file` with level 0 compresses that input or stores it
raw is not asserted, so the test does not say which framing it verified.

## 9. Init tests pay full production scrypt (128 MiB, N=2^17) repeatedly

`KeyFile::generate` hard-codes `Params::new(17, 8, 1)`. Each of
`init_key_write_failure_leaves_no_config_and_can_be_retried`,
`interrupted_init_resumes_with_the_published_key`, `init_then_open_with_the_password`
runs one or two derivations at 128 MiB each (init and open), and the wrong-password
attempt adds another. `interrupted_init_resumes_with_the_published_key` also calls
`key_file` directly. Under a debug test profile scrypt is markedly slow, and the same
cost recurs in every hodd e2e test that inits a repository. None of these tests are
about scrypt cost. The cost knob from finding 5 removes it; one test can keep the
production parameters to pin them, ideally by asserting n, r, p of the written file
rather than paying for them.

## 10. Timing-based concurrency tests

- `a_stream_reads_no_more_files_at_once_than_its_limit` (decrypt.rs) sleeps 10 ms per
  read and asserts the observed max concurrency is `<= Parallelism::get().metadata_reads`.
  It is a one-sided bound: a stream that ran everything sequentially passes. And
  `Parallelism::get()` is process-global, host-derived state, so the bound changes with
  the CI machine's core count.
- `paused_stream_is_independent_and_drop_joins_its_readers` waits for exactly
  `metadata_reads` reads, then asserts `try_iter().count() == 0` after drop. If the
  pool admits one read more than the limit, it can land after the waits and before the
  drop and the assertion flakes, or a fast scheduler hides it. Host-dependent again.
- `same_key_serialises` (keyed_lock.rs) uses 1 ms sleeps; fine as a smoke, but its
  pass is probabilistic on a loaded host (a broken lock can still see max 1).
- `concurrent_writes_of_one_file_all_succeed_and_leave_the_content` (cache.rs) writes
  1 MiB 80 times; it proves the end state, not that racing renames ever overlapped.
  Cheap enough to keep, but the name overclaims a race it does not force.

## 11. Cache tests use a scripted store whose bytes the cache cannot tell from a real file

`cached()` serves arbitrary bytes, and cache verification is `hash(content) == id`.
That is the real check, so these tests are sound for what the cache does. What they do
not reach: the cache sits over a `DecryptBackend` in production, and no test drives a
real `Repository` read through cache plus decrypt plus `LocalBackend` with a damaged
cached file. `index_load_evicts_cached_packs_no_index_names` in repository.rs is the
only stacked one. Low risk, noted for completeness.

## 12. Durable writes: Windows paths and the hard-link fallback

- `durable.rs` says "The Windows code has not yet been run on Windows." The Windows CI
  workflow runs `cargo test --workspace` natively, and
  `atomic_replace_keeps_open_ntfs_reader_on_old_file` (backend.rs, `cfg(windows)`)
  drives `replace_by_path` through `write_atomically`. If the recorded CI results are
  green, the doc is the stale one; reword it to say which paths CI runs
  (`replace_by_path` via the atomic-file test) and which it does not. Nothing tests
  `publish_file` with `replace = false` (the no-clobber content-addressed write on
  Windows) or the legacy-rename fallback; `content_addressed_writes_preserve_an_occupied_path`
  is not gated, so on Windows CI it does exercise `publish_file(.., false)` through
  `LocalBackend`. Worth confirming in the CI log rather than trusting.
- `publish_noclobber`'s hard-link fallback (FAT, old kernels) is unreached by any test:
  renameat2 always succeeds on the test host. The fallback has a caller-side
  obligation (remove the original name before syncing the directory) that nothing
  checks. A test-only switch forcing the fallback would cover it.
- No test, anywhere, asserts that `sync_dir` is called after a publish. Not testable by
  crash, but a scripted filesystem seam could at least pin the call order.

## 13. Two Linux-only cache tests

`cache_root_refuses_a_symlink_to_a_repository` is `cfg(target_os = "linux")` and
`written_files_get_the_mode_of_a_plain_file_creation` is `cfg(unix)`. The cache's
Windows behaviour (reparse point as cache root, ACL inheritance of cache files under
SYSTEM's profile) has no test. Since the cache runs as SYSTEM on the target platform,
that is the case that matters.

## 14. Lateral: tools/hodd-verify reads back with hodd-repo, not restic

tools/hodd-verify/README.md: the tool "reads back the published snapshots, trees, and
data" and compares them with expectations. It never invokes restic; the read-back is
hodd-repo's own reader, so a symmetric format bug in the pipeline's output passes
"parity". The README does not claim restic compatibility, so no doc is wrong, but the
tool is the largest data-shape exerciser in the repo and is the natural place to add a
final `restic check --read-data` per case, which would also cure finding 2.

## Summary of the right structural move

Make one cheap, platform-independent, binary-free layer of restic-produced fixtures
(key file, config, a compressed and an uncompressed snapshot/index/pack) that hodd must
read, and one restic-run layer that reads what hodd wrote with realistic data, over
both rest-server and a local directory. Today the middle is thick with self-round-trips
and the only restic oracle is fed two blobs.
