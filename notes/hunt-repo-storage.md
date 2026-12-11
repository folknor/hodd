# Hunt: hodd-repo storage and format layer

Scope: `crates/hodd-repo/src/{backend.rs, backend/, backends.rs, backends/, repository.rs,
repository/, repofile.rs, repofile/, crypto.rs, crypto/, index.rs, index/, id.rs, error.rs,
progress.rs, lib.rs}`. Every file was read in full, along with `crates/hodd-repo/README.md`,
`Cargo.toml`, `crates/hodd-repo/Cargo.toml` (lints), `brokkr.toml`, and the hodd call sites
each question led to (`crates/hodd/src/repo.rs`, `rest.rs`, `worker.rs`).

Existing enforcement I took as the baseline: `crates/hodd-repo/Cargo.toml` `[lints]`
(upstream rustic_core's set: pedantic/nursery warn, `dead_code` warn,
`literal_string_with_formatting_args` **allowed**), the crate-level allows in `lib.rs`, and
the windows-msvc clippy sweep in `brokkr.toml`. There is no `clippy.toml`, so no
`disallowed-methods` / `disallowed-types` rule exists anywhere. `dead_code` cannot see
anything reachable from the `pub use` list in `lib.rs`, and most of the dead code below
is public for that reason.

The findings are grouped by the brief's eleven questions and are not ranked.

---

## 1. One value, one owner

### 1.1 Repository layout names are spelled outside `FileType::dirname`
`FileType::dirname()` (`backend.rs:300`) is meant to own the on-disk names. Other sites
spell them again:
- `"data"`: `backends/local.rs:95` (`base_path`: `self.path.join("data")`) and
  `local.rs:554, 560` (`create`: `join("data")`), alongside `tpe.dirname()` in the same
  file at `local.rs:96, 207, 436, 542`.
- `"config"`: `local.rs:102` (`filename`), `local.rs:214` (`list_with_size_inner`), plus
  `crates/hodd/src/rest.rs:118, 865` and `crates/hodd/src/repo.rs:43`. That is five
  literal copies next to `FileType::Config.dirname()`.

Nothing has diverged yet. Fix: have `FileType` own the full relative path
(`fn rel_path(self, id) -> PathBuf`, plus a `sharded()` predicate), and let both backends
and the cache join it. Enforceable: a text rule in the check run that rejects
`"data"`/`"config"`/`"keys"`/`"snapshots"`/`"index"` string literals in `backends/`,
`backend/cache.rs` and `crates/hodd/src/{rest,repo}.rs`. A cleaner option is a single
`RepoLayout` type that is the only producer of paths, which makes the bad spelling
unrepresentable.

