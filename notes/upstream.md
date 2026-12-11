# Upstream backlog findings

Defects and security fixes from the rustic upstream backlog (open issues and PRs of
rustic-rs/rustic and rustic-rs/rustic_core, plus RUSTSEC advisories) that apply to our
fork in `crates/hodd-repo`. Entries are removed when they close. Feature requests and
anything that would widen what hodd claims are not filed here. No advisory with a
vulnerability (as opposed to "unmaintained") reaches our lockfile at the time of the
sweep, so there is no security-first section; the integrity items come first.

Line numbers are as of the sweep; re-grep before editing.

## UP16: `skip_if_unchanged` compares against the first parent root that loaded

- Upstream: none (found while fixing unreadable parent trees).
- Code: `crates/hodd-repo/src/archiver.rs` `archive` (`Some(self.snap.tree) != self.parent.tree_id()`), `crates/hodd-repo/src/archiver/parent.rs` `tree_id` (first successfully loaded root; failed roots are dropped).
- Wrong here: with several parents, if the designated parent's root fails to load and the rebuilt root equals a later parent's root, the snapshot is skipped although it differs from the snapshot `snap.parent` names. hodd's worker does not set `skip_if_unchanged`, so it is latent.
- Fix: compare against the selected primary snapshot's original root id, not the first loaded one.
- Confidence: medium (static trace).

## UP17: Live index files a mixed pack's blobs under its first blob's type

- Upstream: inherited from rustic_core 0.14.0.
- Code: `crates/hodd-repo/src/index/binarysorted.rs` `IndexCollector::extend` (`p.blob_type()` for every blob), unlike `MarkedTrees::extend`, which filters per blob.
- Wrong here: a tree blob in a pack whose first blob is data is indexed as data, so `has_tree` and `get_ids` miss it (re-written, never read from there). Neither restic nor hodd writes mixed packs, so it only matters for foreign repositories.
- Fix: classify each blob by its own type; keep pack-size accounting per pack.
- Confidence: medium (static trace).

## UP6: One unreadable snapshot file fails the whole snapshot listing

- Upstream: https://github.com/rustic-rs/rustic_core/issues/641, https://github.com/rustic-rs/rustic_core/pull/651, https://github.com/rustic-rs/rustic/issues/1154, https://github.com/rustic-rs/rustic/issues/1401
- Code: `crates/hodd-repo/src/repofile/snapshotfile.rs:836-837` (`fill_missing`: `let (id, snap) = res?;`), via `update_from_backend` (:872) and `Repository::get_all_snapshots` (`crates/hodd-repo/src/repository.rs:561`). Callers: `crates/hodd/src/supervisor.rs:184` (error becomes a warning and the whole list is dropped), `crates/hodd/src/commands.rs:160`. `iter_all_from_backend` (:853-869) already warns and skips.
- Wrong here: one damaged snapshot file hides every snapshot from status and retention views. Decrypt errors already carry tpe and id (`decrypt.rs:568-580`), but the JSON error in `get_file` (`crates/hodd-repo/src/backend/decrypt.rs:151-157`) names no file.
- Fix: in `fill_missing`, skip and report undecryptable snapshot files (return the skipped ids so callers can warn), as restic does. Attach `tpe` and `id` context to the JSON error in `get_file`. Decide whether backup parent lookup should stay strict (a silently missing snapshot also has a cost); keep that path strict if so.
- Confidence: high that the behaviour exists; medium on which policy hodd wants.

## UP20: A backup whose pack write failed reads the rest of its source anyway

