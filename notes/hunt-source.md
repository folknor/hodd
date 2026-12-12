# Hygiene hunt: source walker (`crates/hodd-source/`)

Read-only reading of all of `crates/hodd-source/` plus the call sites it feeds in
`crates/hodd` (worker, supervisor, config, report) and the helpers it borrows from
`crates/hodd-vss/src/path.rs`. Findings are grouped by the template's questions, not
ranked. Each one says whether the fixed version could be held mechanically.

The crate has no `log` dependency and no stdout or stderr writes. Everything it has to
say leaves through one of two channels: `ReadSourceError` (entry errors, through
hodd-repo) or `Notes` (walk warnings, rendered by the worker). That shapes several of the
findings below.

---

## 1. One value, one owner

### 1.1 Volume GUID grammar is spelled twice, and so is the NT `\??\` prefix
- `reparse.rs` `is_volume_root` has its own GUID validator: prefix `\??\Volume{`, 36
  characters, dashes at 8, 13, 18 and 23, hex everywhere else, then `}` or `}\`.
- `hodd_vss::path::split_volume_path` has the same validator for `\\?\Volume{`, with its
  own `GUID_LEN = 36` and the same dash positions.
- `hodd_vss::path::nt_volume_name` turns `\\?\` into `\??\`. `reparse::parse_link`
  removes `\??\` with a four-unit array it builds itself, and `is_volume_root` spells it
  a third time as a string.
- They have not diverged yet. The two do differ in one way: the vss validator works on
  UTF-16 units, while reparse.rs first decodes the whole substitute name with
  `String::from_utf16`, so a lone surrogate anywhere after the GUID quietly reports "not a
  volume mount".
- Enforceable: yes. Move a `is_volume_name(&[u16], Namespace::{Win32, Nt})` and an
  `strip_nt_prefix` into `hodd_vss::path`. Then extend the `verbatim-prefix-owner`
  textlint (or add an `nt-prefix-owner` rule) to match `\??\` and `b'?'), u16::from(b'?')`
  outside `hodd-vss/src/path.rs`. Right now the rule's pattern `\x5c{2,4}\?\x5c` only
  catches the Win32 spelling, which is why these copies got through.

### 1.2 "Is this a drive-absolute root" is decided in three places with three messages
- Config time: `roots::parse_roots` goes through `hodd_vss::path::parse`, which gives
  `RootError::Invalid`.
- Walk time on Windows: `ShadowWalk::root` checks `Component::Prefix(Disk)` with std's
  path parser, which gives "expected an unprefixed local drive-absolute path".
- Resolve time: `LiveResolver::resolve` goes through `hodd_vss::path::verbatim_disk_path`,
  which gives `Blocked { reason: "expected a local drive-absolute path" }`.
- Two different parsers (std's `Prefix` and hodd-vss's UTF-16 grammar) answer the same
  question. They disagree on inputs std accepts as `Disk` but `parse` rejects: ADS
  colons, DOS device names, trailing dots. A root that reaches the walker without going
  through `parse_roots` gets a different verdict depending on which check it hits first.
- Root cause: `ShadowSource::new(roots: Vec<PathBuf>, ..)` documents "must come from
  `parse_roots` (sorted, non-overlapping)", but nothing enforces it. The roots actually
  passed are the output of `canonical_roots`, not `parse_roots`. They then travel across
  the worker protocol as plain `Vec<PathBuf>`, and the worker never checks order,
  overlap or grammar again.
- Enforceable: yes, by a type. Make `parse_roots` return a `Roots` newtype that is sorted
  and non-overlapping, with a private constructor. Have `canonical_roots` and
  `check_aliases` consume and return it, give it a validating `Deserialize` like
  `ValidatedExcludes` has, and make `ShadowSource::new` take it. Then the `root()`
  prefix check and the `LiveResolver` fallback can go, or shrink to `debug_assert!`.

### 1.3 Three case-folding rules for the same filesystem
- Excludes (`match_key`, `Matcher`, `excluded_by_marker`) fold ASCII only.
- Root casing (`roots::same_ignoring_case`) uses Rust's Unicode `to_uppercase` and
  `to_lowercase`, one character at a time.
- hodd-vss path matching (`wide_eq_ascii_ci`, `starts_with_ascii_ci`) folds ASCII only.
- None of them is NTFS's upcase table. In practice, a glob `D:\Økt\*` does not exclude
  `D:\økt\x`, even though the two names are the same directory on NTFS. Meanwhile
  `canonical_spelling` does treat them as the same. Off Windows the excludes still fold
  case, so a Linux run over-excludes on a case-sensitive filesystem. That is silent and
  shows up in no output.
- Enforceable: partly. Have one `fold::eq_ci` and `fold::key` owner in hodd-vss and a
  textlint on `eq_ignore_ascii_case` and `to_ascii_lowercase` in hodd-source pointing to
  it. Whether Unicode folding is wanted at all is a design decision the code cannot
  reveal. Right now each module made that decision on its own.

### 1.4 The walk-note sampling policy is implemented twice, with two constants
- `source::Notes::warn` keeps a count plus the first `MAX_NOTE_SAMPLES = 5` samples.
- `hodd/src/worker.rs` `BackupDiagnostics::file_size_changed` builds the same
  `WalkNoteGroup` by hand, with its own `MAX_CHANGED_FILE_SAMPLES = 5`.
- `ErrorSample` in the same file is a third sampler (`MAX_FILE_ERRORS = 20`, counting
  omissions instead).
- Today the two "5"s agree only by coincidence.
- Enforceable: yes. Make `WalkNoteGroup::record(path, detail)` the only way to push,
  give it one limit constant, and make `samples` private so a second hand-rolled push
  cannot compile.

### 1.5 The operator text for each walk note has two owners
- The detail strings live in `source.rs` ("not read ({reason})", "recorded as a link;
  target contents not read", "metadata only ({why})", and so on).
- The headline for each `WalkNoteKind` lives in `worker.rs` `render_notes`.
- These have already diverged. The `BlockedMount` headline says "volume mount folders not
  read", but that kind is also raised for:
  - a junction (not a volume mount) vetoed by a recall attribute;
  - a blocked junction below a mount;
  - `LiveResolver`'s "expected a local drive-absolute path".
  An operator reads "volume mount folders not read: 3" when some of the three were
  ordinary junctions.
- Enforceable: yes. Put `WalkNoteKind::headline()` in hodd-source next to the details, or
  split the kind (`BlockedMount`, `RecallVetoedLink`, `UnresolvablePath`). An exhaustive
  match in one file keeps the two in step.

### 1.6 The origin label "FilesNotToBackup" is spelled in three places
- `fntb::to_globs` puts the prefix on its skip messages.
- `ExcludeSet::compile` tags `system_globs` with the origin `"FilesNotToBackup"`.
- `supervisor.rs` `add_files_not_to_backup` adds its own `"FilesNotToBackup: {e}"` and
  "reading FilesNotToBackup failed".
- The other origins are ad-hoc strings too (`"glob"`, `format!("preset {name}")`).
  `commands/report.rs` prints them as given.
- Enforceable: yes, with an `Origin` enum (`Preset(&'static str)`, `Glob`, `System`) that
  has a `Display` in excludes.rs. Its `Display` becomes the only spelling.

### 1.7 Two "escape a literal Windows name for the glob" functions
- `excludes::escape_glob` escapes `? * [ ] { }`.
- `fntb::escape` escapes only `[ ] { }`, because FilesNotToBackup keeps `?` and `*` as
  wildcards.
- The difference is intended but nowhere stated as one policy with a parameter. The two
  meet when `$UserProfile$` prefixes, escaped by `escape_glob`, are joined with
  components escaped by `fntb::escape`.
- Enforceable: by structure. Use one `escape(name, Keep::{Nothing, Wildcards})` in
  excludes.rs and make `fntb::escape` private-forbidden. A test that runs both through
  the same compile already exists (`globs_match_as_intended`) and would keep them in step.

### 1.8 `local_directory` restates part of `hodd_vss::path::parse`, and only some callers use the full rule
- `excludes::local_directory` has its own forbidden-character set
  (`/ : * ? < > | "`), a control-character check and a trailing dot or space check.
- `profile_glob_roots` then also runs `hodd_vss::path::parse` on profile image paths.
- `system_root()` and `profiles_directory()` stop at `local_directory`. So a system root
  or profiles directory that `parse` would reject (a DOS device name component, for
  example) is accepted, and one that is a profile image path is not.
- This is a divergence today between the two halves of `ExcludeHostPaths`.
- Enforceable: yes. Implement `local_directory` as `parse(..).ok()` plus trailing-separator
  trimming, so there is one grammar.

### 1.9 Drive-prefix offsets spelled as integer literals
- `roots::canonical_spelling` uses `path.len() > 3`, meaning "longer than `C:\`".
- `excludes::local_directory` uses `&path[2..]` and then `tail[1..]`.
- `fntb::entry_to_globs` uses `e[..2]` and `&e[2..]`.
- The `drive-prefix-owner` textlint covers the `[x, b':']` pattern spellings, but not the
  offsets that come after the helper has said yes.
- Enforceable: yes. Have a `hodd_vss::path::split_drive(&str) -> Option<(&str, &str)>`
  return the two halves, and widen the textlint to catch `[2..]` or `[..2]` next to
  `is_drive_absolute`. Pattern matching like that is fragile, so the helper is the real
  fix.

### 1.10 Win32 and NT error conversion respelled
- `i32::try_from(code).unwrap_or(i32::MAX)` appears three times in `sys/windows.rs`
  (`open_relative`, `security_descriptor`, `extended_attributes`). The NTSTATUS to DOS
  conversion `RtlNtStatusToDosError` is spelled twice.
- `is_os_error(&e, code)` exists, but `read_dir` (`ERROR_NO_MORE_FILES`) and `file_id`
  (the three "unsupported" codes) still write
  `e.raw_os_error() == i32::try_from(c).ok()` inline.
- Enforceable: yes. Add `fn nt_error(NTSTATUS) -> io::Error` and `fn win32_error(u32)` and
  route all comparisons through `is_os_error`. A textlint on `raw_os_error() ==` in
  `crates/hodd-source/src/sys/` would hold it.

---

## 2. Values nobody can find, change, or trust

### 2.1 The crate's tunables are scattered across function bodies
There is no list of what can be tuned in this crate. As found:
- `MAX_NOTE_SAMPLES = 5` (source.rs).
- The `read_dir` buffer: `vec![0u64; 8192]` (64 KiB), inline in `sys/windows.rs::read_dir`.
- EA query: start at `1024` bytes, cap `MAX = 1 << 20`, local consts inside
  `extended_attributes`.
- `final_path` starts at 512 UTF-16 units.
- The `legacy_id_volume` name buffer `[0u16; 64]` and the filesystem allowlist
  `["FAT", "FAT32", "exFAT"]`.
- The alternation nesting limit `depth == 100` in the glob parser, as a bare literal.
- `OBJECT_ATTRIBUTES.Length` uses `unwrap_or(48)`, a hand-coded struct size as a fallback.
  48 is the x64 size and wrong on other targets. It should be a
  `const _: () = assert!(size_of::<OBJECT_ATTRIBUTES>() <= u32::MAX as usize)` with a
  plain cast, or a const.
- `MACHINE_VARIABLES` and the preset tables (fine where they are, but they are policy).

None of these can be injected. Tests of the EA growth loop and of the directory-buffer
refill cannot shrink them, so the multi-batch `read_dir` path and the EA doubling path
only run on Windows with real large directories or EA sets.

Enforceable: partly. A `limits` module per crate is a convention. A textlint for
`vec![0u64; <digits>]` or `const MAX` declared inside a function body is possible but
noisy.

### 2.2 Exclude inputs checked too late or not at all
- `if_present` names are never validated. An empty string, a name with `\` or `/`, or a
  non-UTF-8 expectation all compile fine and then never match. `excluded_by_marker` also
  skips every directory entry whose name is not valid UTF-8, without saying so.
- `larger_than = 0` is accepted and excludes every non-empty file below the roots (roots
  are exempt). That may be intended, but nothing points it out.
- `ExcludeHostPaths` entries that fail `local_directory` or `parse` are dropped silently
  inside `profile_glob_roots`. `lost_host_patterns` in the supervisor rebuilds part of
  this knowledge from outside (by comparing against stand-in `C:\Windows` and
  `C:\Users`) for system root and profiles directory, but never for
  `profile_image_paths`. A relocated profile whose path is rejected loses its
  user-caches and onedrive patterns without a warning.
- Enforceable: yes. Have `ExcludeSet::compile` reject bad `if_present` names with an
  `ExcludeError` variant, and return the dropped host paths, as `fntb::to_globs` already
  does with its `skipped` list, instead of the supervisor recomputing them.

### 2.3 Root casing and alias checks can only run on the live host
- `canonical_roots` is a no-op off Windows, and on Windows it swallows a re-parse failure
  (`let Ok(parsed) = parse(&wide) else { return root.clone() }`).
- `parse_roots` treats `D:\a` and `D:\A` as distinct, and its test says so.
- On a case-insensitive volume the overlap is only found at backup time, after
  `canonical_roots`, by `check_aliases`. Or it is not found at all when either root is
  missing: the root is then skipped with a warning, and both roots are walked, so the
  overlap is caught at the next run where both exist.
- Config-time `check-config` cannot catch it.
- Documented as intended ("the supervisor rechecks overlap"), but it is the
  validate-late pattern.
- Enforceable: no mechanical rule. The design fix is the `Roots` newtype in 1.2 carrying
  a "case-checked" state.

---

## 3. One channel, one implementation

### 3.1 Significant events with no record
- Directories pruned by `if-present` or by a glob, and files dropped by `larger-than`,
  leave no trace at all: no count, no sample. restic behaves the same, but hodd has
  `Notes` exactly for this. An `if-present` marker in a share root's child can drop a
  whole department's data silently. `hodd check-config` shows the rules, not their
  effect.
- `Notes` keeps only 5 samples per kind and is never logged item by item. That breaks the
  rule `worker.rs` states for entry errors: "Every error is logged, beyond the sample
  status keeps: the log is the only full record". For the 101st file whose security
  descriptor could not be read, there is no record anywhere of which file it was.
- Enforceable: by structure. Give hodd-source a `NoteSink` trait the worker implements:
  log every note, sample for status. Or have `Notes::warn` call a logging hook. A test
  that counts log lines against note counts would hold it.

### 3.2 Debug formatting in operator text
- `resolve.rs`: `format!("{reason:?} at {}", ..)` turns `BlockReason` into status text
  through `Debug`, so the operator sees `MountChanged at C:\Data\M`.
- `sys/windows.rs` `check_file`: "file changed class between stat and open (now
  {class:?})" prints `MetadataOnly("cloud placeholder (not hydrated)")` or
  `FilterFile(2147483667)`, a reparse tag in decimal.
- Enforceable: yes. Implement `Display` on `BlockReason` and `EntryClass`. A textlint on
  `:?}` inside `format!` in `crates/hodd-source/src` (tests excluded) is easy.

### 3.3 Inconsistent treatment of the same class of event: unrepresentable timestamps
- An mtime or ctime that `jiff::Timestamp` cannot represent raises `WalkNoteKind::Timestamp`.
- A creation time that is negative is dropped silently
  (`win.attrs.creation_time = u64::try_from(basic.CreationTime).ok()`).
- A FILETIME that `filetime_to_system_time` cannot convert is also dropped silently,
  because it returns `None` before `timestamp()` ever sees it.
- So one of three timestamp-loss paths is reported.
- Enforceable: by test. Route all three through `timestamp()`, or one `time_note`
  helper, and add a unit test per field.

---

## 4. Errors

### 4.1 NTSTATUS lost in translation
`open_relative` and `extended_attributes` convert NTSTATUS to a DOS code with
`RtlNtStatusToDosError`. An NTSTATUS with no mapping becomes `ERROR_MR_MID_NOT_FOUND`
(317), "The system cannot find message text...", and the original status value is gone.
What the operator gets names neither the status nor the call. Keep the NTSTATUS in hex in
the message (`io::Error::other(format!("NtCreateFile: {status:#010x}"))` when the
mapping gives 317). Enforceable: one helper (1.10).

### 4.2 Entry errors name the original path only
`io_error(original, during, e)` attaches the original path and the step. It never
attaches the read path: the shadow device path, or `\\?\C:\...`. Under VSS, "open
directory `C:\Data\x` failed: access denied" does not say whether the shadow or the live
volume refused. `Frame.read` and the `read` argument are available at every call site.
Enforceable: by signature. Make `io_error` take `(original, read, during, e)`.

### 4.3 Glob errors report the normalised pattern, not what the operator wrote
`ExcludeError::Glob { pattern, .. }` carries the pattern after `normalise`
(`\` converted to `/`, `**/` added). The origin (which preset, glob or FilesNotToBackup)
is known in `patterns` but dropped. `GlobError` is a bare `&'static str` with no
position. An operator who wrote `Data\[x` sees "invalid exclude glob `**/Data/[x`:
unclosed character class". Enforceable: by type, if `Glob` carries `origin` and the raw
string.

