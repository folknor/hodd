# Upstream backlog findings

Defects and security fixes from the rustic upstream backlog (open issues and PRs of
rustic-rs/rustic and rustic-rs/rustic_core, plus RUSTSEC advisories) that apply to our
fork in `crates/hodd-repo`. Entries are removed when they close. Feature requests and
anything that would widen what hodd claims are not filed here. No advisory with a
vulnerability (as opposed to "unmaintained") reaches our lockfile at the time of the
sweep, so there is no security-first section; the integrity items come first.

Line numbers are as of the sweep; re-grep before editing.

## UP1: Unchanged tree is not saved when its blob is missing from the index

- Upstream: https://github.com/rustic-rs/rustic_core/pull/631 (first hunk only; the rest touches pruned code)
- Code: `crates/hodd-repo/src/archiver/tree_archiver.rs:178-182`, the `ParentResult::Matched(p_id) if id == *p_id` arm ends in `return Ok(id);`.
- Wrong here: when the parent's subtree id equals the new one, the tree is never written, even if the index does not contain that tree blob (parent snapshot referencing a tree whose pack or index entry is gone). The new snapshot then references a tree blob that is not in the repository.
- Fix: drop the `return Ok(id);` (keep the `dirs_unmodified` count) so control reaches the `!self.index.has_tree(&id)` check at :194. Unchanged indexed trees still cost nothing. Add a test where the tree is absent from the index.
- Confidence: high that the code is as described; medium on how often the precondition occurs (needs an already damaged repo).

## UP5: Local backend listing swallows errors and returns a short or empty list

- Upstream: https://github.com/rustic-rs/rustic_core/issues/682, https://github.com/rustic-rs/rustic_core/pull/683
- Code: `crates/hodd-repo/src/backends/local.rs:217-245` (`list`) and `:258-303` (`list_with_size`, including the `length()` helper at :259-274). WalkDir errors and metadata/length failures are logged and dropped (`.ok()?`).
- Wrong here: an unreadable `snapshots/`, `index/` or `data/` directory yields `Ok(vec![])`: no parent snapshot, empty index (everything re-uploaded), "no snapshots" reads as success.
- Fix: do not take #683's `list_with_size_and_errors` API. Make both functions strict: propagate every WalkDir error and metadata/length error, except NotFound (missing type folder is an empty list; an entry vanishing mid-listing is skipped). About 30 lines. hodd's REST listing (`crates/hodd/src/rest.rs:234-244`) is already strict.
- Confidence: high that it applies; strict-vs-lenient semantics were still being discussed upstream, take the strict one.

## UP6: One unreadable snapshot file fails the whole snapshot listing

- Upstream: https://github.com/rustic-rs/rustic_core/issues/641, https://github.com/rustic-rs/rustic_core/pull/651, https://github.com/rustic-rs/rustic/issues/1154, https://github.com/rustic-rs/rustic/issues/1401
- Code: `crates/hodd-repo/src/repofile/snapshotfile.rs:836-837` (`fill_missing`: `let (id, snap) = res?;`), via `update_from_backend` (:872) and `Repository::get_all_snapshots` (`crates/hodd-repo/src/repository.rs:561`). Callers: `crates/hodd/src/supervisor.rs:184` (error becomes a warning and the whole list is dropped), `crates/hodd/src/commands.rs:160`. `iter_all_from_backend` (:853-869) already warns and skips.
- Wrong here: one damaged snapshot file hides every snapshot from status and retention views. Decrypt errors already carry tpe and id (`decrypt.rs:568-580`), but the JSON error in `get_file` (`crates/hodd-repo/src/backend/decrypt.rs:151-157`) names no file.
- Fix: in `fill_missing`, skip and report undecryptable snapshot files (return the skipped ids so callers can warn), as restic does. Attach `tpe` and `id` context to the JSON error in `get_file`. Decide whether backup parent lookup should stay strict (a silently missing snapshot also has a cost); keep that path strict if so.
- Confidence: high that the behaviour exists; medium on which policy hodd wants.

## UP7: Dropped packer saves its unfinished pack; later packs retried after a failed write