### 1.2 The shard rule (`hex[0..2]`) has four owners
`cache.rs:535` (`dir`), `cache.rs:549` (`path`), `local.rs:95` (`base_path`) and
`layout.rs:200` (the listing's "wrong shard" check). The "is a shard name" predicate has
two more: the loose filter at `layout.rs:76` (`len()==2 && is_ascii_hexdigit`) followed by
the strict `is_shard_name` at `layout.rs:163`. Which types are sharded is decided
separately too: in the local backend only Pack is sharded (`local.rs:209`, `tpe ==
FileType::Pack`; `local.rs:451`), while the cache shards every type (`cache.rs:567`,
`list_files(.., true, ..)`). Fix: `Id::shard() -> &str` (or a `ShardName` newtype parsed
once) plus the `RepoLayout` above. Enforceable through the type: the shard has one
constructor.

### 1.3 The temporary-file naming rule has two owners that must agree
The writer builds `format!("{stem}-tmp-")` (`backend.rs:207`). The evictor recognises
`64 hex + "-tmp-"` (`layout.rs:266-272`) and hard-codes `64`, which is
`id::constants::HEX_LEN` restated, and `5`, the length of `"-tmp-"`. If either side
changes, stale-temp eviction quietly stops matching anything and nothing fails. Fix: one
`const TEMP_INFIX: &str` and `HEX_LEN` read by both. Enforceable: a unit test that runs
the name `AtomicFile::new` actually produces through `is_cache_temp_name`. Today's test
(`layout.rs:430`) builds the name by hand, so it does not cover this.

### 1.4 Crypto framing sizes (32-byte overhead, 16-byte nonce) are spelled at five sites
- `aespoly1305.rs:18` (`< 32`, plus the message "(32 bytes)") and `:20` (`[..16]`)
- `aespoly1305.rs:101, 108, 135, 139` (`16`, `+ 32`)
- `decrypt.rs:168` (`location.length < 32`, with the comment "nonce and MAC")
- `packfile.rs:27` (`COMP_OVERHEAD = 32`, whose own comment says "TODO: use from crypto mod")

Fix: `crypto::{NONCE_LEN, MAC_LEN, OVERHEAD}` in `crypto.rs`, read everywhere. That is
enforceable only by review or a text rule (a bare `32` is too common for a lint). Once
the constants exist, the packfile TODO already names the fix.

### 1.5 Error codes have no registry, and `C002`/`C003` are bare literals
The codes are spread over four files: `C001` is a literal in `aespoly1305.rs:118`; `C002`
is a literal in both `keyfile.rs:411` (where it is set) and `error.rs:340` (where it is
tested, `is_incorrect_password`); `C003` is a literal twice in `decrypt.rs:571, 624`;
`C004/5/8/9/10` are `pub const`s in `backend.rs:32-41`; `C006/7` are `pub const`s in
`keyfile.rs:23,27`. Allocating the next number means grepping, and `C002` already has
two writers. `hodd` keys its exit codes off one of these (`crates/hodd/src/repo.rs:78`),
so the codes are an operator-facing contract. Fix: a `#[non_exhaustive] enum ErrorCode`
in `error.rs`, with `attach_error_code(ErrorCode)` and `is_code(ErrorCode)`. Enforceable
through the signature: a typed parameter makes a string code unrepresentable.

### 1.5a The "key files passed over" line format has two owners
`keyfile.rs:469` writes `"\n  key {}: {problem}"` for the C006/C007 error text, and
`crates/hodd/src/repo.rs:115` writes the same format again for the open warning. Fix: one
`fn format_key_findings(&[(Id, String)])` exported by hodd-repo. This is only enforceable
by convention.

### 1.6 The local "repository exists" rule is restated by hodd, and the copies have diverged
`LocalBackend::list_with_size_inner` (`local.rs:213-245`) applies this rule:
`config` missing (including a dangling link) means no repository; any other stat error is
an error; a `config` that is not a regular file is an error. `crates/hodd/src/repo.rs:43`
restates it as `local.join("config").is_file()`, and that `is_file()` turns every stat
error (permission denied, I/O error) and a directory named `config` into
`Exit::RepoMissing` (exit 10, "repository does not exist"). The backend would report the
same states as errors (exit Fatal). **This divergence is a fact, not a prediction:** an
unreadable local repository is reported to the operator and the scheduler as missing.
Fix: the probe calls `LocalBackend::list(FileType::Config)` and classifies its error.
Enforceable by a test in `crates/hodd` that runs the probe against an unreadable root (on
Unix) and a `config` directory.

### 1.7 "Which file types the cache holds" is decided per call site
There are two `is_cacheable` predicates: `FileType::is_cacheable` (`backend.rs:311`) and
`BlobType::is_cacheable` (`blob.rs:45`). `CachedBackend` combines them differently at each
call site:
- `cache.rs:84`, `115` and `157` use `tpe.is_cacheable()` only. As a result,
  `list_with_size` purges only snapshot and index files (cached packs are never purged),
  and a full read of a tree pack bypasses the cache.
- `cache.rs:207`, `396` and `428` use `cacheable || tpe.is_cacheable()`.

That gives three separate cache policies for one cache. Fix: one
`fn caches(tpe, cacheable) -> bool` on `CachedBackend`, called everywhere. A better fix
is to make the cacheable bit a property of the request type (`Pack(BlobType)`) instead
of a loose `bool` that every `WriteBackend`/`ReadBackend` method takes and most
implementations ignore (`_cacheable` in `local.rs:341, 599, 626`). Enforceable through
the type.

### 1.8 The index flush cadence has two owners
`index/indexer.rs:20-22` (`MAX_COUNT = 50_000`, `MAX_AGE = 5 min`) and
`blob/packer.rs:57-59` (`MAX_COUNT = 10_000`, `MAX_AGE = 5 min`) are separate constants
for the same "flush pending work every 5 minutes" idea. The two `MAX_AGE` values match
today by coincidence, and nothing ties them together. Whether they should be tied is an
intent question. If they should, one constant; if not, the names should say so.

### 1.9 scrypt parameters: the generator and the limits are separate owners
`KeyFile::generate` uses `scrypt::Params::RECOMMENDED` (`keyfile.rs:202`). The reader's
refusal limits are `MAX_SCRYPT_MEMORY`/`MAX_SCRYPT_WORK` (`keyfile.rs:34,38`). Their
comment says rustic keys use 128 MiB and stay under the limit, but nothing checks it. If
the `scrypt` crate raises `RECOMMENDED`, hodd writes key files it then refuses to open
(C006). The fix is a unit test: `envelope_problem()` of a freshly generated key file is
`None`. Fixing hodd's own write parameters in a const instead of borrowing the crate's
"recommended" would remove the dependency entirely.

### 1.10 Error message conventions for one event differ between the two file stores
Some examples. "Range past end of file" is `ErrorKind::InputOutput` in the cache
(`cache.rs:729`) and `ErrorKind::Backend` in both the local backend (`local.rs:380`) and
the cache fill (`cache.rs:268`). A failed read is `ErrorKind::Backend` in the local
backend (`local.rs:312`) and `InputOutput` in the cache (`cache.rs:653`). See §4 for the
consequence. The fix is the shared `io_err` helper. It already exists twice, as identical
private copies (`backend.rs:195`, `layout.rs:19`), which is another duplication:
centralise it once and use it from `local.rs` and `cache.rs` too.

---

## 2. Values nobody can find, change, or trust

### 2.1 No inventory of this layer's tunables
The knobs are scattered where each was first needed, with no injection point:
- `repository.rs:44-50`: blob cache `ESTIMATED_ITEM_CAPACITY = 32`,
  `WEIGHT_CAPACITY = 32 MB`, with `// TODO: Make cache size (32MB currently) customizable!`
  at `repository.rs:539`.
- `index/indexer.rs:20-22`: `MAX_COUNT`, `MAX_AGE`.
- `backend/layout.rs:262`: `STALE_TEMP_AGE = 24 h`.
- `backend/decrypt.rs:36`: `MAX_DECODED_FILE = 16 GiB`; `decrypt.rs:45`:
  `MAX_INITIAL_CAPACITY = 1 MiB` (a function-local const).
- `repofile/keyfile.rs:34-41`: scrypt memory and work ceilings.
- `decrypt.rs:325`: `bounded(0)` stream channel; the read parallelism is rayon's global
  pool (see §11.3).
- `repofile/configfile.rs:17-41`: pack and chunk defaults. These are format defaults
  rather than tunables, but they sit beside the tunables in identical-looking
  `constants` modules.

Each module has its own private `mod constants`. A person tuning this system has no single
place to look, and tests cannot shrink any of these values: the indexer's 5-minute age
flush cannot be exercised without waiting 5 minutes, and stale-temp eviction is tested
only because `remove_stale_cache_temps` happens to take its age as a parameter. Fix: a
`RepoTunables` struct in `RepositoryOptions` (or one `tunables.rs` holding every value,
with format constants kept apart), passed down. The `Indexer` and `CachedBackend` would
take it in their constructors. Enforceable structurally: a rule (text check) that
`const` items of type `Duration` or size live only in that module.

### 2.2 Local-backend options are untyped and an unknown one is only warned about
`LocalBackend::new(path, impl IntoIterator<Item=(String,String)>)` (`local.rs:53-79`)
matches `"post-create-command"`/`"post-delete-command"` by string and gives
`warn!("Option {opt} is not supported! Ignoring it.")` for anything else. A typo in a hook
name is accepted at startup and the hook silently never runs. hodd hands the same
`BTreeMap` to either `RestBackend::new` or `LocalBackend::new`
(`crates/hodd/src/repo.rs:18-27`), so an option meant for REST is "not supported" on local
and the reverse. Also, `new` documents "If the directory could not be created" as an error,
but it never fails. Fix: a typed `LocalOptions { post_create: Option<CommandInput>, .. }`,
with hook commands parsed (shell words) at construction rather than on every write
(`local.rs:165`, see 2.3), and unknown keys refused. Enforceable through the type (serde
`deny_unknown_fields`).

### 2.3 Hook commands are validated at first use, hours in
`call_command` (`local.rs:145-200`) builds an `AhoCorasick` automaton and shell-parses the
command on every file written. A malformed command (unbalanced quote) is found only at the
first write and then only warned about (`local.rs:511, 518, 640`), so a backup whose hooks
never run reports success. Fix: parse once at construction and refuse at startup.

### 2.4 `ConfigFile::extra_verify()` defaults to `true` in the getter, not in the type
`configfile.rs:234-236`: `self.extra_verify.unwrap_or(true)`. The default lives in the
accessor, so any reader of the raw field (`commands/config.rs:304` writes it) has to know
the default separately. The same holds for every `Option<…>` field whose default is
applied in a getter (`chunk_size`, `packsize`, `zstd`). That is how restic's format
works, so the duplication is forced. What keeps the copies in step is only that every
reader goes through a getter. Enforceable: make the fields `pub(crate)` so external code
must use the getters.

---

## 3. One channel, one implementation

### 3.1 Logging levels for the same event class are inconsistent
Cache failures are logged with `warn!` (`cache.rs:87, 177, 229, 262, 306, 336, 353, 401,
406, 431`), with three different text shapes: "Error in cache backend writing …",
"cached … is unusable …", "not caching …". Stale-temp failures use another prefix
("cache: cannot …", `layout.rs:287`). Key-file problems are deliberately not logged at all
(README). `Indexer::add` warns on clock errors (`indexer.rs:120`), and
`SnapshotSummary::finalize` warns "ignoring Datetime error" with no snapshot identified
(`snapshotfile.rs:325, 330`). Fix: one cache-diagnostic helper (`fn cache_warn(op, tpe,
id, err)`) so every cache line has the same shape and identifiers. Enforceable only by
review.

### 3.2 Lines that omit the identifiers needed to act on them
- `Id`'s `Display` truncates to 8 hex characters (`id.rs:78`). Every
  `.attach_context("id", id.to_string())` therefore puts a short prefix into operator
  text: `check_id` (`backend.rs:96-97`, both `id` and `actual`), `check_at_most`
  (`backend.rs:165`), `cache.rs` throughout, `decrypt.rs:175-211`, `index.rs:177`,
  `read_first`'s warning (`index.rs:198-202`, pack and blob ids). Other sites in the same
  layer deliberately use `to_hex()` (`check_existing`, `backend.rs:57`; `get_file_at_most`,
  `decrypt.rs:253`; `keyfile.rs:469`). `docs/design.md` line 511 already records that
  status and the journal must use full ids for this reason. An operator who gets "Repository
  file pack:3b25ec6d does not match its id" has to grep a 2-level directory to find the
  file. Fix: make `Display` the full hex (there is a separate `short()` for when brevity is
  wanted). Enforceable through the type: once `Display` is full, nothing can print a short
  id by accident.
- `NoProgress::finish` logs `info!("finished.")` with no subject (`progress.rs:171`).
  `NoProgressBars::progress` logs the prefix at info, and `to_indexed_ids` passes `""`
  (`repository.rs:570`), so it logs an empty info line. hodd uses `NoProgressBars` for
  `get_all_snapshots` in `commands.rs:147` and `supervisor.rs:183`. Fix: give every
  progress a subject, and drop the bare "finished.".
- `repository.rs:317`: `info!("using no cache")` is also logged when the cache failed to
  open (see 4.1). The line cannot tell "disabled" from "broken".

### 3.3 Operator text assembled ad hoc with stale or foreign guidance
- `cache.rs:469`: "please set the environment variable XDG_CACHE_HOME or HOME!". On
  Windows, `dirs::cache_dir()` uses `FOLDERID_LocalAppData`, so this advice is wrong on
  the only production platform.
- `local.rs:313`, `350`, `358`, `405` ("Please check the file and try again") and `632`
  ("Please check the file and remove it manually") are upstream rustic CLI advice.
- `decrypt.rs:570, 624`: "You can also run `restic check --read-data`", the same
  sentence in two places.
- `repository.rs:191`: "More than one repository found for `{name}`. Please check the
  config file." This branch is unreachable for both backends, since `list(Config)` returns
  at most one entry.

### 3.4 Placeholder substitution in error text is stringly typed and unchecked
Guidance strings carry `{key}` placeholders filled from `attach_context`
(`error.rs:192-215`, `369-385`). A placeholder with no matching context prints literally,
and a context value that contains `{other_key}` (for example a path) is rewritten by a
later substitution, because replacement is iterative over the already-substituted string
(`error.rs:376-382`). The clippy lint that would catch format-looking literals is turned
off crate-wide (`lib.rs:50`, `Cargo.toml:90`). Fix: substitute in one pass over the
template, never over values. Enforceable by a test that walks the source for
`RusticError::new(` literals and checks that each `{x}` has an `attach_context("x"`. That
is crude but mechanical. A builder macro that takes `key = value` pairs and builds the
template would make the mismatch a compile error.

---

## 4. Errors

### 4.1 Cache open failures are swallowed
`repository.rs:309-311`: `Cache::new(config.id, self.opts.cache_dir.clone()).ok()`.
Permission denied, a full disk, or a failure to write `CACHEDIR.TAG` all silently turn
into "using no cache" at info level. hodd always configures a cache directory
(`crates/hodd/src/worker.rs:112`, `supervisor.rs:182`), so the operator's explicit setting
degrades with no warning, and every tree pack is fetched over the network on each run.
Fix: return the error (or at least `warn!` with the error) when a cache directory was
given explicitly. Enforceable only by review. Clippy has no lint for `.ok()` discarding a
`Result` with a payload.

### 4.2 Repository damage is labelled as an internal bug
- `decrypt.rs:127-133`: a blob whose decoded length differs from its index entry is
  `ErrorKind::Internal` plus `.ask_report()` ("This may be a bug in hodd"), but a damaged
  pack or index causes it.
- `decrypt.rs:49-65` (`decode_at_most`): zstd corruption is `ErrorKind::Internal`.
- `decrypt.rs:247` (`get_file_at_most`): JSON that does not parse is
  `ErrorKind::Internal`.
- `decrypt.rs:526-529` (`decrypt_file`): an unknown format byte is `Unsupported`, "Decryption
  not supported". Decryption succeeded; the plaintext is the problem.

These carry the right error *codes* (C009 is added by the callers) but the wrong *kinds*,
and the kind is what `Display` leads with ("hodd encountered an error related to
`internal operations`"). Fix: `ErrorKind::Verification` or `Repository` for data from
storage. `ask_report` should be reserved for invariants hodd itself owns.

### 4.3 Panics on input an operator controls
- `local.rs:159`: `filename.to_str().unwrap()` in `call_command` panics on a non-UTF-8
  repository path when a hook is configured. On Windows this is reachable only through
  unpaired surrogates. On Unix (where the tests run) it is reachable with any non-UTF-8 path.
- `cache.rs:520-524`: `Cache::location()` does `to_str().unwrap()` on the configured cache
  directory and is called unconditionally (`repository.rs:315`). The code carries a
  `TODO: Does this need to panic?`.
- `node.rs:249, 269`: `NodeType::to_link` panics on a non-symlink. That is a caller
  invariant, but it is public API.
- `index.rs:341-350`: `GlobalIndex::into_index` sleeps 100 ms and then
  `expect("index still in use")`; see 7.1.
- `binarysorted.rs:77, 224`: `expect("pack count doesn't fit into u32")` on data read from
  the repository (index files). It is unreachable in practice, but it is a panic, not a
  refusal.

### 4.4 Arithmetic on index data can overflow
`packfile.rs:152-158` (`blob_pack_bytes`: `blob.location.length + ENTRY_LEN`) and
`packfile.rs:185-189` (`pack_size` fold) add `u32` values read from index files. An index
entry with `length` near `u32::MAX` panics in a debug build and wraps in release (the
workspace sets no `overflow-checks`). `binarysorted.rs:216` widens to `u64` only after the
`u32` addition. Fix: compute in `u64`, or `checked_add` and refuse the entry. Enforceable
by `clippy::arithmetic_side_effects` scoped to `repofile/` and `index/` (an `#[warn]` on
those modules).

### 4.5 One bad index file fails the whole index load; one bad snapshot file does not
`GlobalIndex::new_from_collector` (`index.rs:302-303`) propagates the first `Err` from
`stream_all::<IndexFile>`, so a single damaged index file (C004/C009) makes every backup
fail. `SnapshotFile::list_all` deliberately tolerates the same class of damage
(`snapshotfile.rs:626-657`, `get_file_checked`). The rule for "a listed file whose bytes
are bad" is invented per call site. Each choice may be right: a missing index entry costs
only dedupe, which argues for skipping and warning, while restic itself fails on a bad
index. The point is that the decision is made in two places with no shared vocabulary.
Fix: one `Listing<T>` result type (`ok`, `unreadable`) returned by `stream_all`, with each
caller stating its policy against that type.

### 4.6 A partial cache purge failure stops the purge
`Cache::remove_not_in_list` (`cache.rs:582-598`) returns at the first failing `remove`,
and the caller only warns (`cache.rs:85-91`). One undeletable cache file (held open by
antivirus on Windows) permanently stops the purge of every later id for that type. Fix:
attempt every removal and collect the errors.

### 4.7 Hook failures are only warnings
`local.rs:511, 518, 640`: a hook that fails (non-zero exit) is a `warn!`, and the write
or delete still succeeds. If hooks exist to replicate or notify, a backup "succeeds" with
replication silently broken. This is upstream behaviour; whether hodd wants it is an
intent question. hodd has its own pre/post hooks, so these backend hooks may not be wanted
at all; see §10.

---

## 5. Policy invented per call site

### 5.1 Read ceilings are chosen per caller, and most callers choose none
`read_full_at_most` exists, but the ceiling is picked at each site:
- `stream_all`: the listed size (`decrypt.rs:296-308`)
- `find_key`: the listed size (`keyfile.rs:453`)
- `Repository::open` reads the config with `read_full`, **no ceiling** (`repository.rs:223`)
- `get_file` → `u32::MAX` (`decrypt.rs:231`), which is what `get_snapshot`
  (`snapshotfile.rs:559`) uses for the parent snapshot
- `stream_list` → `u32::MAX` (`decrypt.rs:352`)
- `CachedBackend::read_full` → `u32::MAX` (`cache.rs:111`)

The REST backend honours the ceiling before buffering (`crates/hodd/src/rest.rs:367`), so
the uncapped sites are the ones where a misbehaving server can make hodd allocate up to
4 GiB per file. Fix: make the ceiling a required argument of every whole-file read (no
`u32::MAX` default), so each caller has to state where its bound comes from. The config
has a natural one: restic configs are well under a kilobyte. Enforceable through the
signature: remove `read_full` and `read_full_verified` from the trait, or make them
`#[deprecated]` with a lint gate.

### 5.2 Range validation is implemented three times
"Is `offset+length` inside the file" is checked in `local.rs:378-387`, `cache.rs:727-738`
and `cache.rs:266-278`, with different kinds and texts (see 1.10). Fix: one
`check_range(tpe, id, offset, length, file_len)` in `backend.rs`, next to `check_at_most`.

### 5.3 Directory sync policy differs between the two stores
The local backend syncs up to the root (`local.rs:490-504`); the cache syncs nothing (it
is documented: a lost cache file is fetched again). That is fine as policy. But the
"create type dir, ensure shard" sequence is also implemented separately: `local.rs:436-453`
uses `create_dir` + `ensure_shard_dir` (strict about links), while `cache.rs:787-800` uses
`create_dir_all` (follows links, accepts uppercase shards that its own strict listing at
`cache.rs:567` then refuses). So the cache can **write** into a shard its listing errors
on, which disables `remove_not_in_list` for that type until someone fixes the directory
by hand. Fix: the cache uses `ensure_shard_dir` as well.

---

## 6. Ambient dependencies production logic should have been handed

- **Clock.** `ZonedDateTime::now()` is called in `SnapshotFile::default`
  (`snapshotfile.rs:435`), `SnapshotSummary::default` (twice, so `backup_start` and
  `backup_end` differ by construction, `snapshotfile.rs:301-302`),
  `SnapshotSummary::finalize` (`:321`), `SnapshotFile::from_options` (`:489`) and
  `KeyFile::generate` (`keyfile.rs:235`). `SystemTime::now()` is called in
  `Indexer::new/reset` (`indexer.rs:60, 69`, wall clock for an age measurement: a clock
  step backwards gives `Err`, which is turned into `ZERO` and warned) and in
  `remove_stale_cache_temps` (`layout.rs:306`). Fix: a `Clock` handed in through
  `RepositoryOptions` (or at least `Instant` for the indexer age). Enforceable:
  `clippy.toml` `disallowed-methods = ["jiff::ZonedDateTime::now",
  "std::time::SystemTime::now"]` with one allowed site.
- **Time zone.** `RusticTime::serialize_as<Timestamp>` uses `TimeZone::system()`
  (`repofile.rs:170`) to write node mtimes/atimes/ctimes in the host's local offset, and
  `parse_system` (`repofile.rs:92`) reads it. That is restic-compatible, and design §4
  notes it. But it means tree blobs, and therefore tree ids and dedupe, depend on the host
  time zone: the same files backed up on two hosts with different TZ settings, or across a
  DST change, produce different tree blobs. It is the same instant, different bytes, so a
  new tree is written each time. Fix: hand the zone in (or write UTC, if restic tolerates
  it, which it does when parsing). Enforceable via `disallowed-methods` on
  `jiff::tz::TimeZone::system`.
- **Hostname, argv.** `SnapshotFile::from_options` calls `gethostname()`
  (`snapshotfile.rs:476`) and `std::env::args_os()` (`:499`) when the options leave them
  unset. hodd sets `command` (`worker.rs:157`). Whether it sets `host` I did not trace;
  unless it does, the library reaches into the process. Fix: make them required inputs.
- **Randomness.** `Key::new`, `encrypt_data` nonces, `KeyFile::generate` salt and
  `Id::random` use thread `rng()` directly. Nonces and salts should stay on the OS CSPRNG,
  so this is not a fix target, but `Id::random_from_rng` (the injectable form) exists and
  nothing uses it (see §10).
- **Cache location.** `dirs::cache_dir()` is used as the fallback (`cache.rs:466`); see 11.1.

---

## 7. Shared state and locking whose safety is not structural

### 7.1 `GlobalIndex::into_index` waits on timing, then panics
`index.rs:341-350`: if the `Arc<Index>` still has other holders, it sleeps 100 ms and then
`expect`s that they are gone. Safety depends on other threads happening to drop their
clones within 100 ms. It is called by `drop_data` (`index.rs:353`, which only dead code
reaches today; see §10) and is public. Fix: delete it, or make `drop_data` build a new
index from a borrowed one. A join, not a sleep, should prove that the holders are gone.

### 7.2 Cache single-flight lock held across a whole network transfer
`CachedBackend::read_partial_checked` holds `lock_pool.blocking_lock(*id)` across
`self.be.read_full_into(...)` (`cache.rs:222-280`), which streams a whole pack from the
server with its retries. `read_full_verified_at_most` does the same (`cache.rs:170-189`).
This is single-flight by design, but the lock is per `CachedBackend` instance, and
`open_raw` wraps a new `CachedBackend` on every open (`repository.rs:314`). Two
repositories open in one process (supervisor and worker both open) share the directory
but not the lock pool. Safety across them rests on the atomic rename alone. That is
correct today, but it is the reason the lock pool provides no guarantee beyond deduplicating
work, and the comments should say so. Also, the pool is keyed by `Id` alone, not
`(FileType, Id)`. That is harmless because ids are content hashes, but it is an
unstated assumption.

### 7.3 `RepositoryOptions` and `DecryptBackend` state set by mutation after construction
`DecryptBackend::new` sets `zstd: None, extra_verify: false` and documents that they are
"directly set, where needed" (`decrypt.rs:511`). `open_raw` sets them
(`repository.rs:321-322`). Any other constructor site (tests; `open()` builds a second
`DecryptBackend` just to decrypt the config, `repository.rs:240`) silently runs without
compression or verification. `DryRunBackend::set_zstd`/`set_extra_verify` ignore the call
in dry-run mode (`dry_run.rs:134-144`), but the wrapped backend already has the values
set, so those branches decide nothing. Fix: constructor arguments, not setters. Enforceable
through the signature.

### 7.4 `Indexer` thread-shared through `Arc<RwLock<…>>` with save under a write lock
`SharedIndexer = Arc<RwLock<Indexer>>` (`indexer.rs:25`). `add` calls `save()`, which
writes an index file to the backend (network) while the caller holds the write lock, so
every `has()` reader blocks behind an upload. This is a lock held across a blocking call.
The callers are in the packer (another hunter's scope); flagged here because the type is in
mine.

---

## 8. Unbounded growth

- **The cache is never size-bounded, and cached packs are never evicted.** Only snapshot
  and index files are purged on listing (`cache.rs:84`, `tpe.is_cacheable()`). Tree packs
  enter the cache through `read_partial_checked` and `write_bytes` and stay forever: after
  restic prunes on the NAS, the deleted packs live on in every client's cache. The comment
  at `cache.rs:508-509` acknowledges that "the per-type purge does not cover cached packs".
  Cache directories of other repository ids (a re-initialised repository) are never
  removed either. On a Windows server this grows `%ProgramData%`-style state without bound.
  Fix: purge packs against `list(Pack)` (one listing per backup is already cheap on
  rest-server), and remove sibling repo-id directories older than N days.
- **Uncapped whole-file reads** (5.1): config, parent snapshot and `stream_list`.
- **`Indexer::indexed`** (`indexer.rs:42`) accumulates every blob id indexed during a run
  and is deliberately not cleared by `reset()`. It is bounded by the backup's size, so it
  is not a defect, but it is the unbounded set in this layer.
- **`SnapshotListing.unreadable`** holds a full `RusticError` (with backtrace capture) per
  bad file. It is bounded by the snapshot count; noted only for completeness.
- **`Fill.range`** grows only as bytes arrive and is capped by the pack size. It is fine,
  and it is the right pattern for the rest of 5.1.

---

## 9. Secrets or personal data in diagnostic output

### 9.1 Master key material has a derived `Debug` along the whole ownership chain
- `crypto::aespoly1305::Key` derives `Debug` (`aespoly1305.rs:37`), so `{:?}` prints all
  64 key bytes.
- `MasterKey` and `Mac` derive `Debug` (`keyfile.rs:246, 261`); their fields are the key.
- `DecryptBackend<C>` derives `Debug` (`decrypt.rs:480`) and includes `key`.
- `OpenStatus` (`status.rs:59`), `IndexedIdsStatus`/`IndexedFullStatus`/`IndexedTreesStatus`,
  and `Repository<S>` (`repository.rs:65`) derive `Debug`, so `format!("{repo:?}")` dumps
  the master key.
- `FoundKey` derives `Debug` (`keyfile.rs:415`).
- `Credentials` derives `Debug` (`credentials.rs:3`), so `{:?}` prints the **password** in
  clear.
- `Indexer` derives `Debug` and holds the `DecryptBackend`.

I found no current `{:?}` of these in production code. The safety depends on nobody ever
writing one, for example in a `debug!` or a `dbg!` during an incident. Fix: a hand-written
`Debug` for `Key` and `Credentials` that prints `"<redacted>"`, and nothing else needs to
change. Enforceable with a test (`format!("{:?}", Key::new())` contains no hex of the key)
or a newtype `Secret<T>` whose `Debug` is redacted, which makes the leak unrepresentable.

### 9.2 `Key::default()` is the all-zero key
`Key` derives `Default` (`aespoly1305.rs:37`), which gives an all-zero AEAD key. Tests use
it (`aespoly1305.rs:155, 164, 173`). `MasterKey::default()` is random, so the two
`Default`s mean opposite things. This is a footgun rather than a leak. Fix: remove
`Default` from `Key`.

### 9.3 Personal data in snapshot and key files is written by default
`KeyFile::generate` takes `hostname`/`username` (callers decide); `SnapshotFile` takes
`gethostname()` and `argv` by default (6). This is format-mandated, not diagnostic
output, and is noted only because argv can contain secrets if an operator passes one on
the command line. hodd sets `command`, so this applies only to the library default.

---

## 10. Code that is no longer load-bearing

"Unused" below means: no use in `crates/hodd`, `crates/hodd-source` or `crates/hodd-vss`
(I checked with `rg`), and within `hodd-repo` used only by other dead items or tests.
`dead_code` does not fire because each item is reachable from `lib.rs`'s `pub use`.

- **The `IndexedFull` state and its blob cache.** `Repository::to_indexed`,
  `into_indexed_with_index`, `IndexedFull`, `IndexedFullStatus`, `BytesWeighter`,
  `get_blob_cached`, `get_index_entry`, `constants::{ESTIMATED_ITEM_CAPACITY,
  WEIGHT_CAPACITY}` with their TODO, the `quick_cache` dependency, and `IndexType::Full` /
  `GlobalIndex::new` (used only by `to_indexed` and tests). hodd uses only
  `to_indexed_ids` (`worker.rs:129, 289`). This is upstream restore/VFS support, and
  restore is M6. If M6 will use it, keep it on purpose and say so in the README; otherwise
  delete it.
- **Index-state transitions.** `drop_index`, `drop_data_from_index`,
  `IndexedIds::into_indexed_tree`, `IndexedTreesStatus`, `GlobalIndex::drop_data`,
  `GlobalIndex::into_index` (7.1), `Index::drop_data` (used by tests), and
  `Repository::node_from_path` (hodd uses `node_from_snapshot_and_path`) and `get_tree`.
- **Prefix-id lookup.** `FindInBackend` (`backend.rs:489-539`),
  `Id::find_starts_with_from_iter`, `FindResult`, `FindUniqueResults`,
  `FindUniqueMultiple` (`id.rs:226-342`), `Repository::find_ids`, `get_snapshots`,
  `update_snapshots`, `SnapshotFile::update_from_ids`, and `fill_missing` (whose `filter`
  is always `|_| true`, so the parameter itself has one value). The README says the
  selection syntax was removed; this is its leftover plumbing.
- **Streaming wrappers.** `Repository::stream_files`, `stream_files_list`, `get_file`,
  `list`, and `DecryptReadBackend::stream_list` (used only by dead `fill_missing`).
- **Key and config management wrappers.** `Repository::add_key`, `delete_key`,
  `apply_config`, `key()`, `key_id()`, and `progress_spinner`/`progress_bytes` are unused by
  hodd. (The `commands/` functions behind them are the other hunter's scope; `init` uses
  some.)
- **`RusticError` fields that nothing sets.** `docs_url`, `existing_issue_urls`,
  `new_issue_url`, `severity`, `status` and their setters `attach_docs_url`,
  `attach_existing_issue_url`, `attach_new_issue_url`, `attach_severity`, `attach_status`,
  plus `overwrite_guidance`, `overwrite_context`, `overwrite_backtrace`, `RusticError::from`.
  Also the public enums `Severity` and `Status` (re-exported in `lib.rs:83`), and the
  `Display` branches for all of them (`error.rs:217-249, 275-283`). The README says error
  text "carries no default upstream documentation or issue destination", so these are
  confirmed dead by intent. `ErrorKind::{Vfs, MissingInput}` are never constructed, and
  `Other` is only the `Default`.
- **Compatibility shims for a version nobody runs.** `Id::from_hex`
  (`#[deprecated(since="0.14.0")]`, `id.rs:121`) and `StringList::sort` (a deprecated
  no-op, `snapshotfile.rs:873-876`). These are upstream's semver courtesies, and hodd has
  no external API consumers.
- **`Id` helpers.** `blob_matches_reader`, `as_u32`, `random_from_rng` (only through
  `random`), `RusticTime::parse_system`, and `crypto::hasher::hash_reader` (used by the
  packer and the dead `blob_matches_reader`).
- **`RepositoryBackends`** (`backend.rs:855-883`) wraps exactly one `Arc<dyn WriteBackend>`.
  The plural is left over from upstream's hot/cold split, which the README says was
  removed. Replace it with the `Arc` itself.
- **`WriteBackend::create`'s default `Ok(())`**: both real backends override it. A
  backend that forgets to override it silently creates nothing.
- **The `Repository::config_id` "more than one" branch** (3.3).
- **`DryRunBackend::set_zstd` / `set_extra_verify` branches** (7.3).
- **Local backend hooks** (`post-create-command`, `post-delete-command`, `CommandInput`,
  the `aho-corasick` and `shell-words` dependencies). Whether these are load-bearing is an
  intent question. hodd's config may pass them through `options`, and I did not confirm
  that any deployment uses a local repository with hooks. If none does, they are a second
  hook system beside hodd's own pre/post hooks, with the weaker failure handling of 4.7.
- **Doc claims about panics that cannot happen**: `Node::name` documents "Panics if the
  name is not valid unicode" (`node.rs:386-388`), but it never panics.

The evidence for each is a repo-wide `rg` over `crates/`. The cost of being wrong is low
for everything except the `IndexedFull`/`get_tree`/`node_from_path` group, which M6 restore
may want. Confirm with the M6 plan before deleting that group.

---

## 11. Where production code assumes it runs, and what it may touch

### 11.1 The library's default cache is **rustic's** cache directory
`Cache::new` (`cache.rs:463-474`) falls back to `dirs::cache_dir()/rustic/<repo id>`. That
is rustic's own cache root, with the same layout. With `RepositoryOptions::default()`
(the library default and the public API), hodd-repo writes into another tool's state
directory and **evicts from it**: `remove_not_in_list` deletes cached snapshots and
indexes the listing does not show, and `remove_stale_cache_temps` deletes day-old
`*-tmp-*` files, which could be a live rustic writer's temporary file. hodd's binary
always passes its own `cache_dir` (`crates/hodd/src/repo.rs:69-74`), so production is
safe today only because every caller remembers to. Fix: remove the fallback (make
`cache_dir` required when caching), or at least use `hodd`. Enforceable by type:
`RepositoryOptions { cache: CacheChoice::{Off, At(PathBuf)} }` with no ambient default.

### 11.2 Node name encoding differs by compile target, and tests run the other one
`escape_filename`/`unescape_filename` (`node.rs:397-585`) are Go-`strconv.Quote`-style
escaping under `cfg(not(windows))` and a lossy identity under `cfg(windows)`. So:
- Every Linux test of the archiver, tree and node code exercises the escaping path that
  production (Windows) never runs. The Windows path has no test (the test module is
  `#[cfg(not(windows))]`, `node.rs:587`).
- On Windows, a filename with an unpaired UTF-16 surrogate is written as U+FFFD. Two such
  names in one directory collapse to the same node name, which gives a silent wrong
  answer in the tree. The code acknowledges this with `TODO(Windows)` at `node.rs:395`.
- `NodeType::from_link` on Windows is lossy in the same way (`node.rs:220-230`, "TODO: Test
  and check this!").

Fix: decide the Windows encoding deliberately (restic's Windows client also maps names
through UTF-16→UTF-8; match it exactly), make the encoding a plain function of the bytes
that is testable on any host, and run its tests on both targets' logic. Enforceable by
a test that does not depend on `cfg`.

### 11.3 Read parallelism equals the client's core count
`stream_sized` (`decrypt.rs:329-335`) and `list_all` (`snapshotfile.rs:633-648`) use
rayon's global pool, so the number of concurrent requests to the NAS equals the number of
logical cores on the Windows server, which could be 64 or more. Nothing tunes it and
nothing bounds it per backend. On a large server this produces a request storm against a
small rest-server; on a 2-core VM, slow listing. Fix: a per-backend concurrency limit
from the tunables (2.1).

### 11.4 Directory durability on Windows is assumed absent and left absent
`sync_dir` is a no-op on Windows (`layout.rs:254-257`), so a local repository on Windows
has no rename durability. This is documented as an unverified limitation in the README.
Flagged because the production platform is the one where durability is unproven, and
because `create()` calls `fs::canonicalize` (`local.rs:561`), which on Windows returns a
`\\?\` verbatim path whose `ancestors()` include `\\?\C:\`. On Unix every ancestor is
synced (`local.rs:569-571`), so the code is fine today, but the moment Windows sync is
implemented it will try to open `\\?\` prefixes. Note it for then.

### 11.5 Filesystem case-sensitivity and link semantics
The layout code handles case-insensitive filesystems explicitly (`layout.rs:84-92, 135-148`),
which is good. The cache's `create_dir` path does not (5.3), so on NTFS the cache can
write into an `AB` shard that its own listing refuses.

### 11.6 mtime resolution
`remove_stale_cache_temps` compares mtimes against `SystemTime::now()` with a 24 h cutoff.
That is robust to resolution, but an NTFS volume with "last write" updates disabled or
delayed, or a clock step, can make a live temporary file look stale. It is a silent
degradation (one lost cache fill), already documented.

### 11.7 Tests write outside locations they own
`backends/local.rs:660-667, 707-714` create directories directly under `env::temp_dir()`
named `rustic-local-backend-test-…` and remove them only if every `unwrap` before the
cleanup passes. A failing test leaves the directory behind in the system temp directory,
under a name that claims to be rustic's. Every other test in scope uses
`tempfile::tempdir()`, which owns its cleanup. The first test also requires `sh` on the
host (`cfg(all(test, unix))`). Fix: use `tempfile::tempdir()`.

### 11.8 The running user's permissions
On Unix, `AtomicFile::new` creates files with mode `0o666 & ~umask` (`backend.rs:210-215`).
On Windows, files inherit the directory ACL, and nothing sets or checks the ACL of the
cache. That is acceptable because the cache holds only *encrypted* repository files,
never plaintext. I record it to show the check was done.

### 11.9 Outside scope, noticed
`brokkr.toml:17` hard-codes `/home/folk/Programs/hodd/tools/lint-stub-ar.sh`, an absolute
path into one user's checkout. The lint sweep breaks in any other clone or on another
machine. It should be relative to the project root, if brokkr supports that.

---

## Other things noticed

- `IndexBlob` derives `PartialEq`/`Eq` over all fields but implements `Ord` by location
  only (`indexfile.rs:124-166`). `a == b` and `a.cmp(&b) == Equal` therefore disagree for
  two blobs at the same location with different ids, which breaks the `Ord`/`Eq`
  contract that `BTreeSet`/`sort`+`dedup` rely on.
- `SnapshotFile`'s `PartialEq`/`Eq`/`Ord` compare only `time` (`snapshotfile.rs:742-759`),
  so two different snapshots taken in the same second are `==`. This is documented, but it
  is a trap for any `dedup()` or `HashSet`-like use.
- `SnapshotSummary::default()` calls `now()` twice, so `backup_end` is earlier than or
  equal to an arbitrary later instant, and `backup_start` is the time the default was
  built, not when the backup started (6).
- `CachedBackend::write_bytes` clones the whole `BytesList` (a cheap `Bytes` refcount) and
  then hashes the entire content again to decide whether to cache (`cache.rs:399-400`).
  The packer already knows the pack id it just computed, so this is a second full SHA-256
  over every tree pack written.
- `DecryptBackend::decrypt_file` treats the first plaintext byte `{` or `[` as
  uncompressed JSON for every repository version (`decrypt.rs:522-530`). Restic v2 does
  the same; it is noted because a v1 repository's file that begins with byte `2` would
  be mis-decoded. This cannot happen for JSON, so it is fine.
- `Repository::open` constructs one `DecryptBackend` to decrypt the config and
  `open_raw` builds another (`repository.rs:240, 320`). This is harmless but is the kind
  of second construction site 7.3 warns about.
- `README.md` says the local backend writes "a no-replace rename". On non-Linux,
  non-Windows hosts, `tempfile::persist_noclobber` is link+unlink (`backend.rs:121-123`
  documents this), which fails on filesystems without hard links (FAT/exFAT USB disks used
  as local repositories). That is a refusal, not a wrong answer, but it is a host
  assumption.

---

## Enforcement summary

| Finding | Can it be held mechanically? |
|---|---|
| Layout names, shard rule, temp infix (1.1-1.3) | Yes. One `RepoLayout` type as the only path producer, plus a text rule over string literals |
| Crypto sizes (1.4) | Partly. Constants plus a text rule against bare `32`/`16` in `crypto`/`packfile`/`decrypt` |
| Error codes (1.5) | Yes. `ErrorCode` enum in the `attach_error_code` and `is_code` signatures |
| Local exists rule (1.6) | Yes. hodd's probe calls the backend; a test with an unreadable root |
| Cache policy (1.7) | Yes. One predicate, or a typed request that carries cacheability |
| scrypt generator vs limits (1.9) | Yes. A unit test |
| Tunables inventory (2.1) | Yes. A text rule that `Duration`/size consts live in one module |
| Backend options and hooks (2.2-2.3) | Yes. Typed options with `deny_unknown_fields`, parsed at construction |
| Placeholders (3.4) | Yes. A builder macro, or a source-walking test |
| Full ids in text (3.2) | Yes. `Display` prints full hex |
| Swallowed cache open (4.1) | Review only |
| Error kinds for storage damage (4.2) | Review only (or an `ErrorKind::Damage` the C004/C009 paths must use) |
| Overflow on index data (4.4) | Yes. `clippy::arithmetic_side_effects` on `repofile/` and `index/` |
| Read ceilings (5.1) | Yes. The ceiling becomes a required parameter; remove the uncapped methods |
| Ambient clock, zone, cache dir (6, 11.1) | Yes. `clippy.toml` `disallowed-methods` (`ZonedDateTime::now`, `SystemTime::now`, `TimeZone::system`, `dirs::cache_dir`, `gethostname`, `std::env::args_os`) |
| Secrets in `Debug` (9.1) | Yes. A redacting `Debug`, or a `Secret<T>` newtype, plus a test |
| Dead code (10) | Partly. Make the crate's API `pub(crate)` wherever hodd does not import it; `dead_code` then finds the rest itself |
| Node encoding by target (11.2) | Yes. A target-independent encoding function and tests |
| Test temp dirs (11.7) | Yes. A text rule against `env::temp_dir()` in `src/` |