### 4.4 The supervisor's FilesNotToBackup validation compiles the set N+3 times
`add_files_not_to_backup` compiles the combined set. On failure it compiles each glob
alone. Then `ValidatedExcludes::try_from` compiles again, and the worker compiles again
on deserialise. The "which entries are bad" policy was invented at the call site because
`ExcludeSet::compile` stops at the first error. Have `compile` return every bad pattern
(or have `fntb::to_globs` validate each glob as it produces it), and the supervisor's
two-pass fallback goes away. Enforceable: by signature.

### 4.5 `canonical_roots` swallows a parse failure
`canonical_roots` swallows a parse failure: it keeps the root as configured, with no note
(see 2.3). Inputs were parsed already, so this is presumably unreachable. If so it should
say so (or be unrepresentable with the `Roots` newtype). If it is not, the caller should
hear about it.

### 4.6 `identity_chain` keeps building the chain after the lexical walk fails
`identity_chain` (both platforms) runs `lexical.and(resolved)`. When the lexical walk
fails partway, the resolved walk still appends to `chain`, and the partial chain is used
by `find_alias`, because `check_aliases` keeps non-empty chains even on error. This is
probably intended (use what is known), but the `SkippedRoot` message "alias check
incomplete" then names only the first error. Minor.

### 4.7 Nothing aborts on operator input
No panics, unwraps or expects in production paths of this crate. The one test-only
`panic!` is in a test resolver. Good.