- Upstream: none (found while fixing the packer's failure handling).
- Code: `crates/hodd-repo/src/blob/packer.rs` `Packer::new` (the pariter readahead workers drain the blob channel until the sender closes, so `Packer::add` keeps succeeding after the pipeline failed), `crates/hodd-repo/src/archiver.rs` `archive` (errors from `FileArchiver::process` go to `report_source_error`).
- Wrong here: no pack is written after a failed one, but the backup keeps reading, chunking and compressing every remaining file and reports the failure only at `finalize`. On a large source a dead NAS costs the whole read time.
- Fix: let the packer publish its failure (a shared flag or error slot) and have the archiver check it and stop as a fatal error, separate from per-file source errors. Making `add` fail alone would count every later file as a source error.
- Confidence: medium (static trace).

## UP18: `open` accepts a config stock restic rejects

- Upstream: none (found while reworking `open`'s key search).
- Code: `Repository::open` and `open_raw` (`crates/hodd-repo/src/repository.rs`) check only JSON, `is_hot` and the version (via `ConfigFile::zstd`); restic's `Config` validation (`research/restic/internal/restic/config.go`) also requires an irreducible chunker polynomial.
- Wrong here: a config that authenticates but carries a polynomial restic refuses opens in hodd and is backed up into, while stock restic cannot open the repository even with the right key hint.
- Fix: validate the config at open as restic does (`Pol::irreducible` exists in `chunker/rabin.rs`), and at init for caller-supplied options.
- Confidence: medium (static comparison).

## UP19: Key files `open` passed over reach only the worker log

- Upstream: none (found while reworking `open`'s key search).
- Code: `FoundKey::warn_passed_over` (`crates/hodd-repo/src/repofile/keyfile.rs`), called from `Repository::open`.
- Wrong here: when the host's password opens the repository past unusable or stray key files, the only trace is a log warning. The owner's unhinted stock-restic restore may stop at one of those files, and the warning names the host key's id, which is useless with the owner's password.
- Fix: carry the passed-over findings into operator-visible status (supervisor status protocol), so the owner learns before a restore that the key directory needs repair or a known-good hint.
- Confidence: medium (needs a damaged or stray key file first).

## UP11: chrono is unmaintained (RUSTSEC-2026-0543)

- Upstream: https://github.com/rustic-rs/rustic_core/issues/655, https://github.com/rustic-rs/rustic/issues/2000, advisory `crates/chrono/RUSTSEC-2026-0543.md` (informational, no patched version)
- Code: `Cargo.lock` has `chrono 0.4.46`, reached only through `serde_with 3.25.0`; `crates/hodd-repo/Cargo.toml:44` is `serde_with = { version = "3.21.0", features = ["base64"] }`. No hodd crate uses chrono.
- Wrong here: an unmaintained crate in the lockfile. Whether it is compiled at all is unverified; the lock lists optional dependencies of serde_with (time, jiff, schemars, bs58) that nothing here uses, so it may be a lockfile-only entry.
- Fix: check with `cargo tree -i chrono` through brokkr. If compiled, set `default-features = false` with the features actually needed (`base64`, `macros`, `std`) and confirm chrono leaves `Cargo.lock`.
- Confidence: low (informational advisory, feature path unverified).
- Owner's ruling (2026-12-11): chrono is swapped for jiff. The goal is no chrono in the
  build or in `Cargo.lock`; anything that needs date/time handling (serde_with
  integration included) uses jiff.

## UP13: Blob reads allocate and decompress to sizes taken from the index unchecked

- Upstream: none (found while adding the read-path id checks).
- Code: `Cache::read_partial` (`crates/hodd-repo/src/backend/cache.rs`) and `LocalBackend::read_partial` (`crates/hodd-repo/src/backends/local.rs`) allocate `length` bytes before reading; `read_encrypted_from_partial` (`crates/hodd-repo/src/backend/decrypt.rs`) runs zstd `decode_all` unbounded and compares with `uncompressed_length` only afterwards.
- Wrong here: a damaged (but MAC-valid, i.e. written wrong) index entry with a huge length or uncompressed length makes a read allocate up to 4 GiB, or a decompression bomb inflate without bound, before the blob id check rejects it. Ranges shorter than the encryption overhead and ranges past the end of a fetched pack are already refused.
- Fix: where the file size is known, reject out-of-bounds ranges before allocating; decode zstd through a reader limited to `uncompressed_length + 1` bytes.
- Confidence: medium that it is reachable (needs a corrupt index that still decrypts).
