# Design hunt: hodd-source

Scope: `crates/hodd-source` (walk, resolver, roots, sys, reparse, winattrs, excludes,
fntb), followed out to `crates/hodd/src/{config,supervisor,worker,protocol}.rs` and
hodd-repo's `ReadSource`.

Overall: the low layers (dirinfo, le_cursor, reparse parsing, winattrs encoding, FileId)
are in good shape: pure, small, tested on Linux. The structural problems sit in the
middle: the walker's decision logic is spread over three layers and driven by loose
parameter tuples, the resolver's interface does not match the only two questions the
walker asks of it, roots and excludes are untyped values validated at several hops, and
`excludes.rs` is three modules wearing one name.

---

## 1. Entry policy is split across sys, reparse and the walker

**Now.** What hodd does with an entry is decided in three places:

- `reparse::classify` turns attributes and tag into an `EntryClass` (Windows only, called
  from `sys/windows.rs`).
- `sys/windows.rs::stat_full` then makes *recording* policy: which kinds get a security
  descriptor and EAs (`with_sd`), and which kinds have `PROVIDER_STATE` masked out of the
  recorded attributes. `stat_basic` decides that `size` is zero for non-files.
- `sys/mod.rs::Stat::blocked_mount` repeats the `PROVIDER_STATE` mask and rewrites
  `mode` for a mount recorded as an empty dir.
- `source.rs::visit_stat` maps `Kind` to `NodeType`, decides descend / cross / emit-empty /
  error-for-root, and emits notes.

`EntryClass` and `Kind` are nearly the same enum translated one to one in `stat_basic`;
`Kind` additionally carries the link target. The "this restores as a plain object, so
strip provider state" rule exists twice, in two files, applied at two different times
(stat vs mount fallback).

**Cost.** Anyone changing how an unread or filter-backed entry is recorded must find all
three places; the Unix build never runs the `stat_full` half, so the Linux tests of
`visit_stat` (which hand-construct `Stat` with a doctored `kind`) do not see the recording
policy at all. A new kind (say, a future placeholder class) needs edits in reparse, sys,
sys/mod and source.

**Right shape.** The OS layer returns a raw observation: attributes, tag, link buffer,
recall hint, ids, times, SD/EA results. One portable function, `plan(observation,
origin) -> Plan`, owns classification *and* recording: `Plan::{Descend, Cross,
Emit { node_type, attrs_to_record, with_sd, open }, Unread { as_dir, why }, Fail }`.
`EntryClass` and `Kind` collapse into it, `blocked_mount` disappears into the same
function, and `visit_stat` becomes a small interpreter of `Plan`. Everything except the
syscalls becomes Linux-testable, including the SD/EA and attribute masking that today is
"unproven until run on Windows". Reach: reparse.rs, sys/mod.rs, sys/windows.rs,
source.rs; no change outside the crate.

## 2. `is_root` and `At` encode the entry's origin as loose, partly invalid tuples

**Now.** The walker threads `(original, read, at: Option<(&Dir, &Entry)>, is_root: bool)`
through `visit`, `visit_stat`, `file`, `dir`, and `list` takes `at: Option<(&Dir,
&OsStr)>` plus `expect: Option<FileId>` plus `is_root`. `None` for `at` means either "a
root" or "a crossed mount target"; `is_root` then disambiguates. `list` matches
`(Some(at), Some(expect))` and sends every other combination to the path open, so the
representable state `(Some(parent), None)` silently opens a child *by path*, the exact
thing the handle-relative design exists to avoid. Nothing produces it today; nothing
prevents it either.