---

## 5. Policy invented per call site

- **Identity verification.** Unix `open_dir` and Windows `listable` each restate "with
  expect, verify id and kind; without, require a dir". The shapes are parallel but kept
  separately, and the error texts differ ("not a directory" vs "not a directory (or a
  reparse point)"). These could share one helper in `sys/mod.rs` next to `verify`.
- **"Single filename component".** `ShadowWalk::next` checks with `Path::components`.
  Windows `open_relative` checks `contains('\\')` and non-empty. Unix `*_at` checks
  nothing and joins. Two of three platforms-or-layers check, with different rules: std's
  Windows component parser also treats `/` as a separator, and `open_relative` does not
  reject `/`. Defense in depth is fine, but say which one is authoritative.
- **Reading the enumeration's recall bit for a path.** `enumerated_recall` and
  `entry_name` both call `FindFirstFileW` on a path, with different preparation:
  `entry_name` goes through `verbatim_disk_path`, `enumerated_recall` trims trailing
  separators and uses the path as given. Make one `find_entry(path) -> Option<WIN32_FIND_DATAW>`.
- **Unsupported-path fallback for `Resolved::Blocked`.** `LiveResolver` and the
  `ShadowMap` error branch both set `at_entry: false` with a comment explaining the same
  rule ("names no mount: a mount point falls back to a link, a root fails"). A
  constructor `Resolved::unresolvable(reason)` would own it.

