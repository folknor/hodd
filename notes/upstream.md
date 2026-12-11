# Upstream backlog findings

Defects and security fixes from the rustic upstream backlog (open issues and PRs of
rustic-rs/rustic and rustic-rs/rustic_core, plus RUSTSEC advisories) that apply to our
fork in `crates/hodd-repo`. Entries are removed when they close. Feature requests and
anything that would widen what hodd claims are not filed here. No advisory with a
vulnerability (as opposed to "unmaintained") reaches our lockfile at the time of the
sweep, so there is no security-first section; the integrity items come first.

Line numbers are as of the sweep; re-grep before editing.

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

## UP27: Whole-file reads are bounded only by the largest addressable file

- Upstream: none (found while bounding REST range reads).
- Code: `ReadBackend::read_full` (`crates/hodd-repo/src/backend.rs`) takes no expected size, so `RestBackend::read_full` (`crates/hodd/src/rest.rs`) can bound a body only by its own `Content-Length` and 4 GiB (`u32` sizes). The cache (`CachedBackend::read_partial_checked` and `read_full_verified`, `crates/hodd-repo/src/backend/cache.rs`) fills a miss by reading the whole pack into memory before its id check. The REST readback after `write_new` is already bounded (streamed compare).
- Wrong here: a broken server or proxy can still make each whole-file read, and each concurrent cache fill, buffer up to 4 GiB.
- Fix: carry the pack size the live index already holds (`IndexCollector` keeps `(PackId, size)`, `IndexPack::pack_size()`; marked-tree lookups keep only the id) into the cache miss and to `read_full`, and use listed sizes where a listing preceded the read (`decrypt.rs` `stream_all` and key reads call `list()`, which drops them). Config has no independent size and keeps the 4 GiB ceiling. Separately, stream a cache fill into a temp file, hashing as it arrives, and publish only once the pack id matches, instead of holding the pack in memory; a range miss must still fetch and verify the whole pack (a pack failing its id is refused whole).
- Confidence: medium (static trace; the index plumbing crosses the index and repository modules).