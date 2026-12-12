# Hygiene hunt: repository storage

Scope: `crates/hodd-repo/src/backend.rs`, `backend/` (cache, decrypt, dry_run, keyed_lock,
layout, node, scripted), `backends/local.rs`, `durable.rs`. Followed into `crates/hodd`
(`rest.rs`, `worker.rs`, `status.rs`, `journal.rs`, `password.rs`, `lock.rs`, `repo.rs`)
and `repository.rs` where the questions led. Read-only; nothing was built or run.

Findings are not ranked. Each says what enforcement could hold the fix.

---

## 1. One value, one owner

### 1.1 Stored-snapshot ceiling has two owners, and they have diverged

- `backend/decrypt.rs`: `MAX_STORED_METADATA = 256 MiB`, applied by `stored_file_limit` to
  Index, Key and Snapshot on both the write side (`hash_write_full`, `save_file` refuse
  anything larger) and the listed-read side (`read_listed`, `MetadataBudget::read`).
- `crates/hodd/src/worker.rs`: `MAX_STORED_PARENT_SNAPSHOT = 64 MiB`, passed to
  `repo.get_snapshot` when loading the parent.

So hodd will write a snapshot file between 64 and 256 MiB that its own next run refuses as
a parent, silently degrading to a parentless (full re-read) backup with only a warning.
This is a fact now, not a prediction: the numbers differ. Either the write ceiling for
snapshots should be the parent-read ceiling, or the worker should call a
`hodd_repo::stored_file_limit(FileType::Snapshot)`-style accessor instead of its own
constant. Enforceable structurally: make the per-type ceiling a `pub fn` (or a method on
`FileType`) and drop the `limit` parameter from `get_snapshot`, so a caller cannot spell a
second number. A test asserting "anything `save_file` accepts, `get_snapshot` reads" also
holds it.

### 1.2 Size ceilings and buffer sizes scattered over five files

The tunables for this scope, as they stand, and where they live:

| Value | Site |
|---|---|
| `MAX_STORED_CONFIG = 1 MiB` | `backend.rs` |
| `MAX_BUFFERED_STREAM_FALLBACK = 64 MiB` | `backend.rs` |
| 128 temp-name attempts | `backend.rs` `AtomicFile::new`, inline literal |
| `MAX_DECODED_FILE = 16 GiB` | `decrypt.rs` |
| `MAX_STORED_METADATA = 256 MiB` | `decrypt.rs` |
| `METADATA_DECODE_BUDGET = 512 MiB` | `decrypt.rs` |
| `MAX_INITIAL_CAPACITY = 1 MiB` | `decrypt.rs` `decode_at_most` (function-local) |
| zstd decoder trim `8 << 20` | `decrypt.rs` `read_zstd`, inline literal |
| 8 KiB metadata read block | `decrypt.rs` `read_metadata_prefix`, inline |
| `STALE_TEMP_AGE = 24 h` | `layout.rs` |
| `CHUNK_SIZE = 8192` | `local.rs` `check_existing_file` (function-local) |
| 64 KiB stream buffer | `local.rs` `read_full_into`, inline `64 * 1024` |
| `MAX_STORED_PARENT_SNAPSHOT = 64 MiB` | `crates/hodd/src/worker.rs` |
| `MAX_INITIAL_CAPACITY = 1 << 20` | `crates/hodd/src/rest.rs` (a second copy of the decrypt one, spelled differently) |
| 64 KiB chunk | `crates/hodd/src/rest.rs` |

Nothing answers "what are the storage limits". Several are function-local consts or bare
literals, so they do not even show up in a search for `const`. The memory model they jointly
define (per-file stored cap x metadata workers, plus decode budget, plus the exclusive
16 GiB path in 4.x below) is reasoned about only in scattered doc comments. Suggest one
`limits` module in hodd-repo (stored ceilings per type, decode ceilings, buffer sizes, the
stale-temp age) that both crates read; the REST client takes its initial-capacity and chunk
size from there too. Enforceable by a textlint rule on `<< 20`, `<< 30`, `64 \* 1024` in
`crates/*/src` outside that module (the build already runs textlint; this is the same shape
as the repository-path-name rule). `crate::units::MIB_U64` already exists and is used in one
place and not in its siblings.

### 1.3 The `local:` location scheme is spelled by two owners