Enforceable: by structure only.

---

## 6. Ambient dependencies

The crate itself is clean. No clock, randomness or cwd reads, and the FNTB environment
lookup is injected (`to_globs(.., lookup)`). Notes:
- The supervisor injects `std::env::var` for `SystemDrive`, `ProgramData` and the
  ProgramFiles variables. `SystemRoot` comes from `ExcludeHostPaths` (the platform
  layer). So one FNTB entry may expand from two different sources of host truth: the
  process environment, and whatever `platform::exclude_host_paths` reads. Moving the
  machine variables into `ExcludeHostPaths` makes the worker-visible rules
  self-contained and the environment read single.
- `HOST_GRAMMAR` uses `cfg!(windows)`, and `RootGrammar` exists so tests can choose. Good.
- `Unix identity_chain` uses `fs::canonicalize`, so it is cwd-independent only because
  roots are absolute (guaranteed by `parse_roots`, not by the type; see 1.2).

---

## 7. Shared state and locking

- `SdPolicy` holds two `AtomicBool`s (`low`, `unreported`), both `Relaxed`. The
  "exactly one SACL warning" invariant rests on `swap` ordering in `open_meta` plus the
  `take_sacl_dropped` call in `ShadowWalk::stat`. That holds because there is exactly one
  `ShadowWalk` per `SdPolicy` and the walk is single-threaded. `SdPolicy` is created in
  `entries()`, so this is structural today. If hodd-repo ever stats in parallel from the
  iterator, `Relaxed` is still fine for a flag, so this is sound.
