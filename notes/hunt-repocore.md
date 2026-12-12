# Hygiene hunt: repository core (hodd-repo)

Scope: `repository.rs` and `repository/`, `crypto.rs` and `crypto/`, `repofile.rs` and
`repofile/`, `commands.rs` and `commands/`, `error.rs`, `id.rs`, `hex.rs`, `progress.rs`,
`randomness.rs`, `units.rs`, `lib.rs`. I read into `backend/decrypt.rs`, `backend.rs`,
`hodd/src/{worker,repo,protocol,rest,commands}.rs` where a question led there.

Findings are grouped by the template's question numbers. Each one ends with what could
enforce the fix. They are not ranked.

---

## 1. One value, one owner

### 1.1 Snapshot read ceilings: three policies, and two of them already disagree
- `SnapshotFile::list_all` (snapshotfile.rs) reads each snapshot with
  `read_listed(id, u32::MAX)`. `read_listed` clamps that to `stored_file_limit`, which is
  `MAX_STORED_METADATA = 256 << 20` (decrypt.rs).
- `Repository::get_snapshot(id, limit)` takes a caller limit. The worker passes
  `MAX_STORED_PARENT_SNAPSHOT = 64 << 20` (hodd/src/worker.rs).
- `DecryptReadBackend::stream_all` bounds each file by its listed size, and `find_key`
  also uses the listed size, but `list_all` calls `list`, not `list_with_size`, so it
  ignores the listed size.

They have already diverged. The supervisor's `get_all_snapshots` accepts a snapshot up
to 256 MiB, picks it as the parent, and sends its id to the worker. The worker refuses
that same snapshot because it is over 64 MiB and "runs without a parent". The two
processes disagree about the same file. The fix is one owner: a `MAX_STORED_SNAPSHOT`
in hodd-repo used by both `list_all` and `get_snapshot`, with no limit parameter on
`get_snapshot`, and `list_all` bounded by the listed size as `stream_all` is.
Enforcement: drop the `limit` parameter from the signature so a caller cannot pick its
own, and add a test that a snapshot accepted by the listing also passes `get_snapshot`.

### 1.2 Supported config versions: three sites
- `ConfigOptions::apply_unchecked`: `let range = 1..=2`.
- `ConfigFile::zstd`: `match (self.version, ...)` with arms for 1 and 2, and everything
  else errors.
- `commands::init::init`: `ConfigFile::new(2, ...)`, a hard-coded "newest version".

Not diverged yet, but adding a version 3 means editing three files that do not point at
each other. Fix: `const SUPPORTED_VERSIONS: RangeInclusive<u32>` and
`const INIT_VERSION: u32` in configfile.rs, read at all three sites. Enforcement: a unit
test asserting `INIT_VERSION` is in `SUPPORTED_VERSIONS` and that `zstd()` accepts every
member. A text rule against a `1..=2` literal is possible but weak.