The root exemption ("explicit roots are exempt from child rules", "an unread root is an
error") is re-implemented at six sites: glob exclusion, `if-present`, `larger-than`,
`OpaqueDir`, `MetadataOnly`, `Blocked`, each building its own `RusticError` (three of them
the same "root `{path}` is not read" message).

**Right shape.** One enum, `Origin::{Root, Child { parent: &Dir, entry: &Entry },
MountTarget}`, from which the open method and the strictness both follow, and a single
`fn unread(origin, why) -> Outcome` that turns into an error for `Root` and a note
otherwise. `list` takes `Origin` plus a non-optional `FileId` except for the synthesised
volume root, which gets its own constructor. Reach: source.rs only.

## 3. The resolver answers a general question the walker never asks

**Now.** `Resolver::resolve(&Path) -> Resolved` maps any original path. The walker asks
it exactly two things: where to read a root, and whether to cross a mount point. For the
second, the answer has to be post-processed by `resolve::resolve_mount`, which compares
the mapped path with the read path ("unchanged means no mapping") and consults
`Resolved::Blocked { at_entry }`. `at_entry` exists only so that a block on an ancestor
does not apply to a mount below it; `ShadowMap`'s impl computes it by counting path
components of two UTF-16 strings (`depth`), because the map's own `Resolution` has lost
that fact by the time it reaches hodd-source. `PrefixResolver::block` documents that a
block on an ordinary directory "has no effect there" - the interface promises more than
the walker honours. `Resolved::Outside` is a bug signal that every caller must handle.

**Cost.** The crossing rule is reconstructed from string equality and depth arithmetic in
two crates (`hodd_vss::path::ShadowMap::resolve` knows which edge it consumed; hodd-source
re-derives it). The fake resolvers in tests and the production `ShadowMap` can disagree
about what `at_entry` means without anything failing.

**Right shape.** Two methods matching the two questions: `root(&Path) -> RootRead`
(`Read(p) | Blocked(reason)`) and `mount(original: &Path, read_here: &Path) ->
Crossing` (`Stay | Cross(p) | Blocked(reason)`). The topology owner (ShadowMap in
hodd-vss) answers `mount` directly from its mount-edge table, which is where the "is
there an edge at exactly this folder" fact lives; `at_entry`, `depth` and
`resolve_mount` go away. `Outside` becomes an error from `root` only. Reach: resolve.rs,
source.rs, hodd-vss `path` (ShadowMap gains an edge lookup), worker.rs `AnyResolver`.

Related: `ResolverSpec::Prefix` and `AnyResolver::Prefix` put a test fake into the
production worker protocol, and the "first non-Outside wins" composition for multiple
prefixes lives in worker.rs rather than with `PrefixResolver`. With no backwards
compatibility to keep, a `PrefixResolver` that takes the list itself (or a cfg-gated
test-only spec) keeps fake behaviour out of the production dispatch.

## 4. Roots are `Vec<PathBuf>` validated by convention at four hops

**Now.** `config.rs` calls `parse_roots` (lexical, sorted, non-overlapping) at load;
`validated_roots` calls `canonical_roots` (on-disk casing, re-sort) and `check_aliases`
(lexical overlap again, then id chains) at run time; the result goes over the protocol in
`Job.roots`; the worker passes it both to `ShadowSource::new` and, separately, to
`archive_with_parent_outcome(..., &job.roots)`; `ShadowWalk::root` re-validates the
drive-absolute shape on Windows. `ShadowSource::new` documents "must come from
`parse_roots`" but takes any `Vec`. `canonical_roots` on Windows silently returns the
input unchanged when `parse` fails, relying on the earlier hop having rejected it.

**Cost.** The sorted/non-overlapping invariant that hodd-repo's tree builder needs is
held by a comment. Two lists that must be identical (source roots and snapshot paths) are
passed separately. The Windows-only check in `root()` is dead on every valid path and is
the only defence against a hop being skipped.

**Right shape.** A `Roots` newtype (sorted, non-overlapping, parsed) that only
`parse_roots` constructs and that `canonical`/`check_aliases` consume and re-emit, with
serde on it for the protocol (deserialisation revalidates, like `ValidatedExcludes`).
`ShadowSource::new` takes `Roots`; hodd-repo takes the snapshot paths from the source
(`ReadSource::roots()`), so they cannot diverge. The check in `root()` then becomes a
debug assertion. Reach: roots.rs, source.rs, config.rs, protocol.rs, worker.rs,
hodd-repo `ReadSource`/`archive_with_parent_outcome`.

## 5. `excludes.rs` is a glob engine, a rule model and a preset catalogue in one file

**Now.** 1400 lines: a hand-written glob parser and Thompson NFA with a last-byte index;
the serde wire/config model `ExcludeRules` (user fields mixed with supervisor-resolved
`system_globs` and `host_paths`); the preset catalogue with host-path expansion;
`ValidatedExcludes` for the protocol; `if_present` and `larger_than`, which are not globs
but ride in `ExcludeSet` and are enforced by the walker (`source.rs` implements the size
rule, `ExcludeSet::excluded_by_marker` the marker rule).

The compile lifecycle is spread across processes: config.rs compiles with empty
`host_paths` (so host-dependent presets validate as nothing), supervisor.rs clones the
rules, fills host paths, compiles again, and for FilesNotToBackup compiles the whole set
once and then each glob singly on failure; the worker deserialises and compiles a third
time. The `ExcludeSet` inside `ValidatedExcludes` built at config time is never used for
matching.

**Cost.** User config and host-derived state share one struct with `deny_unknown_fields`
and serde defaults, so the type does not say which fields a user may set; the split is
held by config.rs constructing it field by field. Validation at config time cannot see
the globs that will actually run. The engine is the riskiest code in the file (it
reproduces historical globset byte-class quirks) and is hard to review next to preset
lists.

**Right shape.** Three modules: `glob` (parser + matcher, no hodd knowledge), `presets`
(catalogue + host expansion, plus `fntb`, which is the same kind of thing), and the rule
model split into `UserExcludes` (config) and `ResolvedExcludes { user, host_paths,
system_globs }` built once in the supervisor and sent to the worker. `fntb::to_globs`
should return validated globs (it already has the compiler at hand) so the supervisor's
compile-all-then-each loop disappears. Rename `fntb` to `files_not_to_backup`: it is a
public module and the abbreviation is opaque. Reach: excludes.rs, fntb.rs, config.rs,
supervisor.rs, protocol.rs, commands.rs, report.rs.

## 6. Walk diagnostics: shared-mutex accumulator, split rendering, duplicate sampling

**Now.** `Notes` is `Arc<Mutex<BTreeMap<..>>>`, cloned out of `ShadowSource` before the
walk and read after. The walk itself is a single-threaded iterator; the mutex exists only
because the handle is taken before the iterator is moved into hodd-repo. Detail strings
are written in source.rs, headlines in worker.rs `render_notes`. worker.rs reimplements
the same count-plus-five-samples logic for `changed_files` on its own
`Arc<Mutex<WalkNoteGroup>>`. The SACL-dropped warning travels sys (`SdPolicy` atomics) ->
source (`take_sacl_dropped`) -> winattrs (`WindowsMetadataNote::SaclDropped`) -> Notes:
three hops for one boolean, with an atomic swap protocol to avoid losing it.

**Right shape.** A small `Samples<K>` accumulator type (count + capped samples), used by
both the walk and the worker. `WalkNoteKind` owns its headline text next to its detail
text. `SdPolicy` becomes plain walk state that emits the note itself when it flips, given
the notes sink. Whether the sink is a mutex or is handed back at the end depends on
hodd-repo's API; if `archive_with_parent_outcome` returned the source (or its iterator)
the lock would be unnecessary. Reach: source.rs, sys, winattrs.rs, worker.rs.

## 7. cfg-shaped types

`Kind` has variants gated `cfg(any(windows, test))` and `cfg(not(windows))`;
`WinMeta::notes` is gated; `mode` constants are gated per OS; `Stat::blocked_mount` is
gated. The type therefore differs between the Linux test build, the Linux release build
and the Windows build, and the `windows-msvc` clippy sweep sees a third variant of the
match in `visit_stat`. Making the portable enums unconditional (the OS layer simply never
produces some variants) removes most of the `cfg` sprinkle and the `allow(dead_code)`
attributes, and lets one set of tests cover every arm. Falls out of finding 1.

## 8. Unix sys is path-based, so the walk tests prove a different traversal

`sys/unix.rs`'s `Dir` is a path and every `*_at` is `join`. The Windows contract the
walker is designed around (children opened relative to a validated handle, no path
re-lookup) is therefore never exercised on the platform where the walk is tested; the
Unix side only checks ids after the fact. A real `openat`/`fstatat`/`O_NOFOLLOW`
implementation (rustix) would make Linux runs as swap-safe as Windows is meant to be and
let the identity tests mean the same thing on both. Reach: sys/unix.rs only.

## 9. The Windows path grammar lives in the VSS crate

hodd-source pulls `parse`, `verbatim_disk_path`, `has_drive_prefix`,
`is_drive_absolute`, `parse_reparse_link`, the reparse tag constants and
`filetime_to_system_time` from `hodd_vss`. config.rs and excludes reach the same grammar
through hodd-source. hodd-vss is thus also the project's Windows-path and
Windows-metadata utility crate; the dependency from the source walker onto the VSS
requester is incidental, not semantic. A small `hodd-winpath` (pure, portable) crate that
both depend on would put the grammar where both consumers can see it, and would let the
reparse buffer parser live in one place instead of split between `hodd_vss::path` and
`reparse.rs`.

## 10. restic's Windows node encoding sits in the source, not the repository crate

`winattrs.rs` encodes restic's `generic_attributes` (key names, Go JSON shapes, base64 SD)
and builds `ExtendedAttribute`s. That is repository format, the central contract, and
hodd-repo already owns `Node`. Today the source produces raw JSON blobs and hodd-repo
treats them as opaque. A typed `WindowsAttributes` on hodd-repo's `Node` (serialised
there) puts the format next to the rest of the node format and its snapshot tests; the
source fills typed fields. The restic fixture test (`tests/restic_windows_node.rs`) would
move with it.

---

## Lateral notes

- `node()` records `device_id: st.id.volume`. Under VSS this is the shadow volume's serial
  as seen through the handle. If that differs per snapshot and hodd-repo's parent matching
  or stock restic's change detection consults `device_id`, unchanged files would look
  changed on every run. Worth confirming which serial the shadow handle reports and
  whether any comparison uses it.
- `canonical_roots` on Windows sorts after re-casing but `check_aliases` is the only
  overlap check after it; that is correct but relies on call order in config.rs
  (finding 4 would make it structural).
- `ShadowWalk::next` validates that each enumerated name is a single component and
  `open_relative` checks for a backslash again; one place (the `Entry` constructor in sys)
  would do.
- `lib.rs` re-exports `PrefixResolver` (a test fake) as public API next to the production
  resolvers.