- `Notes` is an `Arc<Mutex<BTreeMap>>` and recovers from poisoning with `into_inner`. That
  is fine, but no lock is held across I/O.
- The `Dir` handles held in queued `BackupFile`s are documented as bounded by hodd-repo's
  read-ahead window. That bound lives in another crate, and nothing here names its
  constant. If hodd-repo raises the window, the handle count grows with it. This is a
  cross-crate invariant with no link in the type system or a test.

---

## 8. Unbounded growth

- **Per-frame listings.** Documented in `Frame`: one wide directory dominates memory, and
  every active ancestor holds its whole sorted `Vec<Entry>`. Nothing bounds a directory
  with millions of entries (common in mail stores and caches). This is a design choice,
  but it has no cap and no warning.
- **Exclude pattern multiplication.** `profile_glob_roots` returns one root per
  `ProfileImagePath`, and each `$UserProfile$` FNTB entry and each `user-caches` or
  `onedrive` pattern is multiplied by it. On a terminal server with thousands of
  profiles, that is 9 presets times N patterns, plus FNTB entries times N.
  - `fntb::to_globs` dedupes with `globs.contains`, which is O(n²).
  - `profile_glob_roots` also uses `roots.contains`.
  - The last-byte index helps matching, but every glob ending in `*` or a wildcard lands
    in `without_last_byte` and is tried on every path.
  Nothing caps or warns about this.
