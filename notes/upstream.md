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

## UP21: An unreadable explicit parent silently becomes a full read

- Upstream: none (found while making the snapshot listing tolerate damaged files).
- Code: `crates/hodd-repo/src/commands/backup.rs` `ParentOptions::get_parent` (`SnapshotFile::from_strs(..).unwrap_or_default()`, and `SnapshotFile::latest(..).ok()`), reached from `crates/hodd/src/worker.rs` with the parent the supervisor chose.
- Wrong here: if the chosen parent's snapshot file cannot be read when the worker opens it (damaged or unreachable since the supervisor's listing), the error itself is dropped and every file is re-read; the worker logs only that the parent was unusable (`worker.rs`), and nothing reaches status.
- Fix: return the error, so the worker's result carries "parent unreadable, full read" and the reason into status.
- Confidence: medium (static trace).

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

## UP22: The REST backend buffers whatever a range request returns

- Upstream: none (found while bounding blob reads by their index lengths).
- Code: `RestBackend::read_partial` (`crates/hodd/src/rest.rs`) sends `Range` and reads `.bytes()`, accepting any success status.
- Wrong here: a server that ignores `Range` answers `200` with the whole file, which is buffered in full; if its length happens to equal the requested length it goes on to decryption and the blob id check as if it were the range. The size is the server's, not the index's, so the local backend's bound before allocating does not apply.
- Fix: require `206` with a `Content-Range` matching the request, read at most `length + 1` bytes, and require exactly `length`.
- Confidence: medium (static trace; rest-server honours `Range`).

## UP23: Whole repository files decompress without a bound

- Upstream: none (found while bounding blob reads by their index lengths).
- Code: `DecryptBackend::decrypt_file` (`crates/hodd-repo/src/backend/decrypt.rs`) runs zstd `decode_all` on index, snapshot and config files; nothing states their decoded size.
- Wrong here: a MAC-valid file written wrong (or a hostile writer with the key) can inflate without limit while being read. Blob reads are bounded by the index's `uncompressed_length`; these files have no such length to check against.
- Fix: decide a resource policy (a fixed ceiling per file type, as restic's 16 GiB decoder memory cap, or a ceiling relative to the stored size) and decode through a limited reader.
- Confidence: low (needs a key-holding writer to produce it).