`LocalBackend::location()` writes `"local:" + path`; `crates/hodd/src/repo.rs` parses
`strip_prefix("local:")`; `config.rs` formats `"local:{}"`. `rest.rs` likewise writes
`"rest:"`. No shared constant or `RepoLocation` type round-trips them, so the string the
backend reports is not guaranteed to be one `RepoLocation::parse` accepts (it uses
`to_string_lossy`, so a non-UTF-8 path would not even round-trip). Fix: the location type
lives in one place and both `Display` and parse come from it; a round-trip test holds it.

### 1.4 Four implementations of "write temp, rename durably"

- `backend.rs` `AtomicFile` / `write_atomically`: `<stem>-tmp-<128-bit hex>`, 128 retries,
  sync, then `durable::publish_file` / `publish_noclobber` / `rename`.
- `crates/hodd/src/status.rs`: `.hodd-status.tmp-<RunId>`, `File::create_new`, then
  `durable::replace_file`, own cleanup on error with a warning.
- `crates/hodd/src/journal.rs`: `.runs.jsonl.tmp-<RunId>`, same shape, own cleanup, silent.
- `crates/hodd/src/password.rs`: `.hodd-password.tmp-...` via `platform::write_private`,
  own retry loop, own cleanup.

Three naming schemes, three randomness sources (`randomness::fill`, `RunId::random`, the
password loop), three cleanup-on-error policies (drop guard that logs, `remove_file` that
warns, `remove_file` that ignores). `durable.rs` itself carries two publish paths:
`replace_file` (by path, used by hodd) and `publish_file` (by handle, used by `AtomicFile`);
the module doc on Windows says the handle-based one is safer ("the file published is the
one written even if its temporary name was removed or reused"), yet the three hodd callers
get the weaker by-path one because `AtomicFile` is `pub(crate)`. Fix: make a public
`AtomicFile`-like type in `durable` parameterised by temp prefix and file creation options
(the password needs a private ACL), returning the `NotPublished`/`NotDurable` split; delete
the three hand-rolled loops. Enforceable with a textlint rule on `replace_file(` outside
`durable.rs`, or by not exporting `replace_file` at all.

### 1.5 Three ancestor-directory sync loops

- `local.rs` `write_file`: syncs parent and each ancestor up to `self.path` on every write.
- `local.rs` `create`: canonicalises the root and syncs every ancestor to `/`.
- `crates/hodd/src/lock.rs` `sync_ancestors`: every ancestor of the state dir.

Each restates the "does nothing on Windows" rule differently: `layout::sync_dir` is
`cfg(unix)` with a no-op otherwise; `durable::sync_dir` is `cfg(not(windows))` and absent on
Windows; `lock.rs` and `journal.rs` wrap their calls in `#[cfg(not(windows))]` themselves.
The cfg predicates disagree (`unix` vs `not(windows)`), harmless today, but there are two
truths. The `write_file` loop terminates by `dir == self.path`, a `Path` equality: a root
spelled with `..` or a different relative form than the parent chain yields would walk and
fsync every directory to `/` on every pack write (silent slowdown, not a failure). One
`durable::sync_up_to(dir, root)` with one cfg would own all of it.

### 1.6 Empty-parent convention spelled twice

`durable::sync_dir` maps an empty path to `.`; `durable::replace_file` and `journal.rs` also
do `parent().unwrap_or_else(|| Path::new("."))` before calling it. The `unwrap_or_else`
copies are redundant with the callee's rule and would diverge if one changed.

### 1.7 `CACHEDIR.TAG` and the 8-character id

Minor single-owner items worth noting as correct: `TEMP_INFIX`, `CONFIG_NAME`,
`dirname()` are each defined once and `is_cache_temp_name` is tested against `AtomicFile`
(`cache_temp_name_matches_atomic_file_writer`): this is the pattern the other findings
lack. Test strings `"-tmp-x"`, `"-tmp-live"` respell the infix in tests; harmless.

---

## 2. Values nobody can find, change, or trust

### 2.1 No injection point for the storage limits

Every ceiling in 1.2 is a `const`. Tests that want to exercise "file above ceiling" either
build a 256 MiB reply or fake the check (`listed_index_reads_clamp_the_advertised_size`
pattern-matches the exact constant in the script). `METADATA_DECODE_BUDGET` and the
exclusive-path fallback can only be tested by decoding more than 512 MiB / workers. A
`Limits` struct handed to `DecryptBackend::new` (defaulted in production) would let tests
shrink them. `STALE_TEMP_AGE` is the one that already has an injection point
(`remove_stale_cache_temps(root, max_age)`), and its test uses it; the cache still hard-wires
the constant in `Cache::new`, so the cache-level test cannot.

### 2.2 `Parallelism::get()` read ambiently inside `stream_sized`

The metadata worker count is a process global read at the call site, and the decode share
is `METADATA_DECODE_BUDGET / workers`. Both should be handed in; today a test of the
budget behaviour depends on whatever the global holds.

### 2.3 `extra_verify` defaults to true from the repo config

`ConfigFile::extra_verify()` is `unwrap_or(true)`; nothing in hodd sets it, so every blob
is compressed, encrypted, then decrypted and decompressed again on write. That may be the
intended policy, but it is a knob read from the repository file, not hodd config, with no
documentation in hodd's README of its cost. Flagging as "a switch with one value since it
was added" candidate (see 10.3).

---

## 3. One channel, one implementation

### 3.1 Cache failures go to two channels, inconsistently

`cache.rs`:
- `report_cache_write_failure` logs `warn!` and also sends `RepositoryWarning::CacheWriteFailed`
  (the supervisor counts it). Two channels for one event, by design ("details are already in
  the log").
- `list_with_size` eviction failure (`remove_not_in_list`): `warn!` only, no sink.
- `remove` eviction failure: `warn!` only.
- `write_bytes` "not caching ... id mismatch": `warn!` only. This is a store write whose
  content does not hash to its id, i.e. a caller bug or memory corruption, and it is logged
  at the same level as a full disk and otherwise ignored; the store write already succeeded
  with the wrong content under that id.
- `layout::remove_stale_in_root`: `warn!` per failure, `debug!` per removal.

The `backup-write-warnings` textlint rule in `brokkr.toml` routes `warn!` in the archiver,
blob and indexer code to the backup diagnostics; the backend directory is not in its
`paths`, so these are uncovered. Either add `crates/hodd-repo/src/backend/**` to the rule and
route every cache event through `ReadWarningSink`, or decide the cache is log-only and drop
`CacheWriteFailed`. Enforceable by extending that rule.

### 3.2 Short ids in errors an operator must act on

`Id`'s `Display` writes the first 8 hex characters. Almost every error in scope uses
`id.to_string()`: `check_id` (file damaged or misplaced), `check_at_most`, `check_range`,
the cache read/remove errors, `RecoveredRead`, every `decrypt.rs` blob/file error. Some use
`to_hex()`: `existing_file_conflict`, `parse_file`. So the "this repository file is damaged"
message names a prefix the operator has to resolve, while the less urgent conflict message
names the full id. Damage messages should carry the full id (or the path). Enforceable by a
clippy `disallowed_methods`-style ban is not possible on `to_string` for one type, but a
textlint rule on `attach_context\("id", id\.to_string\(\)\)` would hold it; better, a
`attach_id(tpe, id)` helper used everywhere.

### 3.3 Mixed `{tpe:?}` and `{tpe}` and `tpe:id` vs `tpe,id`

`RecoveredRead` formats `"{tpe:?},{id}"`, `report_cache_write_failure` `"{tpe:?},{id}"`,
the error templates `"{tpe}:{id}"`. Same subject, three spellings in one file. Cosmetic, but
it is operator-facing text assembled at each site.

### 3.4 Mislabelled trace

`Cache::remove` traces `"cache writing tpe: ..."` (copied from `write_bytes`).

### 3.5 Nothing logged when stale-temp eviction is skipped

`remove_stale_cache_temps` returns silently when `CleanupDir::root` fails (openat2 missing,
any symlink anywhere in the absolute cache path, `/proc` absent) or on Windows when any
ancestor cannot be opened exclusively. The doc says "skip eviction when safe traversal is
unavailable", but nothing says it was skipped, so temp files then accumulate with no signal
(see 8.1). One `debug!`/`warn!` at the skip would make it observable.

---

## 4. Errors

### 4.1 `.expect()` in a `Result` function

`local.rs` `write_file`: `size.try_into().expect("size too large for u64")`. usize to u64
cannot fail on any supported target, so it is dead rather than dangerous, but it is exactly
what the workspace lints ban (hodd-repo opts out of them). `u64::try_from(size)?`-style or
`size as u64` with a cast allowance.

### 4.2 Node name unescape errors swallowed

`node.rs` `name_bytes` falls back to the escaped bytes when `unescape_filename_bytes` fails;
`name()` on Windows returns the stored (escaped) name when the WTF-8 decode fails. A damaged
or unexpected name in a tree therefore sorts by its escaped form and restores under its
escaped spelling, with nothing logged and no error. For tree ordering this changes the
serialised tree; for restore it silently produces a wrong filename. These should surface
(at least once per tree) rather than degrade.

### 4.3 Cache-eviction errors lose their aggregate

`remove_not_in_list` collects every removal error into `CacheRemovalErrors`, which the
only caller (`list_with_size`) then flattens into one `warn!` line. The careful aggregation
buys nothing. Either report each, or stop collecting.

### 4.4 `commit` returns `Ok(true)` when the hard-link fallback ran

In `AtomicFile::commit` (non-Windows, no-replace), `publish_noclobber` returns `Ok(false)`
for "linked, original still present"; `commit` maps any `Ok(moved)` to `Ok(true)` and lets
`TempPath` drop unlink the original. Correct, but the `durable` doc says the caller "must
remove it before syncing the directory", and here the removal happens on drop after the
return, while `local.rs` syncs the directory after `write_atomically` returns, so the order
holds only because `write_atomically` consumes the `AtomicFile`. That is an ordering
invariant held by ownership flow rather than stated anywhere in `commit`; worth a comment
or an explicit `remove` inside `commit`.

### 4.5 Dry run returns a zero id

`DryRunBackend::hash_write_full` returns `Id::default()` in dry run; `write_new`,
`write_bytes`, `remove`, `create` return `Ok(())`. Any caller that uses the returned id (the
snapshot id, an index id) gets all zeros; `worker.rs` guards the snapshot id with
`!job.dry_run`, i.e. the caller has to know. Returning the real hash (it is computed by
`encrypt_file` anyway, except here it short-circuits before encryption) would remove the
special case; `process_data` already does the full compress-and-encrypt work in dry run.

---

## 5. Policy invented per call site

### 5.1 Read-ceiling enforcement written three times in one crate

`LocalBackend::read_full_at_most`, `Cache::read_full_at_most` and (in hodd) the REST
client each implement "check metadata length, then `take(limit + 1)`, then check again".
The local and cache copies differ: the cache preallocates `len` and returns
`Ok(Err(len))` through a nested result, local does not preallocate. One helper
`read_at_most(file, tpe, id, limit)` in `backend.rs` would own it.

### 5.2 Range read written twice

`LocalBackend::read_partial` and `Cache::read_partial` are the same open / metadata /
`check_range` / seek / `read_exact` sequence with slightly different context attachment.
Same fix: one helper on `RepoLayout` or a free function.

### 5.3 Directory creation policy differs between local and cache

Local `write_file` creates the type dir with `create_dir` (never the root, "Does the
repository exist?"), then `ensure_shard_dir`. Cache `create_dir` uses `create_dir_all` for
the type dir, then `ensure_shard_dir`. Local `create` uses `create_dir_all` for each type
dir. Three rules for "make the directory a file goes in"; at least the local pair should
share one.

### 5.4 Validation of names coming off storage

Listing is strict and canonical-name-only (`list_files`), shard spelling is checked in
listing and in `ensure_shard_dir`, and the published name is re-checked via
`has_entry_named` in `write_file`. That is a well-owned policy. But `has_entry_named` reads
the entire directory on every no-replace collision and on every `ensure_shard_dir` call that
finds the shard existing, i.e. on every pack write into an existing shard (256 shards of a
large repository each hold thousands of packs). Not a hygiene fault, but an O(n) directory
scan per write that nobody would guess from the call site. Flagging per the "anything
surprising" clause.

---

## 6. Ambient dependencies

- `layout::remove_stale_in_root` reads `SystemTime::now()` directly (with an explicit
  `disallowed_methods` expect and a reason). The age cutoff is injectable, the clock is not;
  tests work around it with `Duration::ZERO`. Acceptable as documented, but the clock could
  be passed in with the age.
- `AtomicFile::new` reads `crate::randomness::fill` directly; hodd's temp writers use
  `RunId::random`. Two randomness sources for the same purpose (see 1.4).
- `stream_sized` reads `Parallelism::get()` (see 2.2).
- `durable::win::wide_absolute` and `remove_stale_cache_temps` call `std::path::absolute`,
  i.e. the process working directory, for relative paths. With a relative cache dir the
  eviction root depends on the cwd at open time.

---

## 7. Shared state and locking

### 7.1 `KeyedLock` is held across store I/O

`CachedBackend::read_full_cached` and `read_partial_checked` hold the per-id lock across the
entire store read, including the REST client's retries and backoff. For one id that is the
point (single-flight fill). But `write_bytes` also takes the same lock after the store
write, and `remove` takes it; a stalled fill of one pack blocks a concurrent remove of that
pack for as long as the REST retry budget allows. Probably acceptable; worth a doc line on
the lock stating that it is held across network I/O.

### 7.2 Cache eviction races another process's fill

`Cache::remove_not_in_list` lists the store, then lists the cache, then removes cache files
missing from the store listing. A second process sharing the cache root (the doc in
`Cache::new` says configs may share a state directory and `hodd snapshots` opens without the
run lock) can write a new pack to the store and the cache between those two listings; the
first process then evicts a good cache copy. Harmless to correctness (the cache is
verified on read), costs a refill. The safety here rests on "the cache is only a cache",
which is true but unstated at that function.

### 7.3 Windows `CleanupDir` pins every ancestor with read-only sharing

On Windows `remove_stale_cache_temps` opens every ancestor from the drive root down with
`FILE_SHARE_READ` only. That open fails if any other process currently has one of those
directories open with write or delete access, and while held it prevents any other process
opening them with write or delete access (e.g. renaming or deleting `C:\ProgramData\...`
by another service during cache open). Unproven on Windows like all `cfg(windows)` code
here; it is the kind of thing that will show up as "eviction never runs" (silently, 3.5) or
as another service's sporadic sharing violation.

### 7.4 `MetadataBudget` exclusive path

A reader whose file exceeds its share drops the read lock and takes the write lock, then
decodes up to `MAX_DECODED_FILE` (16 GiB). The "budget" therefore bounds the parallel
case only; one large index can still allocate 16 GiB. The doc states the accounting scope
honestly. Noting it under 8 as well.

---

## 8. Unbounded growth

### 8.1 Temp files in a local repository are never removed

By design (`write_atomically` doc: restic shares the `-tmp-` prefix, so hodd leaves them).
Every killed writer leaves a full-size pack temp in `data/xx/`. Nothing reports them. A
`hodd` check that counts and reports (not deletes) old `-tmp-` files would make the growth
visible. Same for the cache when eviction is skipped (3.5).

### 8.2 Cache directories per repository id grow forever

Documented in `Cache::new`: directories of other repository ids are never removed. One per
repository ever opened with that cache root. Bounded by operator behaviour, not by code,
and nothing reports their size.

### 8.3 `KeyedLock` map

Entries are removed when the last holder drops, so the map is bounded by concurrent
holders. Fine. Noting that the removal check (`strong_count == 2`) is done under the map
lock but after releasing `held`; a waiter that cloned the `Arc` keeps the count above 2,
so it is correct.

### 8.4 `ListedStream` buffer

`sync_channel(0)`: rendezvous, bounded. Fine.

### 8.5 Decode memory

See 7.4: per-file decode ceiling is 16 GiB, stored ceiling 256 MiB, budget 512 MiB for the
parallel portion. A damaged or malicious index near the stored ceiling that inflates near
the decode ceiling is bounded only by 16 GiB.

---

## 9. Secrets in diagnostic output

- `DecryptBackend`'s `Debug` redacts the key explicitly. Good.
- `dyn WriteBackend` `Debug` prints `location()`; the REST location strips userinfo
  (`rest.rs`), the local one is a path. Fine.
- Paths of cached and local files go into error context; these are repository file paths,
  not source paths. Fine.
- `node.rs` `NodeErrorKind` variants carry `file_name` and a cloned `Chars` iterator of the
  source file name. Source file names are personal data on a file server; they reach error
  text. Expected for a backup tool, but the `chars: chars.clone()` field is a curiosity:
  the remaining unparsed characters of the name, carried in an error type. Probably
  upstream residue.

Nothing found that prints the password or key material.

---

## 10. Code that is no longer load-bearing

### 10.1 `RepositoryBackends`

A one-field wrapper around `Arc<dyn WriteBackend>`. Its own comment says "Retained for
hodd-source integration tests that construct repositories directly", yet production
(`crates/hodd/src/repo.rs`, `repository.rs`) uses it too. Upstream had several backends in
it (repo, hot, cache); hodd removed all but one. It is pure indirection now: replace with
the `Arc` directly. The comment is also wrong (it is not test-only).

### 10.2 `compression_level_range` / `max_compression_level`

Two public functions over the same `Level::MAX`. Check callers before deleting; at least
one is likely upstream residue.

### 10.3 `DryRunBackend` and its `dry_run: bool`

A wrapper constructed in one place (`commands/backup.rs`) with a flag that, when false,
makes every method a pass-through. When the flag is false the wrapper is dead weight; a
`Option`-free construction (wrap only when dry-running) would remove the switch. Minor.

### 10.4 `Cache::read_full` is `cfg(test)`; `Cache::location`, `Cache::dir`,
`Cache::list_with_size` are `pub`

The `Cache` type's public surface is wider than its users; check whether anything outside
the crate reads `location()`/`dir()`. `ReadBackend::list` has a default and `LocalBackend`
overrides it only to pass `sized = false`; fine.

### 10.5 `ALL_FILE_TYPES` excludes Config

Named "all" but holds four of five types. Used for directory creation and cleanup, where
Config is special. The name misleads every new reader; `DIRECTORY_FILE_TYPES` would not.

### 10.6 `very_file` / `very_data`

Typos of "verify", inherited from upstream. Trivial; renaming costs nothing.

### 10.7 `durable::replace_file` Windows doc vs `publish_file`

Two Windows rename entry points (`replace_by_path`, `publish`) share `rename`; the by-path
one exists only for hodd's callers (1.4). If those move to the handle-based writer, the
by-path one and `ReplaceError::NotDurable`-on-Windows-never-returned documentation go away.

---

## 11. Where production code assumes it runs

### 11.1 Linux stale-temp eviction requires openat2 and `/proc`

`CleanupDir` uses `SYS_openat2` (kernel 5.6+) with `RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`,
then re-enters the opened directory by the path `/proc/self/fd/N`. On an older kernel, in a
container without `/proc`, or with any symlink anywhere in the absolute cache path (e.g.
`/home` -> `/data/home`, common), eviction silently never runs (3.5, 8.1). Silent
degradation. The eviction could use `openat`/`unlinkat`/`fdopendir` on the fd directly
rather than `/proc` paths, and report a skip.

### 11.2 macOS and other Unix: no eviction at all

`remove_stale_cache_temps` is a no-op off Linux and Windows. Not a deployment target, but
the doc for `write_atomically` says "the cache evicts such leftovers when it is opened"
without the platform qualifier.

### 11.3 Windows long paths

`durable::win::wide_absolute` does not add the `\\?\` prefix (documented as an open
limitation, with the helpers in `hodd_vss::path` unreachable because of the dependency
direction). A cache or local repository path past `MAX_PATH` relies on system long-path
support; without it every publish fails. The dependency direction forces the duplication
if fixed here; the fix would be a small shared path crate both depend on.

### 11.4 Windows directory durability

`layout::sync_dir` and `durable` document that a newly created directory's entry is not
made durable on Windows. Stated as an open limitation; noting it as a host assumption
(NTFS write-through semantics) that the code cannot detect.

### 11.5 `LocalBackend::new(impl AsRef<str>)`

The local backend takes a `str`, so non-UTF-8 repository paths are unrepresentable on
Unix, and every test caller does `.to_str().unwrap()`. Should take `impl Into<PathBuf>`.

### 11.6 Case-insensitive filesystems

Handled deliberately (uppercase shard refusal, `has_entry_named`). Good.

### 11.7 Writes outside owned locations

Every write in scope goes to the repository root or the cache root it was handed, plus
`CACHEDIR.TAG` in the cache root's parent (`path.parent()` of `<cache>/<id>`), which is the
configured cache dir. No writes into build output or other tools' directories. The one
crossing is intentional and guarded: the cache refuses a root holding a repository config,
and eviction refuses one too, so a cache pointed at a local repository does not touch
restic's temps.

---

## Lateral findings

- `worker.rs` vs `decrypt.rs` snapshot ceilings (1.1) is the one concrete bug-shaped item.
- `CachedBackend::write_bytes` writes to the store before checking that the content hashes
  to `id` (it checks only to decide whether to cache). A content-addressed store accepting
  bytes under the wrong id is repository damage; the check belongs before the store write,
  as an error, in the layer that knows ids are content hashes. Today the caller bug is
  logged as "not caching" at warn and the damage is committed.
- `LocalBackend::write_file` on a no-replace collision reads the whole existing file back
  to compare (`check_existing_file`), for every duplicate pack write; the REST client does
  the same through `check_existing`. Both are the same policy (idempotent retry) written
  twice with different buffer sizes.
- `ScriptedBackend::with_call_count` asserts calls never exceed the count but never asserts
  the count was reached, so "store read exactly once" tests prove only "at most once".