- **The glob compiler.** Alternation breadth is unbounded and nesting is capped at 100.
  The Thompson program is linear in the pattern, so it is fine. `MatchScratch` is
  allocated per `is_excluded` call, which is fine.
- The **EA buffer** is capped at 1 MiB, and the **reparse buffer** at
  `MAXIMUM_REPARSE_DATA_BUFFER_SIZE`. Good.

---

## 9. Secrets or personal data

- No key material passes through this crate.
- Walk-note samples and entry errors carry full user paths, for example
  `C:\Users\anna\AppData\...`. They go to `status.json`, the event log and the log
  stream. That is expected for a backup tool, but it is personal data in diagnostics,
  and the `user-caches` and `onedrive` presets make profile paths especially likely.
  Worth stating as an accepted property somewhere.
- Security descriptors and EA values are never formatted into messages. Good.

---

## 10. Code that is no longer load-bearing, or is mislabelled

- **`PrefixResolver` is documented as "Test and fake resolver"** but is part of the
  production worker protocol (`ResolverSpec::Prefix`, `AnyResolver::Prefix`). Only the
  fake VSS provider in `hodd/src/vss.rs` sends it. Its `block()` method is used only by
  hodd-source's tests. A production worker therefore accepts an arbitrary
  path-to-path remap from its job. Either gate `ResolverSpec::Prefix` behind the test or
  fake feature, or document it as a supported resolver.
- **`Dir(Arc<DirInner { handle: File }>)`** on Windows: a single-field struct inside an
  `Arc`. Could be `Arc<File>`.
