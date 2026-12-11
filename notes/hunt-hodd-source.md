# Hunt: crates/hodd-source

Scope read in full: `src/{dirinfo,excludes,fntb,lib,mode,reparse,resolve,roots,source,winattrs}.rs`,
`src/sys/{mod,unix,windows}.rs`, `tests/{walk,restic_windows_node}.rs`,
`tests/fixtures/restic_windows_tree.json`, `Cargo.toml`. Followed into `crates/hodd/src/{worker,supervisor,config,vss,protocol,status}.rs`
and `docs/design.md` §2-§4.

Existing enforcement read first: `brokkr.toml` (only the windows-msvc lint sweep),
`tools/lint-stub-ar.sh`. There is no `[workspace.lints]`, no `clippy.toml`, no
`disallowed-methods`/`disallowed-types` list, and no crate-level lint attribute in
`hodd-source/src/lib.rs`. So every "enforce with a lint" answer below means adding the first
such config; the build can enforce it (brokkr runs clippy on both targets), it just does not yet.

Everything under `sys/windows.rs` is unproven (never run on Windows); findings there are
read-only reasoning.

---

## A. Bugs and likely bugs (flagged first, outside the eleven questions)

A1. **Unknown reparse tags are backed up as empty files. Windows Server Data Deduplication
files would lose their content.** `reparse::classify` maps every tag that is not
symlink / mount point / cloud to `ReparseClass::Other`, and `sys/windows.rs:297` makes that
`Kind::MetadataOnly`, which `source.rs:388-392` writes as an empty file node. The unit test
even uses `0x8000_0013` (that is `IO_REPARSE_TAG_DEDUP`) as the example "Other" tag
(`reparse.rs:201`). On a file server with Dedup enabled, most large files carry that tag.
`IO_REPARSE_TAG_WOF` (0x8000_0017, CompactOS / compressed system files),
`IO_REPARSE_TAG_APPEXECLINK`, `IO_REPARSE_TAG_HSM*`, `IO_REPARSE_TAG_WCI*` are the same
case. For dedup and WOF the filter driver serves the data on an ordinary read, so the content
can be read. Treating them as "metadata only, with a warning" makes the backup look complete
when it has none of the data. The warning goes into the capped `Notes` (see C1), so past the
first 100 entries the operator only sees a count. This rests on an assumption about the host:
that no filesystem filter is in use. Fix: an allow-list of "data-transparent" tags that are
read as normal files. The allow-list can be pinned by a `classify` unit test, one row per tag.
Whether a dedup file reads correctly when opened with `FILE_OPEN_REPARSE_POINT` must be
proven on Windows. That flag is passed on every open (`open_relative`, `path_open`).