- Upstream: https://github.com/rustic-rs/rustic_core/issues/689, https://github.com/rustic-rs/rustic_core/pull/690 (stacked on merged https://github.com/rustic-rs/rustic_core/pull/672, commit f834deda, which our tree lacks)
- Code: `crates/hodd-repo/src/blob/packer.rs:179-209` (`Packer::new` thread; `.and_then(|()| raw_packer...finalize())` at :206 runs when the sender is dropped without `finalize`), `Packer::finalize` at :242, and the pack write stage in `Actor::new`.
- Wrong here: when the data packer fails and the archiver returns early, the tree packer is dropped and still saves its unfinished pack, with full backend retries. On a slow or failing NAS a doomed backup spends minutes writing a pack no snapshot references. The "readahead keeps writing queued packs" half of the issue does not apply to our shape (our writes sit inside the `try_for_each`, which stops at the first error); re-check the `Actor::new` write stage when porting.
- Fix: port #672 first (join writer threads before `finalize` returns and on drop; no `JoinedOnDrop` in our packer.rs), then #690: a `finalizing` flag set in `finalize()`, skip the final `raw_packer.finalize()` when closed without it, and a `failed` flag in `Actor::new` so later packs error at once. #690 changes what #672's `dropping_a_packer_waits_for_its_pack_writes` test asserts.
- Confidence: medium (read from code; #690's tests not run).

## UP8: `open` takes the first key the password unwraps; a stray key from an interrupted `init` can make the repo unopenable

- Upstream: https://github.com/rustic-rs/rustic_core/issues/684
- Code: `crates/hodd-repo/src/repofile/keyfile.rs:438-443` (`find_key_in_backend` returns the first match), `crates/hodd-repo/src/commands/init.rs:79-88` (key written before config).
- Wrong here: if init dies between key and config and is re-run, the repo holds two keys with different master keys; the first match may decrypt a config that was never written for it, so open fails. hodd's REST path may be append-only (`crates/hodd/src/rest.rs:335`), so the stray key cannot be deleted.
- Fix: try each unwrapping key until the config decrypts, or write the config first in `init_with_config`, or clean up the key on failure.
- Confidence: medium-low (needs a crash between two writes, then a retry).

## UP9: A key file too short to decrypt is reported as a wrong password

- Upstream: https://github.com/rustic-rs/rustic_core/issues/663, https://github.com/rustic-rs/rustic_core/pull/668, https://github.com/rustic-rs/rustic_core/issues/396 (scrypt parameter errors)
- Code: `crates/hodd-repo/src/repofile/keyfile.rs:173` (`key_from_data`), `:203` (`key_from_password`), `:438-449` (`find_key_in_backend` skips every C001 and ends in C002).
- Wrong here: a truncated key file (under 32 bytes) fails MAC and the user is told to check the password. Diagnostics only, no panic.
- Fix: port #668: length check returning `ErrorKind::Key` with a new code C006 (C004 and C005 are taken by the read-path id checks); `find_key_in_backend` remembers damaged key ids and reports C006 if no key opened. Give an invalid scrypt parameter its own message (#396).
- Also here: key files are the one repository file type not checked against their id on read (`KeyFile::from_backend` uses plain `read_full`; the comment there says why). Stock restic checks them. Switch it to `read_full_verified` and have the scan skip-and-remember a C004 key like a damaged one, so a misnamed key neither aborts the scan nor opens under an id restic rejects.
- Confidence: high that it applies; low value.

## UP10: Local backend does not fsync the parent directory after rename

- Upstream: https://github.com/rustic-rs/rustic/issues/1731 (the tmp+rename fix from rustic_core #499 is already in our tree; this is the residual)
- Code: `write_atomically` in `crates/hodd-repo/src/backend.rs` (shared by `LocalBackend::write_bytes` and the cache): the temp file is synced, then `persist` renames it; the directory is not synced.
- Wrong here: after power loss a renamed pack, index or snapshot file can vanish while later files that reference it survive. Matters only if hodd uses `LocalBackend` for real repositories.
- Fix: after the rename open the directory and `sync_all()` it, Unix only, for the local backend (the cache does not need it: a lost cache file is fetched again) (`#[cfg(windows)]` cannot be verified from Linux).
- Confidence: medium (hardening, not a reported bug in the current code).

## UP11: chrono is unmaintained (RUSTSEC-2026-0543)

- Upstream: https://github.com/rustic-rs/rustic_core/issues/655, https://github.com/rustic-rs/rustic/issues/2000, advisory `crates/chrono/RUSTSEC-2026-0543.md` (informational, no patched version)
- Code: `Cargo.lock` has `chrono 0.4.46`, reached only through `serde_with 3.25.0`; `crates/hodd-repo/Cargo.toml:44` is `serde_with = { version = "3.21.0", features = ["base64"] }`. No hodd crate uses chrono.
- Wrong here: an unmaintained crate in the lockfile. Whether it is compiled at all is unverified; the lock lists optional dependencies of serde_with (time, jiff, schemars, bs58) that nothing here uses, so it may be a lockfile-only entry.
- Fix: check with `cargo tree -i chrono` through brokkr. If compiled, set `default-features = false` with the features actually needed (`base64`, `macros`, `std`) and confirm chrono leaves `Cargo.lock`.
- Confidence: low (informational advisory, feature path unverified).

## UP12: Blobs held only by packs marked for deletion are invisible to the index

- Upstream: https://github.com/rustic-rs/rustic_core/pull/673 (merged; closes https://github.com/rustic-rs/rustic_core/issues/659)
- Code: `crates/hodd-repo/src/index.rs:257-259` (`GlobalIndex::new_from_collector` extends the collector with `packs` only; `packs_to_delete` at `repofile/indexfile.rs:31` is ignored), `get_id` at :195.
- Wrong here: if a rustic prune marks a pack while a backup holds the earlier index, the backup can reference blobs of that pack, and the index later loaded cannot find them (`Blob ID ... not found in index`) until a prune recovers the pack. Matters only if the repository is also pruned by rustic (restic and hodd write no marks); parent-tree reads (`Tree::from_backend`) go through `get_id`.
- Fix: port #673: keep a second optional index built from `packs_to_delete`, consulted by `get_id` only after the live one; leave `has` unchanged (no dedupe against marked packs); `into_index` returns the live index only. Touches `index.rs` and `index/binarysorted.rs`.
- Confidence: high that the code matches the pre-fix upstream; low on relevance (needs rustic prune on the same repo).

## UP13: Blob reads allocate and decompress to sizes taken from the index unchecked

- Upstream: none (found while adding the read-path id checks).
- Code: `Cache::read_partial` (`crates/hodd-repo/src/backend/cache.rs`) and `LocalBackend::read_partial` (`crates/hodd-repo/src/backends/local.rs`) allocate `length` bytes before reading; `read_encrypted_from_partial` (`crates/hodd-repo/src/backend/decrypt.rs`) runs zstd `decode_all` unbounded and compares with `uncompressed_length` only afterwards.
- Wrong here: a damaged (but MAC-valid, i.e. written wrong) index entry with a huge length or uncompressed length makes a read allocate up to 4 GiB, or a decompression bomb inflate without bound, before the blob id check rejects it. Ranges shorter than the encryption overhead and ranges past the end of a fetched pack are already refused.
- Fix: where the file size is known, reject out-of-bounds ranges before allocating; decode zstd through a reader limited to `uncompressed_length + 1` bytes.
- Confidence: medium that it is reachable (needs a corrupt index that still decrypts).

## UP14: Temporary files of killed writers are never removed

- Upstream: noted in https://github.com/rustic-rs/rustic_core/issues/647.
- Code: `write_atomically` (`crates/hodd-repo/src/backend.rs`) names temp files `<id>-tmp-<random>`; a hard kill skips their removal. `Cache::list_with_size`/`remove_not_in_list` and the local listing accept only 64-hex names, so nothing ever deletes them.
- Wrong here: each killed write leaves a file (up to a pack's size) in the cache or local repository for good.
- Fix: in `Cache::remove_not_in_list`, also remove `*-tmp-*` files older than some hours (not newer ones: another process may be writing). For the local repository leave it to restic's maintenance or do the same in a hodd-run cleanup.
- Confidence: high that it happens; low cost per occurrence.