- **`sys::Names`**: a type alias for `Vec<Entry>` used in two signatures.
- **`pub mod winattrs`** is public only for the `restic_windows_node` integration test.
  `pub mod excludes` exists for `excludes::preset` in `lost_host_patterns`, and
  `pub mod fntb` for the supervisor. `pub` is acting as test visibility here.
- **`Kind::MetadataOnly("unknown file type")` on Unix** can never be produced by a Linux
  filesystem std reports. It is dead in practice, but harmless.
- **textlint `except` entries keyed to exact source lines in this crate**
  (`verbatim-prefix-owner` allows the literal test line
  `r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1\dir"` and the `/// Live reads ...`
  doc line in `resolve.rs`). They are not dead, but they break silently on reformat:
  `require_live_paths` checks the path exists, not that the exception still matches
  anything.
- Nothing else found dead. `IdScheme::Legacy`, `SdPolicy` and the `cfg(any(windows, test))`
  items are all live on Windows.

---

## 11. Host assumptions and writes

- **Writes.** hodd-source writes nothing to disk in production. Tests use
  `hodd_test_fixture::TestDir`. Good.
- **FILE_ID_INFO.** Any filesystem other than FAT, FAT32 or exFAT that does not support
  `FileIdInfo` gets an entry error on every stat: a refusal, loud, per file. On some
  third-party filter or SMB-backed mount folders this would turn a whole subtree into
  errors. That is acceptable as policy, but `legacy_id_volume` also calls
  `GetVolumeInformationByHandleW` on every stat on FAT, with no per-volume cache.
- **Privileges.** The SACL fallback assumes `ERROR_PRIVILEGE_NOT_HELD` is the only
  "no SeSecurityPrivilege" signal. `ERROR_ACCESS_DENIED` retries without switching, per
  file, so on removable media each file costs two failed opens. This follows restic.
- **Case sensitivity.** See 1.3: excludes fold ASCII case on Linux, which is
  case-sensitive, a silent over-exclusion. On Windows they miss non-ASCII case variants,
  a silent under-exclusion.
- **Path length.** `final_path` grows its buffer. `entry_name` and `enumerated_recall`
  use `WIN32_FIND_DATAW`, which is fine for a single component.
- **`check_shadow_ancestors`** assumes shadow paths look exactly like
  `\\?\GLOBALROOT\Device\<name>\...`. Any other prefix is treated as live and skips the
  check ("Live roots may intentionally be reached through junctions"). A shadow map that
  ever produced `\\.\HarddiskVolumeShadowCopyN` or a `Volume{}` path would silently lose
  the ancestor check. The shape is owned by hodd-vss; this crate restates it.
  Enforceable: hodd-vss should expose `is_shadow_device_path` and this crate should call
  it. A test in hodd-vss would tie the producer to the predicate.

---

## Lateral findings

- **`Resolved::Outside` from `ShadowMap` for a crossed mount** becomes an
  `ErrorKind::Internal ... ask_report()` entry. For a mount point whose edge the map
  simply does not know (a mount added after planning), "please report this bug" is the
  wrong message. `resolve_mount` passes `Outside` through.
- **Mount-target type mismatch** in `ShadowWalk::mount`: a mount target that stats as a
  non-directory is wrapped twice: `failed(&original, io_error(.., io::Error::other(..)))`
  inside an `Option`. Fine, but it is the only place a crossed target's kind is checked.
  `open_dir` checks it again.
- **`ShadowWalk::next` name check** returns the error at `frame.original` (the parent),
  not at the bad child. The archiver then records an error against a directory path that
  was itself fine.
- **`check_file` compares `bh.dwFileAttributes` for the directory bit** but classifies
  with `handle_attributes`, which masks bit `0x40000`. That is consistent, but it shows
  the attribute word being cleaned per call site rather than once at read time. One
  `HandleAttributes(u32)` newtype would make it unrepresentable to classify raw handle
  attributes.
- **`render_warning` in worker.rs** joins up to 5 full paths and details on one line. With
  long UNC-free paths of 200 or more characters that line runs past a kilobyte in
  `status.json` and the event log. It is bounded, but at the edge of "so long nobody reads
  it".