A2. **Cloud-tagged and unknown-tag *directories* are written as file nodes with a directory
mode.** In `stat_basic` (`windows.rs:293-304`), `ReparseClass::Placeholder` always gets
`ModeKind::File`. `ReparseClass::Other` on a directory gets `ModeKind::Dir`, but both become
`Kind::MetadataOnly`, which `source.rs:392` writes as `NodeType::File`. The second case gives
a `"type":"file"` node with `mode = ModeDir|0o777`, which restic never writes. A hydrated
OneDrive folder carries a cloud reparse tag, so with Files-On-Demand the whole OneDrive tree
would be stored as empty files. That holds even for content that is fully local ("always
keep on this device"): the tag stays after hydration, and the `RECALL_*` attributes are not
what makes the classifier fire. Design §2 says placeholders are files. It never covers
placeholder or unknown-tag directories. Fix: carry "is directory" through `Kind`, for
example `MetadataOnly { dir: bool, why }`, or descend into cloud directories, which are
enumerable without hydration. Enforce with a unit test on a pure
`(attrs, tag) -> (Kind, ModeKind)` function. Today that mapping is inline in the
Windows-only `stat_basic`, so Linux cannot test it. Move it next to `classify`.

A3. **Each blocked root is reported three times through three channels.**
`ShadowWalk::dir` (`source.rs:322-335`) records `Notes::blocked_root` *and* returns
`Err(RusticError "root … is blocked")`. hodd-repo counts the `Err` in `error_count` and
passes it to the worker's `Errors` progress, which logs it at warn and stores it.
`supervisor.rs:672-675` then adds `"root {root} was blocked"` from `blocked_roots`. So status
lists the same event twice in `errors`, in two different wordings, and `error_count`
includes it as well. Pick one channel: either the error item (and drop `blocked_roots`), or
the note (and emit no `Err`). The fix is structural: a single `WalkEvent` enum owned by
hodd-source that the worker translates. It cannot be enforced by a lint.

A4. **`if-present` on a root silently drops the root.** `visit` skips glob excludes for
roots (`!is_root`), but `list()` still applies `excluded_by_marker` to them. A root
directory that contains `.nobackup` returns `Ok(None)`, so the walk emits nothing for it.
It is still in `snap.paths`, there is no warning, and there is no error. Either roots are
exempt from all excludes, or from none, and whichever applies must be stated and reported.
Enforce with a walk test (`tests/walk.rs` has the fixture for it).

A5. **The alias check silently degrades to a no-op.** `check_aliases` (`roots.rs:57-67`)
logs a root it cannot resolve at `debug` and skips it. It runs in the *supervisor*, but
`SeBackupPrivilege` is enabled only in the worker (`worker.rs:103`, `job.privileges`). On
Windows, `identity_chain` opens every ancestor with `FILE_READ_ATTRIBUTES` and no backup
privilege, so a root or ancestor whose ACL denies the service account fails. That disables
the overlap protection for that root, and nothing at warn level says so. The doc comment
says "the walk reports it", but the walk reports only a missing root. It cannot report a
root it can read (with the privilege) that the check could not. Fix: enable the privileges
before the check, or return the skipped roots and let the supervisor raise a warning.

A6. **Pre-1970 timestamps are silently dropped on Unix.** `sys/unix.rs:71-75` gives `None`
for negative seconds, and `source.rs:216` `timestamp()` drops any time `jiff` rejects,
also silently. On Windows, `filetime_to_system_time` is hodd-vss's and was not checked here.
The node then has no `mtime`, which changes parent matching (unmodified detection) for that
file on every run. Fix: use `UNIX_EPOCH - Duration` for negatives, and raise a note when a
time is dropped.

A7. **`identity_chain` on Unix compares lexical ancestors that `fs::metadata` follows.**
That is intended, but `Path::ancestors` of a root like `/a/link/..` cannot occur, because
`Dots` rejects it. So this is fine. What is not covered is a root whose own path fails
`metadata` (a dangling symlink): it is skipped, as A5 describes.

A8. **Design §2 has gone stale in several facts.** The code-block sketch shows
`ShadowSource { …, opts: SourceOptions }` (that field does not exist) and
`BackupFile { read_path, expect }` (the actual type is `{ original, read: Option<(OpenFrom, FileId)> }`).
The walk bullet says enumeration uses `FindFirstFileExW(FindExInfoBasic, LARGE_FETCH)` on
the resolved path. It actually uses `GetFileInformationByHandleEx(FileFullDirectoryInfo)` on
a handle. "Reparse points" says the tag comes from the enumeration data (`dwReserved0`). It
actually comes from a per-child `FileAttributeTagInfo` on the stat handle: `dirinfo::EA_SIZE`,
where the tag lives, is parsed by nobody (see J3). "Not backed up: Hard links … neither
restic's Windows stat path nor rustic's sets it [`links`]", but hodd sets
`links = nNumberOfLinks` (`windows.rs:317`) and `nlink` on Unix. The "As built (M2)"
paragraph below the sketch is accurate. The sketch and the two bullets above it contradict
that paragraph.

A9. **The "SACL not backed up for the rest of this run" note is charged to whichever file
happened to hit it first.** It is pushed into that one file's `WinMeta.notes`, and
`source.rs:221-222` prefixes it with that file's path. The operator reads it as a problem
with `C:\…\some.txt`. It is a process-level event and belongs to a run-level note, not a
per-path one.

A10. **Per-file warnings that repeat are not deduplicated.** `"security descriptor and EAs
not readable (access denied)"` (`windows.rs:401`) fires once per file. One folder with a
deny ACL fills all 100 `Notes` slots, and every later warning of a different kind is reduced
to a count. Group the warnings by kind (a count per kind plus the first N paths).

A11. **`ShadowWalk::root` resolves non-volume roots twice.** `root()` resolves, then
`visit` → `dir()` resolves again (`source.rs:301`, `409`). This is harmless with today's
resolvers. With `ShadowMap` it is wasted work, and it is a second decision point that could
answer differently.

A12. **`open_relative` sets `OBJECT_ATTRIBUTES.Attributes = 0` ("case-sensitive").** The
`obcaseinsensitive` kernel setting (default 1) makes the object manager case-insensitive
regardless of this flag, so in a directory with per-directory case sensitivity enabled the
lookup of `a` may return `A`. The id check (`open_at`/`open_dir_at`) then reports this as a
"changed identity" error, not a wrong read. The `stat_at` path has no id check, so it can
stat the wrong sibling of two that differ only in case. This depends on a host setting, and
which way it goes is not known without a Windows run.

---

## 1. One value, one owner

1.1 **"Is this string drive-absolute?" is implemented four times, and the copies already
differ.** The copies are `excludes::normalise` (letter + `:`, *no* separator required),
`roots::is_windows_shaped` (letter + `:`, or a leading `\`), `fntb::entry_to_glob` (letter +
`:` + `\`), and `hodd_vss::path::parse` (the real one). `normalise` treats `?:/x` (the FNTB
any-drive form) as *relative*, because `?` is not alphabetic, and turns it into `**/?:/x`.
It happens to match the intended paths only because `**` matches zero components. Owner
should be: hodd-vss's path module, with a `is_drive_absolute(&str)` helper. Enforce with a
text rule (grep for `is_ascii_alphabetic() && b[1] == b':'` outside hodd-vss) or simply by
removing the copies.

1.2 **The path → match-key normalisation is spelled twice in `excludes.rs`.**
`ExcludeSet::key` uses `to_string_lossy().replace('\\', "/")` and `matching` uses
`replace('\\', "/")` on a `&str`. `hodd check-config` (via `matching`) and the walk (via
`is_excluded`) therefore share no code, so a future change to one (for example stripping
`\\?\`) leaves `check-config` reporting something the walk does not do. Make `matching` take
a `&Path` and go through `key`. Enforce with a test asserting
`matching(p).is_empty() != is_excluded(p)` never holds over the preset test vectors.

1.3 **Preset names have two owners.** `PRESET_NAMES` and the `match` in `preset()` are kept
in step by hand. Adding a preset to the `match` and forgetting the list gives an error
message that omits it, and vice versa makes the error list a name that is then rejected.
Make it one `&[(&str, &[&str])]` table. Enforce with the type: both views derived from the
table.

1.4 **The string `"windows-system"` has three owners.** They are `excludes.rs` (the preset),
`supervisor.rs:284` (it gates reading FilesNotToBackup) and the design doc. A rename of the
preset silently turns off FNTB. The fix is a `pub const WINDOWS_SYSTEM_PRESET` in
hodd-source, or better, make FNTB part of the preset's own expansion, with the registry read
injected (see 6.2).

1.5 **The `\\?\` verbatim prefix is built twice.** `resolve::verbatim` and
`sys/windows.rs::identity_chain` (`r"\\?\".encode_utf16()`) both build it, and hodd-vss has
`ParsedPath::verbatim()` (`hodd-vss/src/path.rs:76`). These are three spellings. `verbatim`
also accepts any `\\`-prefixed path unchanged, including a UNC path that roots parsing
rejects. Owner should be hodd-vss `ParsedPath::verbatim`. `identity_chain` already parses
with hodd-vss and should call it rather than rebuilding.

1.6 **Windows attribute and tag constants are re-declared instead of taken from
windows-sys.** `reparse.rs` declares `FILE_ATTRIBUTE_{DIRECTORY,REPARSE_POINT,RECALL_*}` and
`IO_REPARSE_TAG_*`, `mode.rs` declares `FILE_ATTRIBUTE_READONLY`, and `windows.rs` declares
`ACCESS_SYSTEM_SECURITY`, while it imports other constants from windows-sys. The reason is
real: `reparse.rs`/`mode.rs` are portable so Linux can test them. What keeps the copies in
step: nothing. `dirinfo` already has the right pattern, a `const _: () = assert!(…)` in
`windows.rs` comparing against the windows-sys struct, and these constants should get the
same compile-time equality asserts (the windows-msvc lint sweep compiles them). The two
`FILE_ATTRIBUTE_*` homes (`reparse` vs `mode`) should become one module.

1.7 **The walk's warning cap and status's error cap are two unrelated limits on the same
status document.** They are `source::MAX_NOTES = 100` (warnings) and
`status::MAX_ERRORS = 20` (errors), plus the worker's `Errors` progress, which uses
`MAX_ERRORS` too. The cap for walk warnings is set in the library rather than by the status
owner. hodd-source should return everything (or a bounded, kind-grouped summary, see A10)
and the status module should own every cap. Enforce structurally: `Notes` takes its cap as a
constructor argument from hodd.

1.8 **The two `FileId` comparisons that encode "the file changed identity" are spelled
separately on each OS.** These are `check_file` + `open_dir_at` on Windows and
`open`/`open_dir_at` on Unix, with error strings duplicated across the four functions.
They should be one `sys::verify(expect, got)` returning a typed error (see 4.3).

## 2. Values nobody can find, change, or trust

2.1 **Tunables of this crate, all defined where they were first needed, none
configurable, none listed anywhere:**

- `MAX_NOTES = 100` (`source.rs:26`)
- directory enumeration buffer `8192 × u64` = 64 KiB (`windows.rs:183`)
- EA buffer start 1 KiB, `MAX = 1 << 20` (`windows.rs:449-450`)
- reparse buffer `MAXIMUM_REPARSE_DATA_BUFFER_SIZE` (fixed by the OS, fine)
- the preset glob lists (`excludes.rs:44-71`)

Nothing answers "what are hodd-source's knobs?". A `limits` module, or doc lines on
`ShadowSource::new`, would. Only `MAX_NOTES` is something an operator might want to tune.

2.2 **Presets hard-code `C:\Windows\…` and `Users\*`.** `WINDOWS_SYSTEM` excludes
`C:\Windows\Installer|WinSxS|SoftwareDistribution\Download|Temp`. On a host whose
`%SystemRoot%` is not `C:\Windows`, these globs match nothing and nobody is told (silent
degradation). FNTB (`fntb.rs`) does expand `%SystemRoot%`, so the same subject is resolved
two ways. `USER_CACHES`/`ONEDRIVE` and FNTB's `$UserProfile$` → `Users\*` assume the profile
root is `\Users`. It is set by `HKLM\…\ProfileList\ProfilesDirectory`, and it is relative,
so `normalise` makes it `**/Users/*/…`. That matches at *any* depth, for example
`D:\Shares\Users\anna\AppData\Local\Temp` on a file server that keeps redirected folders under
a share called `Users`. Fix: resolve `%SystemRoot%` and the profiles directory once in the
supervisor (where the registry is read) and hand them to `ExcludeSet::compile`.

2.3 **`ExcludeRules` is validated by compiling it, then compiled again, three times.** The
config load compiles it and discards the result (`config.rs:253`), the supervisor compiles
each FNTB glob alone to test it (`supervisor.rs:298-307`), and the worker compiles the whole
set again (`worker.rs:133`). Validation does happen at startup, which is good. But the wire
type is the unvalidated `ExcludeRules`, so the worker must handle a compile failure as fatal
at run time. A `ValidatedExcludes` newtype that serialises as the rules but can only be
built by a successful compile would make the worker's failure path unrepresentable, short
of a version mismatch between processes.

2.4 **`LOW_PRIVILEGES` is a process-global `static AtomicBool`** (`windows.rs:354`). No
test can reset it, and it can only be correct with one run per process. See 7.1.

## 3. One channel, one implementation

3.1 **Walk warnings are never logged.** `Notes::warn` only stores the message. The worker
puts it into the result, the supervisor puts it into status, and nothing calls `log::warn!`.
The source's *errors* go through `Errors::error`, which logs every one (`worker.rs:35`). So
the 101st blocked mount or metadata-only file is lost completely: it appears in no log and
no status, only in a number. The two event classes are treated inconsistently. Fix: log
every note at warn, as errors are, or (better) give `Notes` a sink owned by hodd.

3.2 **Operator text is assembled at each site, in three phrasings for the same class.** The
sites are `"{path}: not read ({reason})"`, `"{path}: metadata only ({why})"`, and
`"{path}: {note}"` for SD and EA notes. Nothing types them, so status cannot group or count
by kind (A10). Make `Notes` take an enum `{ BlockedMount, MetadataOnly(kind), Sd, Ea,
SaclDropped }` plus the path, and render it in one place.

3.3 **`Resolved::Blocked` reasons are formatted with `Debug`**
(`resolve.rs:97`: `format!("{reason:?} at …")`). The operator sees a Rust enum variant name.
Give hodd-vss's reason a `Display`. A lint can enforce this: clippy has no
"Debug in user text" lint, so it would need a text rule on `:?}` inside `format!` in
non-test code. That is noisy, so in practice it cannot be enforced.

3.4 **`check_aliases` logs from inside the library** (`log::debug!` in `roots.rs:63`) and
throws the error away. It is the only `log` use in the crate, and `log` is a dependency only
for it. Return the skipped roots instead (A5) and drop the dependency.

3.5 **`PrefixResolver`'s block reason, `"blocked by test resolver"`, is production text.**
`PrefixResolver` is not test-only: `vss.rs:490` builds `ResolverSpec::Prefix` for the
non-Windows fake VSS, and the worker accepts that spec from the job in every build.

## 4. Errors

4.1 **Typed errors are flattened to strings at the boundary.** `io_error` wraps
`io::Error` with the path and the step, which is good: a subject is attached. The identity
failures, though, are `io::Error::other("directory changed identity between stat and open")`
and are indistinguishable from real I/O errors by kind. A caller wanting "count races
separately" or "retry once" cannot tell them apart. Use a typed `SourceError` enum, and make
`io_error` map it to `ErrorKind`.

4.2 **Swallowed failures:**

- `node()`: `serde_json::from_value(...).unwrap_or_default()` for EAs (`source.rs:229`). The
  comment says it cannot fail. If it ever does, the EAs vanish without a note. This exists
  only because hodd-repo does not export `ExtendedAttribute` (a cross-crate workaround).
  Exporting the type from hodd-repo removes the JSON round trip and the swallow together.
  hodd-repo is our fork, so nothing prevents it.
- `winattrs::raw()` `.ok()`, and `to_generic` drops the key on failure. These cannot fail in
  practice. The `Option` plumbing could be an `expect`, which is honest, or the types could
  be serialised infallibly.
- `timestamp()`, `unix::time()` (A6).
- `u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).unwrap_or(48)` (`windows.rs:111`), and
  `i32::try_from(code).unwrap_or(i32::MAX)` (three sites). The first hard-codes the x64 size
  as a fallback, which is a host assumption on 32-bit (unreachable today, but a wrong value
  rather than a refusal).
- `check_aliases` (A5).

4.3 **"Not a directory (or a reparse point)" for a root.** `open_dir` on Windows refuses a
root that is a junction with a context-free `io::Error::other`. `io_error` adds the path,
so the subject is present. But "your root is a junction; configure its target" is the
actionable message, and it is lost.

4.4 **No aborts on caller-controlled input found.** The panicking calls in the crate are
in tests or are `const` asserts.

## 5. Policy invented per call site

5.1 **The privilege-fallback policy exists once (`open_meta`), but the "retry with
less access" ladder is mixed with the SD/EA decision in `stat_full`.** It is fine as one
owner. Note only that `Kind::Symlink` handles are opened with the full SD ladder too, and
the SD is then not read. The ladder is decided before the kind is known, so the open
requests access that is never used, and the `ACCESS_SYSTEM_SECURITY` privilege failure can
be charged to a symlink (A9).

5.2 **Validation of buffers coming off the OS: three hand-written little-endian cursors.**
These are `dirinfo::u32_at`, `reparse::{u16_at,u32_at,wide}`, and `winattrs::parse_full_ea`
(inline). Each re-derives bounds handling. `parse_full_ea` does not check that
`NextEntryOffset` advances past the record. A `next` smaller than the record makes it
re-read overlapping bytes, but it still terminates, since `b` shrinks by `next ≥ 1`.
`next == 0` would loop only if it were not the terminator, and it is the terminator. So it
is safe, but it is safe in a different way from `dirinfo`'s explicit
`next < FILE_NAME + len` check. One small `LeCursor` helper would own the rule. Enforce with
a fuzz/property test over all three parsers, which are portable.

5.3 **Name filtering of `.`/`..`.** `dirinfo` filters them. Unix relies on
`std::fs::read_dir`. The `Names` doc says "without `.` and `..`" for both. The contract is
held by convention, not checked.

## 6. Ambient dependencies

6.1 **FNTB expansion reads the supervisor's environment.** The call is
`fntb::to_globs(&values, |name| std::env::var(name).ok())` (`supervisor.rs:296`). The lookup
is injected into hodd-source, which is the right shape. But the environment is the service
account's (SYSTEM): `%UserProfile%`, `%TEMP%` and `%LocalAppData%` expand to the
*systemprofile* paths, not to "every user". Entries using them become wrong exclusions and
are not skipped. Only an *unknown* variable skips an entry. Windows' own backup expands
these entries per user. Restrict expansion to the machine-scope variables (`SystemRoot`,
`windir`, `SystemDrive`, `ProgramData`, `ProgramFiles*`) and skip the rest with a warning.
Enforce with a `fntb` unit test using a lookup that panics on user-scope names.

6.2 **The registry read (FNTB) and the preset that gates it live in different crates.**
hodd-source models FNTB as "raw strings handed in". That is testable, but it means the
`windows-system` preset is only complete when hodd remembers to merge it (1.4).

6.3 **`LiveResolver::verbatim` uses `cfg!(windows)` to decide path shape.** Tests on Linux
cannot exercise the Windows branch. The `\\?\` rule is pure string code and could be a plain
function tested on both OSes, with the `cfg` only choosing which one is called.

6.4 **Clock, randomness, cwd: not reached.** Good. `roots::parse_one` on Unix uses no cwd
(relative paths are rejected).

## 7. Shared state and locking

7.1 **`LOW_PRIVILEGES` is process-global, sticky state with an unstructural safety
argument.** It is correct only because one worker process does exactly one walk. If
`ShadowSource` were ever used twice in one process (a test harness, a future in-process
"check" walk, a retry), the second walk inherits "no SACLs" without the note, because the
note fires only on the `swap` that flips it. Move it into `Shared` (per-source
`AtomicBool`). That makes the scope structural and testable.

7.2 **`Notes` is `Arc<Mutex<…>>`, shared between the source and the caller, which reads it
after the walk.** Nothing ensures the read comes after the walk ends. `worker.rs` reads after
`archive` returns, which is correct by ordering. Returning the notes from a `finish()` that
consumes the walk would make that structural. hodd-repo's `ReadSource` API makes this
awkward, but hodd-repo is ours.

7.3 **`Dir` is `Arc<DirInner>` and is cloned into every `BackupFile`** (`OpenFrom::At`).
Directory handles therefore stay open until hodd-repo drops the `BackupFile`, which happens
after the content is read. That is bounded by hodd-repo's read-ahead, which this crate does
not know. See 8.2.

## 8. Unbounded growth

8.1 **One directory's names are collected in full before sorting** (`read_dir` → `Vec`).
A directory with millions of entries is held in memory, once per stack level. Sorting
requires that, so it is inherent, but nothing records the bound. `Frame` also holds an
`IntoIter` of the names for every ancestor on the stack. This is bounded by depth times
directory size.

8.2 **Open directory handles are bounded only by the consumer.** Every `BackupFile` holds an
`Arc` of its parent's handle. If hodd-repo queues many files from many directories
(parallel readers), handles accumulate. A bound belongs in a documented contract on
`ReadSource`, or the source could reopen by path when the handle is gone. As it stands it is
unbounded from this crate's view.

8.3 **`Notes::blocked_roots` is unbounded, but bounded by the number of roots.** Fine.
`messages` is capped and `total` is a counter. Fine.

8.4 **`extended_attributes` doubles the buffer up to 1 MiB, then errors.** Bounded. Fine.

## 9. Secrets or personal data in diagnostics

9.1 **File paths go verbatim into notes, errors, status and the Windows event log.** The
crate's own test fixture uses `C:\Users\anna\…` and `OneDrive - Firma` style names.
User-profile paths and file names are personal data on a file server. This is inherent to a
backup tool and probably acceptable, but no policy states it. The `check-config` output
(`matching`) is the same. No secrets were seen: the password never enters this crate.

## 10. Code that is no longer load-bearing

10.1 **`WindowsAttributes::from_generic` + `WinAttrError` + the `Filetime` `Deserialize`
derive** are used only by tests (unit tests and `tests/restic_windows_node.rs`). grep over
`crates/*/src` finds no production caller. They prove the codec round-trips, which is
real value, but they are kept as a public API that nothing uses. If a restore or verify
path is planned, they are a forward-looking API. If not, move them under `#[cfg(test)]` or
into the test file.

10.2 **`WindowsAttributes::is_empty`** has no production caller. Only the test uses it.

10.3 **`reparse::LinkTarget::{tag, relative}`** are computed and never read in production
(`link_target` uses `.target` only). `relative` is the only consumer of
`SYMLINK_FLAG_RELATIVE`. Restic records the target string only, so these fields are
probably dead.

10.4 **`dirinfo::FILE_ATTRIBUTES` and `dirinfo::EA_SIZE`** are only referenced by the
compile-time offset asserts. The parser reads names only. They are the remnant of the
design's plan to take the tag from enumeration data (A8). Either use them, which would save
one `NtCreateFile` + `FileAttributeTagInfo` per reparse child and is what the design says,
or delete them.

10.5 **The `pub` surface beyond what hodd uses** is `dirinfo`, `mode`, `reparse`, `sys`
(entire module, including `FileId`, `Stat`, `open_at` …), `fntb::{parse_multi_sz,
expand_env, entry_to_glob}`, `excludes::{preset, normalise}`, `ExcludeSet::larger_than`,
`resolve::{verbatim, to_wide, from_wide}`, `roots::find_alias`, and `BackupReader`. Most are
`pub` so integration tests or the Windows module can reach them. Pre-1.0 this is harmless,
but it hides which items are load-bearing. `pub(crate)`, with `#[cfg(test)]` re-exports,
would make "unused" visible to the `dead_code` lint. Enforcement: once they are
`pub(crate)`, rustc's `dead_code` holds this mechanically.

10.6 **`Resolved::Outside` handling in `root()`** collapses `Blocked | Outside` into a second
`dir()` call that re-resolves (A11). This is a compatibility shape, not dead code, but the
re-resolution is not needed.

10.7 **`ReparseClass::MountPoint` doc and `Kind::Symlink` doc mention "M1 (live) records
every one as a symlink; M2 lets hodd-vss's resolver cross verified mount folders".** The
walker never consults the resolver for a mount point that is a *child*: it stats it as a
`Symlink` and records it. Crossing happens only if the resolver maps the original path to a
different volume, and the walker never asks about a path it recorded as a link. Either the
M2 claim is stale or crossing is not wired. The latter would be a correctness gap for
`MountPolicy::Include`. Needs checking against `ShadowMap` (outside scope). As read, a
mount folder inside a root is always a symlink node, even under VSS.

10.8 **`tests/restic_windows_node.rs` tests hodd-repo's `Node` serde more than this crate.**
It would belong in hodd-repo, except that it also exercises `winattrs`. Fine where it is,
but note the dual owner.

## 11. Host assumptions and writes outside owned locations

11.1 **Filesystem filters (dedup, WOF, HSM) are assumed absent** (A1). On a different host
the result is a silent wrong answer: empty files with a capped warning.

11.2 **OneDrive / cloud files are assumed to be placeholders** (A2). Hydrated content is
skipped, and directories become files.

11.3 **`%SystemRoot%` is assumed to be `C:\Windows`, and the profile root `\Users`** (2.2).
On a different host the result is silent degradation: excludes do not match.

11.4 **FNTB expansion assumes the service account's environment is meaningful** (6.1). The
result is wrong exclusions.

11.5 **Privileges are assumed present for the alias check** (A5). The result is silent
degradation (the check is skipped).

11.6 **Object-manager case sensitivity** (A12). The result is a wrong stat target or a
spurious error.

11.7 **The 64-bit layout of `OBJECT_ATTRIBUTES`** (`unwrap_or(48)`), and an 8-byte-aligned
buffer assumed by the `FILE_FULL_DIR_INFO` asserts. The workspace builds only
`x86_64-pc-windows-msvc`, so this is fine today, but the 32-bit fallback value is wrong
rather than refused.

11.8 **Unix side: assumes `nlink`, `dev`/`ino` identity, symlink_metadata.** Linux only
runs tests. The `walk.rs` test asserts `inode != 0`, which holds on all common Linux file
systems.

11.9 **Writes outside owned locations: none.** The crate writes nothing. Tests use
`tempfile::tempdir()` (system temp, owned by the test). That is acceptable, though it
conflicts with the user's "never /tmp" rule for agents. That rule is about agents, not
tests.

11.10 **Clock and timezone:** `tests/restic_windows_node.rs::with_times_of` exists because
hodd-repo writes node times in the *local* zone. The snapshot bytes therefore depend on the
host's TZ, so tree blobs of identical content differ between hosts and dedupe less. That is
restic-compatible behaviour, but it is a host-dependent output the test has to mask.
Outside scope (hodd-repo), flagged.

---

## Enforcement summary

| finding | can be held by |
|---|---|
| 1.1 drive-absolute check | remove copies; text rule on the byte pattern outside hodd-vss |
| 1.2 key normalisation | test: `matching` ⇔ `is_excluded` over vectors |
| 1.3 preset table | type (single table) |
| 1.4 preset name | `pub const`, or move FNTB merge into hodd-source |
| 1.5 `\\?\` | text rule on `r"\\?\"` outside hodd-vss |
| 1.6 Windows constants | `const _: () = assert!(X == windows_sys::X)` in `windows.rs` (sweep compiles it) |
| 1.7 caps | structural: cap passed in by hodd |
| A1/A2 tag→kind/mode | portable pure function + table-driven unit test |
| A3 blocked root | structural (one event type); not lintable |
| A4 marker on root | walk test |
| A5 alias skip | signature returns skipped roots; test |
| 3.1 notes not logged | structural sink; not lintable |
| 7.1 global atomic | `clippy::disallowed_types` cannot target statics; review-only, or move into `Shared` |
| 10.x dead pub items | `pub(crate)` + rustc `dead_code` |
| 5.2 buffer parsers | property/fuzz test (portable) |
| 6.1 FNTB env | unit test with restricted lookup |
| A8 design drift | not mechanically enforceable; reword the sketch to point at "As built" |