### 1.3 Compression level rule: checked at init, not at open (diverged)
`ConfigOptions::apply_unchecked` checks `compression_level_range()` and the v1 rule.
`ConfigFile::validate`, which `open` runs, only calls `zstd()`, and that returns
`Some(c)` for any `i32`. So `open` accepts a stored config with `"compression": 99`,
even though the docs say `validate` is the rule shared with init ("`open` refuses a
config failing this, and `ConfigOptions::apply` refuses to produce one"). The level is
only used when the first blob is compressed, hours into a backup (see 2.3). Fix: move
the range and v1 checks into `validate` (or `zstd()`) and delete them from `apply`.
`apply` already calls `validate`, so one copy covers both paths. Enforcement: a test
that opens a repository whose config has an out-of-range level and expects a refusal.

### 1.4 Restic's master-key validity rule: two implementations
- `Key::validate` (aespoly1305.rs) checks that the three parts are not all zero, using
  the names "encryption key", "MAC k", "MAC r".
- `MasterKey::key` (keyfile.rs) runs the same loop with the same names, plus a length
  check.

Not diverged yet, but these are two spellings of the same security-relevant predicate.
Fix: `MasterKey::key` builds the `Key` from the lengths, then calls `Key::validate`.
Enforcement is structural (one function). A test can feed the same all-zero inputs to
both paths.

### 1.5 Config framing check runs twice per open
`Repository::open_with_read_warnings` calls `check_config_framing(&stored)`, and then
`find_key` calls it again on its first line. Both are needed only because `find_key` is
`pub(crate)` and defends itself. Pick one owner. Making `find_key` take a type that can
only be built by `check_config_framing` (`FramedCiphertext<'a>`) makes the unchecked
call impossible to write.

### 1.6 The KDF name and scrypt writer parameters
- `"scrypt"` is spelled in `envelope_problem` and in `generate`.
- The writer's parameters `Params::new(17, 8, 1)` are inline in `KeyFile::generate`.
  The reader limits sit in `keyfile::constants` next to it, and the test helper spells
  `Params::new(4, 8, 1)` twice (keyfile.rs tests).
- The "128 MiB" in the comment is derived by hand from those three numbers.

Fix: `constants::KDF = "scrypt"` and `constants::WRITER_SCRYPT: (u8, u32, u32)`, with a
const assertion that the writer stays within `MAX_SCRYPT_MEMORY` and `MAX_SCRYPT_WORK`.
That assertion can be a `const _: () = assert!(...)`, so the build enforces it.

### 1.7 The 64-byte master key length has no owner
It is spelled as `AeadKey = [u8; 64]` (aespoly1305.rs, private), in
`Credentials::master_key(&[u8; 64])`, in `Key::copy_bytes_to(&mut Zeroizing<[u8; 64]>)`,
and across the crate boundary in `hodd::protocol::MasterKey(Zeroizing<[u8; 64]>)` plus
its visitor's `65` and "64 master key bytes" text. Also, `Key::from_slice(&[u8])` takes
any length and panics on a wrong one (see 4.3). Fix: export
`pub const MASTER_KEY_LEN: usize = 64` and `pub type MasterKeyBytes = [u8; MASTER_KEY_LEN]`
from hodd-repo, and use them everywhere. Enforcement: the type alias across the boundary
makes a mismatch a compile error. A text rule could flag `[u8; 64]` in `crates/hodd`.

### 1.8 Two public types named `MasterKey`
`hodd_repo::repofile::MasterKey` is the JSON shape inside a key file.
`hodd::protocol::MasterKey` is the 64 wiped bytes sent to the worker. Both redact
`Debug`, each with its own hand-written impl ("MasterKey([redacted])" and
"[redacted]"), while hodd-repo already has `Secret<T>` for exactly this purpose. Rename
one (`KeyFilePayload` for the repofile one) and have the protocol type wrap
`Secret<Zeroizing<MasterKeyBytes>>`. The redaction format then has one owner.

### 1.9 Hex encoding: four implementations
- `hex::encode` and `hex::decode_into` (hex.rs).
- `Id::to_hex` (id.rs), which re-implements nibble-to-digit over `hex::DIGITS`.
- `Id::shard_from_byte` (id.rs) does the same again.
- `RunId`'s `Display` and `FromStr` (randomness.rs) have a full separate hex parser,
  lowercase only, with its own nibble table.

One case rule has already diverged: `Id` parsing accepts upper case (`hex::value`), and
`RunId` parsing refuses it, on purpose but undocumented. Fix: `hex::encode_into(&[u8],
&mut [u8])` and `hex::decode_into_lower`, which `Id`, the shard and `RunId` call.
Enforcement: a text rule on `DIGITS[` outside hex.rs.

### 1.10 Byte-unit spellings bypass `units.rs`
`units.rs` exists to own `KIB` and `MIB`, but most sites in or next to this scope use
shift literals instead:
- keyfile.rs: `64 << 10`, `1 << 30`, `1 << 32`.
- backend.rs: `MAX_STORED_CONFIG = 1 << 20`.
- decrypt.rs: `16 << 30`, `256 << 20`, `8 << 20`.
- worker.rs: `64 << 20`.
- tests: `1 << 20` passed to `get_snapshot`.

`ByteSize::kib` multiplies by a literal `1024`, not by `KIB`. There are also three
typed constants for one value (`MIB_USIZE`, `MIB_U32`, `MIB_U64`). Fix: generic
`const fn mib<T>()` helpers, or one `u64` constant with checked narrowing at use.
Enforcement: a `[[textlint]]` on `<< (10|20|30)\b` in `crates/hodd-repo/src` pointing
at `units`.

### 1.11 The error line format for archiver diagnostics: two copies, already diverged
`RusticProgress::error`'s default (progress.rs) writes `"error: {during} {item}: {message}"`.
The worker's `BackupDiagnostics::error` (hodd/src/worker.rs) writes
`"{during} {i}: {message}"` with no `error:` prefix. The same event reads differently
depending on which sink is installed. Fix: one formatter, `ProgressError::render()` or
similar, in hodd-repo. Better still, see 3.1.

### 1.12 Test polynomial constant
`POLY = 0x003D_A335_8B4D_C173` is defined in repository.rs tests and again in
configfile.rs tests, and the walk tests construct configs through init. This is minor,
but it is a test fixture with two owners. Put it in a `#[cfg(test)] pub(crate) const`
in `chunker::rabin`.

---

## 2. Values nobody can find, change, or trust

### 2.1 Repository tunables have no index
The knobs for this scope are scattered across several modules:
- `keyfile::constants`: scrypt memory and work limits, salt length, key file size.
- `configfile::constants`: pack and chunk defaults.
- `backend.rs`: `MAX_STORED_CONFIG`.
- `decrypt.rs`: `MAX_DECODED_FILE`, `MAX_STORED_METADATA`, and the encoder retention of
  `8 << 20`.
- `KeyFile::generate`: inline writer scrypt parameters.
- hodd's worker: `MAX_STORED_PARENT_SNAPSHOT`.

Each `constants` module is `pub(super)`, so not even rustdoc lists them. Nothing answers
"what are hodd-repo's limits". Fix: one `limits.rs` (crate-visible) holding every
ceiling, each with its reason, re-exported read-only for hodd. The README's change log
could then cite one module. Enforcement: a text rule refusing `const MAX_` outside
`limits.rs` in hodd-repo.

### 2.2 The scrypt writer cost has no injection point, so every test pays 128 MiB
`KeyFile::generate` hard-codes `log_n = 17, r = 8`. Every test that goes through
`Repository::init` runs a real 128 MiB scrypt and waits for it. That includes the lib.rs
doctest, the init tests, the hodd worker test, hodd-source `tests/walk.rs`, and any
bench or verify setup that inits. The keyfile tests sidestep this by building
`KeyFile` by hand with `Params::new(4, 8, 1)`, which duplicates `generate` (see 1.6).
Fix: put the parameters on `KeyOptions` (`KeyOptions::scrypt_cost(log_n, r, p)`,
defaulting to the writer constant and validated against the reader limits), and let
tests pass a cheap cost. The production default stays in one place. Enforcement: a type
whose constructor checks the reader limits, so a cost the reader would refuse cannot be
written.

### 2.3 Stored config values validated at use, not at open
`ConfigFile::validate` covers the hot flag, the version, the polynomial and the chunker
parameters. It does not cover:
- `compression` level (see 1.3), first used when `DecryptBackend` compresses.
- `treepack_size`, `datapack_size`, the grow factors and the `*_size_limit` fields,
  first read by `PackSizer::from_config` during the backup.
- `min_packsize_tolerate_percent` and `max_packsize_tolerate_percent` (never read; see
  10.3).

For a config written by another tool, a bad value then fails, or silently clamps, on
whichever path first touches it, instead of refusing at open. Fix: `validate` should
build every derived parameter object (`PackSizer` parameters for both blob types, the
zstd level) and throw it away, as it already does with `ChunkerParams::from_config`.
Enforcement: a property test that any config `validate` accepts can construct every
derived object without error.

### 2.4 `ConfigOptions::checked_size` reports user input as `ErrorKind::Internal`
A too-large `set_*_size` is the caller's input, not an internal fault. The kind matters
because hodd maps kinds and codes to exit decisions. Use `InvalidInput`.

---

## 3. One channel, one implementation

### 3.1 The "progress" abstraction is really a diagnostics channel
The only production `ProgressBars` and `RusticProgress` implementor is hodd's
`BackupDiagnostics`, and it makes `set_length`, `set_title`, `inc` and `finish` no-ops
and returns `is_hidden() = true`. What it actually consumes is `error` and
`file_size_changed`. As a result:
- `ProgressType::{Counter, Bytes}` is never distinguished by any implementor.
- `Repository::progress_counter` and `progress_bytes`, and every prefix string
  (`"getting snapshots..."`, `"backing up..."`, `""` in `to_indexed_ids`), exist only
  for `NoProgressBars`. That logs the prefix at `info!`, including an empty line for the
  `""` prefix, and logs `"finished."` with no subject on every `finish`.
- `HiddenProgress`, `Progress::hidden`, `is_hidden` and `set_title` have no production
  reader that changes behaviour (check whether the index loader branches on
  `is_hidden`; nothing in hodd does).

Meanwhile the two methods that matter carry default bodies that `warn!` directly. These
defaults are the escape hatch past the `backup-write-warnings` textlint rule, which
covers `archiver/`, `blob/` and `indexer.rs` but not `progress.rs`. Fix: replace the
`Progress` and `ProgressBars` pair with a `BackupDiagnostics` sink trait that has no
default bodies (`error`, `file_size_changed`, and later counts), required by `archive`.
Then delete the counter and bytes machinery and `NoProgress*`, or reduce them to a
`NullDiagnostics` used by tests. Enforcement: removing the default bodies makes a silent
`warn!` unrepresentable. Extend the textlint `paths` to `progress.rs` meanwhile.

### 3.2 Cache warnings go through two channels
`CacheInitFailed` goes through `ReadWarningSink` (repository.rs `open_raw`). The cache
eviction failures in `to_indexed_ids` ("cannot list cached packs", "cannot evict
unindexed pack") call `warn!` directly. `CacheWriteFailed` and `RestRetry` go through the
sink with no message because "details are already in the log". So the sink's contract
is mixed: two variants carry a message, two say "look in the log", and two cache events
skip it entirely. Pick one rule. Either every variant carries its message and producers
never `warn!`, or the sink only counts. Enforcement: a variant shape that always has a
`message` field, plus a textlint on `warn!` in repository.rs.

### 3.3 `Id`'s `Display` is the eight-character short form, used in operator lines
`impl Display for Id` writes `to_hex()[0..8]`. Lines in scope interpolate `{id}`
directly:
- init.rs: `"key {key_id} successfully published."` and
  `"repository {repo_id} successfully created."`.
- repository.rs: `"cache: cannot evict unindexed pack {id}"`.
- backup.rs: `"using parent {}"`.
- snapshotfile.rs `list_all` uses `id.to_hex()`, so there it is full.
- `format_passed_over_keys` uses full ids, and its doc says full ids are needed to act
  (`--key-hint` needs the full id).

So whether an operator line carries an actionable id depends on which format call the
author typed. Fix: make `Display` the full hex, and add an explicit `.short()` for
places that want brevity. Enforcement: the type then defaults to the actionable form.

### 3.4 Lines without their subject
- init.rs: `"repository {repo_id} successfully created."` names the repository id but
  not the location (`repo.name`), and `"key ... published"` names neither.
- `Key::decrypt_secret`: "Data decryption failed, MAC check failed." attaches only the
  nonce, which is not in the template, so `display_log` drops it (see 4.1). It never
  names the file. File-level callers in decrypt.rs may add the file, but the config path
  in `open_with_read_warnings` only prepends "Reading the repository config failed."
  with no id or location. That is the exact message a wrong `--master-key` produces.
- `NoProgress::finish`: `"finished."` with no subject.

### 3.5 Library `info!` lines
`open` logs "password is correct", "using cache at ..." or "using no cache"; init logs
two lines; `NoProgressBars` logs prefixes. These are fine as debug traces but are
`info!`. If hodd's operator log is at info, they land in every run. Decide whether
hodd-repo is allowed operator-level output at all. If not, these move to `debug!` and
the caller reports.

---

## 4. Errors

### 4.1 `display_log` drops every context entry that has no placeholder
`RusticError::display_log` renders the template and the kind, code and two levels of
source. Context entries the template does not name are printed only by the full
`Display`. Every hodd call site uses `display_log`: worker `fatal`, `repo::open`,
`commands.rs`, `supervisor`, and `rest.rs`. Context attached for diagnosis is
therefore silently lost on the operator path. Examples in scope:
- the `nonce` on the decrypt and encrypt failures.
- `attach_context("paths", ...)` in backup.rs, which is in the template, so it is
  kept. The point is that whether context survives depends on remembering a
  placeholder.

The tests in `tests/guidance_placeholders.rs` police the template side, but not this
loss. Fix: `display_log` appends unused context as `key=value` (it already computes
`used`). Or forbid unused context: make `attach_context` debug-assert that the key
appears in the template, and add a context-only variant for structured fields.
Enforcement: the second option is testable through the existing placeholder test
harness.

### 4.2 `display_log` truncates the source chain at depth two
It prints `cause` and `cause.source()` only, and so does `Display`. Deeper chains (an io
error inside a reqwest error inside a `RusticError` source) lose the innermost and most
specific cause. Iterate the chain.

### 4.3 Public constructors that panic on caller-controlled lengths
- `Key::from_slice(&[u8])` calls `copy_from_slice` into 64 bytes and panics on any
  other length.
- `Key::from_keys(encrypt, k, r)` panics unless the parts are 32, 16 and 16 bytes.

Both are `pub`. The crate's only internal caller of `from_keys` (`MasterKey::key`)
checks the lengths first. That is another copy of the length rule, which the
constructor does not own. Fix: take `&[u8; 64]` and `(&[u8; 32], &[u8; 16], &[u8; 16])`,
so a wrong length cannot be written. Enforcement: the signature.

### 4.4 Wrong error kinds and misleading messages in key generation
`KeyFile::generate` maps a scrypt output-length failure to `ErrorKind::Key` with
"Output length invalid. Please check the key file and password." On the writer path
there is no key file and the password is not at fault; it is an internal error (the
reader path correctly uses `Internal`). `key_file` reports a JSON serialization
failure as `ErrorKind::InputOutput`, but it is `Internal`.

### 4.5 `Repository::new` and `new_with_progress` return `RusticResult` but cannot fail
The docs list "If no repository is given" and "If the specified backend cannot be
loaded", which are stale upstream text. Every caller writes `?` or `map_err` for
nothing (hodd commands.rs builds an `anyhow!` from it). Make them infallible.

### 4.6 `config_id` reports "more than one config file" as `ErrorKind::Configuration`
That is repository damage or a foreign writer, not configuration: use
`RepositoryDamage` (or `Repository`). The same applies to "No repository config file
found", which is `Configuration` too. hodd maps neither by kind today, but the kinds are
public API and drive any future triage.

### 4.7 Stale error-handling doctrine
error.rs's module doc prescribes `ArchiverErrorKind` and `TreeErrorKind` local error
types, which no longer exist anywhere in the tree. `ErrorKind::ExternalCommand` has no
producer, and `ErrorKind::Other` is only used in a test. The doc is read as the rule
for new code, and it describes a design that has been removed. Rewrite it to what is
true: `RusticError` everywhere, nested results for "bad bytes vs failed read", and
`ErrorCode` for anything a caller branches on. Then delete the unused kinds.

---

## 5. Policy invented per call site

### 5.1 Read ceilings for repository files
Each file type's ceiling is chosen at its read site (see 1.1):
- config: `MAX_STORED_CONFIG` passed explicitly in `open`, and again by
  `stored_file_limit`, and again in `stream_all`'s config special case.
- key files: listed size capped by `MAX_KEY_FILE_SIZE` in `read_key_file`, while
  `stored_file_limit(Key)` says 256 MiB, so two ceilings exist for keys and the
  stricter one is applied only on the `find_key` and `init` path.
- snapshots: see 1.1.

Fix: `stored_file_limit` becomes the single table (config 1 MiB, key 64 KiB, snapshot
X, index Y, pack `u32::MAX`), and every read path takes `min(listed, table)` through one
function. Enforcement: make `read_full_at_most` crate-private behind a
`read_bounded(tpe, id, listed)` that consults the table. Then no call site passes a
number.

### 5.2 Hand-rolled worker pool in `SnapshotFile::list_all`
`list_all` builds its own scoped thread pool with a `Mutex<(iterator, first error)>` and
a stop-on-first-error rule. `DecryptReadBackend::stream_sized` already implements
"read many listed files in parallel with outcomes" for index and other files, with its
own policy (failures sent through a receiver rather than ending the listing). This is
two implementations of "read all files of a type", with different failure policies
(stop on first backend error vs report each one) and different ceilings (1.1). Fix:
one parallel reader with a policy parameter. Enforcement: structural.

### 5.3 Init's "is this an interrupted init" rule vs open's key search
`init` resumes only when there is exactly one key, no index and no pack, and
`read_key_file` plus `unwrap_master_key` opens it. It maps every failure, including a
backend read failure on that key, to the same `invalid_keys()` message. `find_key`
carefully separates transient backend errors from verdicts ("a transient failure must
not turn into a verdict about the password"). Init's
`read_key_file(...)?.map_err(|_| invalid_keys())` propagates the backend error
correctly with `?`, but `unwrap_master_key(&password)?` returning `Rejected` (wrong
password) and `Unusable(problem)` both become "already holds keys files", and the
`problem` text is dropped. The operator retrying init with a wrong password is told the
directory is not resumable, not that the password is wrong. Fix: map `Rejected` to the
C002 error and `Unusable(problem)` to the message plus the problem.

---

## 6. Ambient dependencies

### 6.1 Wall clock hidden in `Default`
`now_utc()` is the single deliberate clock read, which is good. But it is reached
through `impl Default for SnapshotFile` and `impl Default for SnapshotSummary`, so any
`..Default::default()` reads the clock. `from_options` reads it up to three times (the
`time` fallback, `SnapshotFile::default`, and `SnapshotSummary::default` through the
struct update). The archiver then overwrites `backup_start`, and `packer.rs` reads it
for index times. Tests cannot pin any of these times. Fix: remove the clock from the
`Default` impls (or remove `Default`), and pass a `Clock` (or a `now: ZonedDateTime`) to
`SnapshotOptions::to_snapshot` and `Archiver::new`. The clippy `disallowed-methods`
entry already marks the read; the `Default` impls hide it from callers. Enforcement:
`expect` on `now_utc` is already there; moving it out of `Default` makes every read
visible at the call site.

### 6.2 `SnapshotFile::from_options` reads the filesystem
`description_from: Option<PathBuf>` makes snapshot construction do `std::fs::read_to_string`
on a caller path, at archive time, in the library. hodd never sets it (see 10.2). If it
stays, the caller should read the file and pass the string.

### 6.3 Backtrace capture reads the environment
`RusticError::new` calls `Backtrace::capture()` on every error, and that consults
`RUST_BACKTRACE` and `RUST_LIB_BACKTRACE`. The full `Display` then prints a
"Backtrace: disabled backtrace (set 'RUST_BACKTRACE=\"1\"' ...)" hint into
operator-facing text. That is an environment-dependent behaviour the operator cannot
act on (they cannot set env for a scheduled task easily, and the advice is
developer-facing). Errors that are expected outcomes (wrong password, unusable key,
file exists) capture backtraces too. Consider capturing only for `ask_report` errors.

### 6.4 Randomness
`randomness::fill` is the one OS CSPRNG entry, deliberately not injectable per
clippy.toml. Fine. Note that `Id::random`, `RunId::random`, `Key::new` and
`random_poly` are all ambient, so init and open tests cannot produce deterministic
repositories. This is accepted, but it is why init tests must compare by opening rather
than by bytes.

---

## 7. Shared state and locking

### 7.1 `list_all` lock discipline
The work queue and first error share one mutex, and the read happens outside the lock.
That is fine. `p.inc(1)` is called on a `Progress` shared across threads, and its
implementors must be `Sync`, which the trait bounds ensure. No issue, noted for
completeness.

### 7.2 `Repository` is `Clone` with a status that holds the cache
`#[derive(Clone)]` on `Repository<S>`, but `OpenStatus` and `IndexedIdsStatus` are not
`Clone`, so only `Repository<()>` clones. That is fine. However, `to_indexed_ids`
evicts cache packs, and its own doc admits a race with another process refilling the
cache ("a copy another process refills between the load and the removal can still
go"). Two hodd processes (supervisor listing and worker indexing) share the same
`cache_dir` through `Job.cache_dir`. The eviction's safety rests on the cache only ever
re-fetching, never on anything structural. It only costs cache hits as documented, so
this is acceptable, but it is an invariant maintained by two writers who were never
introduced.

---

## 8. Unbounded growth

### 8.1 Snapshot listing memory
`list_all` holds every snapshot fully in memory, each up to 256 MiB (1.1), read by
`Parallelism::metadata_reads` threads at once. A hostile or broken server listing many
large snapshot files can make the supervisor allocate `metadata_reads * 256 MiB` in
flight, plus everything parsed so far. Bounding by listed size and a per-snapshot
ceiling consistent with the worker's 64 MiB (or lower) closes most of it.
`SnapshotListing.unreadable` holds a boxed error with a backtrace per bad file, which is
also unbounded in count.

### 8.2 `find_key` reads every key file
It is bounded per file (64 KiB) but not in count, and each usable-envelope key costs up
to `MAX_SCRYPT_WORK` (about one second) of scrypt. A key directory with thousands of
well-formed key files that reject the password turns open into hours of CPU, before any
timeout the supervisor's `Budget` applies to REST requests (scrypt is not a request).
Consider a cap on key files tried, or on total scrypt work per open, and report when
it is hit.

---

## 9. Secrets in diagnostic output

### 9.1 Good: what is already protected
`Key`, `Credentials`, `Mac` and `MasterKey` redact `Debug`. Master key JSON errors
report only line and column. `seal_master_key` keeps plaintext in a non-reallocating
zeroizing buffer. Tests pin the redaction strings.

### 9.2 `CryptoKey::decrypt_data` moves plaintext out of `Zeroizing`
`decrypt_data` is `mem::take(&mut *self.decrypt_secret(data)?)`, which returns a plain
`Vec`. The key-file path correctly uses `decrypt_secret`, but anything else that
decrypts secret-bearing JSON through `decrypt_data` gets an unwiped buffer. This is
fine for config and snapshots, but nothing in the trait says which to use. Name the
contract (`decrypt_public` vs `decrypt_secret`), or have the trait return `Zeroizing`
and let callers unwrap it.

### 9.3 `read_key_file` quotes serde errors from the key file
`format!("is not a key file ({err})")` can quote the key file's content, including
`hostname` and `username` (personal data, though not secret), into the passed-over
warning that hodd logs and puts in status. The master key JSON path deliberately avoids
this. Apply the same line and column treatment here for consistency.

### 9.4 `Repository.name` is the backend `location()`
It appears in error templates (`{name}`) and `info!` lines. hodd's `RestBackend::location`
formats `self.endpoint.url`, which `Endpoint::new` strips of query, fragment and
userinfo. It is safe today, but by a different mechanism than hodd's `rest::redact`,
which messages use. That is two implementations of "URL safe to print". If either
changes, they can disagree. Make `location()` call `redact`, or have `Endpoint` store
only the redacted form for display.

### 9.5 Nonce in error context
The nonce is attached to decrypt and encrypt errors. It is not secret, but it is
printed by full `Display` only (4.1). Harmless. Either drop it or make it visible.

---

## 10. Code that is no longer load-bearing

The evidence below is from greps across `crates/`, `benches` and `tools`.

### 10.1 `ConfigOptions`: thirteen of fourteen knobs have no production writer
Production calls only `ConfigOptions::default()` (hodd/src/commands.rs).
- Tests set `set_chunker` (configfile.rs test), `set_compression`, `set_datapack_size`
  and `set_datapack_growfactor` (verify.rs), and `set_datapack_size_limit`
  (archiver.rs test).
- Nothing anywhere sets `set_version`, `set_chunk_size`, `set_chunk_min_size`,
  `set_chunk_max_size`, `set_append_only`, `set_treepack_size`,
  `set_treepack_size_limit`, `set_treepack_growfactor` or `set_extra_verify`.
- The downgrade check in `apply_unchecked` can only fire on a config being re-applied,
  which never happens: init applies to a fresh v2 config.

Keep what tests need, as test-only constructors or a `#[cfg(any(test, feature =
"verify-pipelines"))]` builder. Delete the rest, including the matching config fields'
write paths.

### 10.2 `SnapshotOptions` fields and `SnapshotFile` tag and delete helpers
hodd sets `host`, `command` and tags (worker.rs). Nothing sets `label`, `description`,
`description_from`, `time`, `delete_never` or `delete_after`. Nothing calls
`SnapshotFile::must_delete`, `must_keep`, `remove_tags` or `get_parents`, or
`RusticTime::parse` and `parse_utc` (except deserialize), or `StringList::matches`
(check: no callers found). `SnapshotOptions` also derives `Deserialize` and `Serialize`
with `deny_unknown_fields`, and its doc mentions `merge` and `clap` features that do not
exist in this crate. That doc is stale. `DeleteOption` must stay as a wire field for
restic compatibility, but the helpers and options that write it can go.

### 10.3 Config fields kept "for compatibility"
- `min_packsize_tolerate_percent` and `max_packsize_tolerate_percent` are documented as
  "preserved in repository JSON for compatibility; hodd does not use it".
- `append_only` is "metadata".

hodd only writes a config once, at init, from a fresh struct. It never rewrites a
foreign config, so "preserving" these fields preserves nothing. There is also no
`#[serde(flatten)] extra` map, so any unknown field would be dropped anyway. They can be
removed from the struct, and serde ignores them on read.

### 10.4 `RepositoryOptions`' serde compatibility path
`RepositoryOptionsSerde` exists to "preserve the serialized options accepted before the
cache became a single choice" (`no-cache`, `cache-dir`). Nothing in the workspace
serializes or deserializes `RepositoryOptions`: hodd builds it with `cache_dir()`. This
is a compatibility path for a version nobody runs, which AGENTS.md rules out ("We keep
no other backwards compatibility"). Delete the serde derives and the shim, and remove
the README line that records it.

### 10.5 `BackupOptions` and `ParentOptions` serde, and two of the three switches
`BackupOptions` and `ParentOptions` derive `Deserialize` and `Serialize` with kebab-case
and `deny_unknown_fields`; nothing (de)serializes them, because the worker reads
`job.dry_run` and builds `BackupOptions::default().dry_run(..)`.
- `ignore_ctime` and `ignore_inode` are never set to `true` through `ParentOptions` by
  anything. The `parent.rs` tests construct `Parent` directly with the bools, so the
  doc claim "deliberately retained because tests exercise distinct behaviors with
  them" is true of `Parent`'s parameters but not of the `ParentOptions` fields.
- `skip_if_unchanged` is set by one archiver test.

These are switches with one production value. Either delete the `ParentOptions` fields
(keep the `Parent` parameters for tests) or decide they are product features and wire
them to config.

### 10.6 Duplicate archive entry points
`Repository::archive` (repository.rs) calls `commands::backup::archive`, which calls
`Repository::archive_with_parent_outcome`, which calls the private
`archive_with_parent_outcome`. That is four functions for one operation. Production uses
only `archive_with_parent_outcome`; `archive` is used by tests and hodd-source's walk
test. Collapse them to one method returning `(SnapshotFile, ParentOutcome)`, and let
tests ignore the outcome.

### 10.7 Other unused public surface
- `max_compression_level` and `compression_level_range` are re-exported from lib.rs,
  and hodd uses neither. `compression_level_range` is used internally by
  `ConfigOptions`.
- `repofile::MasterKey::new()` generates a random key-file payload. It has no callers.
- `IndexFile::supersedes`, `packs_to_recover` and `packs_to_delete`: wire fields, which
  must parse, but nothing writes them.
- `Id::parse_some`: check callers in backends (out of scope).
- `ErrorKind::ExternalCommand` and `ErrorKind::Other`: see 4.7.
- `Repository::get_tree`: its doc says it is kept on purpose for tests and a future
  restore. Acceptable, but "future restore" is speculative retention.
- `HiddenProgress`, `NoProgress`, `Progress::hidden`, `is_hidden`, `set_title` and
  `ProgressType`: see 3.1.
- `Repository<S>` docs list a `P` type parameter that no longer exists.
  `repository.rs` has `// TODO: add documentation!` and `// TODO: Document errors`
  markers on items whose documentation now exists or is trivial.

### 10.8 Test helpers in a production module
`randomness.rs` holds `fill_seeded` and `check_byte_cases`, both `#[cfg(test)]`, with
an `eprintln!`. The module's doc says "Operating system randomness and canonical run
identifiers". These are a test fixture used by `hasher.rs` tests and the chunker. Move
them to a `test_support` module (or to hodd-test-fixture) so the production module says
what it is.

---

## 11. Where production code assumes it runs, and what it touches

### 11.1 `RunId` parse acceptance is used as "this file is ours"
hodd's journal, status, hooks and password code decide whether a temp file or run
directory is hodd's, and so prunable or deletable, by `name.parse::<RunId>().is_ok()`.
`RunId::from_str` accepts any lowercase hyphenated 128-bit hex string. It does not check
the version 4 and variant bits that `random()` sets. So any lowercase UUID-shaped name
in those directories (another tool's, or an older layout's) is classed as hodd's own.
Checking the version and variant nibbles in `from_str` narrows this at no cost. Better,
the ownership test should be the prefix plus the id, owned in one helper rather than
repeated at four sites in hodd. That is outside this scope but rests on this type.
Enforcement: a unit test that a v1 or v7 UUID does not parse.

### 11.2 Cache directory
`RepositoryOptions::cache_dir` is caller-supplied and the library writes only under it.
Good. `Cache::new` failure degrades to no cache with a warning (repository.rs). That is
a silent slowdown on a host where the cache path is not writable. It is reported once
per open through the sink, so hodd decides. No finding beyond 3.2.

### 11.3 No host assumptions found in scope
The crypto, ids and repofiles are pure. Time is UTC by construction (clippy.toml). No
writes outside caller-supplied locations in these modules.

---

## Lateral findings

- `Repository::open_with_read_warnings` decrypts the config twice on a password open:
  once in `find_key` (`key.decrypt_data(config).is_ok()`, which discards the plaintext)
  and again in `decrypt_file`. `find_key` could return the plaintext it already
  produced.
- `ByteSize::kib` and `ByteSize::mib` are `const fn` with unchecked multiplication. A
  large caller value panics in debug and wraps in release. Use `checked_mul` and return
  `Option`, or saturate.
- `ByteSize`'s `Display` indexes `units[exponent - 1]` with a hand-maintained array
  against `ilog2() / 10`. It is correct for `u64` (max exponent 6), but an array
  `len()` assertion would make that visible.
- `KeyFile::generate` writes `created: None` and `username: None`. Restic writes
  `created`. It is not required, but restic's `key list` shows an empty creation time
  for hodd keys. Consider writing the creation time once 6.1 gives a clock parameter.
- `ConfigFile` derives `Default`, which produces `version: 0` and a zero id: an invalid
  config reachable by `ConfigFile::default()` from any caller. `ConfigFile::new` exists.
  Drop `Default` or make it `pub(crate)` for tests.
- `SnapshotFile`'s `PartialEq` and `Ord` compare only `time`, so two different
  snapshots at the same instant are "equal". This is upstream behaviour, documented, but
  surprising for anything that dedups or sorts by `==`.
- `hodd::repo::options(cache_dir)` is a two-arm match that re-states
  `RepositoryOptions::default().cache_dir(...)`. With 10.4 done,
  `RepositoryOptions::with_cache(Option<PathBuf>)` would remove it.
