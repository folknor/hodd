# Hygiene: host assumptions and writes outside owned locations

From the hygiene hunt (six scopes, one Opus hunter each), question 11. Hunt reports are work
documents: an entry may be wrong, and the fix pass verifies before acting. The raw reports
are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-channels.md`, `hygiene-policy.md`, `hygiene-dead.md`, `bugs.md`.

```
1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.
```

## HOST-001 - `brokkr.toml` hard-codes one checkout's absolute path

`AR_x86_64_pc_windows_msvc = "/home/folk/Programs/hodd/tools/lint-stub-ar.sh"`. In any other
clone, for any other user or in a moved tree, the sweep either fails in the zstd-sys/ring
build scripts with an error that says nothing about the stub, or silently uses a stale copy.
`CC_... = "true"` assumes a `true` binary on PATH. Proposed fix: a project-root variable or
paths relative to `brokkr.toml`, if brokkr supports either; otherwise say in a comment that
the duplication is forced. Reported independently from three scopes.
(vss-tooling, hodd-operator, repo-storage)

## HOST-002 - The library's default cache is rustic's cache directory

`Cache::new` (`cache.rs:463-474`) falls back to `dirs::cache_dir()/rustic/<repo id>`, with the
same layout as rustic. With `RepositoryOptions::default()` hodd-repo writes into another
tool's state and evicts from it: it removes snapshots and indexes not listed, and deletes
day-old `*-tmp-*` files, which may be a live rustic writer's. hodd is safe only because every
caller passes its own `cache_dir`. **Enforce:** `CacheChoice::{Off, At(PathBuf)}` with no
ambient default. (repo-storage)

## HOST-003 - Tree blobs depend on the host time zone

`RusticTime` serialises node times with `TimeZone::system()` (`repofile.rs:170`), so the same
files produce different tree bytes on hosts with different TZ settings or across a DST
change, which costs dedupe. This is restic-compatible. hodd-source's
`restic_windows_node.rs::with_times_of` exists to mask it. Proposed fix: hand the zone in, or
write UTC (restic parses either). **Enforce:** `disallowed-methods` on
`TimeZone::system`. (repo-storage, hodd-source)

## HOST-004 - Maintenance window uses the system zone silently

`no-start-after` uses `ZonedDateTime::now()`. If jiff cannot determine the zone it falls back
to UTC silently. A wrong or changed host zone shifts the window, and DST skips or doubles a
`02:00-03:00` window once a year. `New-ScheduledTaskTrigger -At` is also local time. Proposed
fix: log the zone used, or let the config name it. (hodd-operator, hodd-run)

## HOST-005 - Parallelism sized by the core count, three times over

The rayon global pool drives `stream_sized` and `list_all`, so the number of concurrent NAS
requests equals the number of logical cores (possibly 64 or more against a small
rest-server). pariter's default threads are used in the archiver and in both packers, so on a
64-core box that is three pools of 64, each holding up to 8 MiB chunks. Nothing caps this or
logs it. Proposed fix: values in the tunables structs, logged once at start. The hunter could
not open pariter's source to confirm its default. (repo-storage, repo-datapath)

## HOST-006 - `%SystemRoot%` assumed to be `C:\Windows`

The `WINDOWS_SYSTEM` preset hard-codes `C:\Windows\Installer|WinSxS|...`, while FNTB expands
`%SystemRoot%`, which resolves the same subject two ways. On a host where it differs, the
globs match nothing and nothing says so. Proposed fix: resolve it once in the supervisor and
pass it to `ExcludeSet::compile`. The over-broad `Users\*` match is in the bugs document.
(hodd-source)

## HOST-007 - Root and name case on case-insensitive NTFS

- `Parent::p_node` compares names byte-wise, and hodd-source upper-cases only the drive
  letter, so changing `C:\Data` to `C:\data` in the config silently re-reads everything.
  Proposed fix: canonical case from `GetFinalPathNameByHandle`, or log "parent had no entry
  for root X".
- Tree node sort order (`OsStr`/WTF-8 byte order) is a cross-crate invariant with no owner.
  `Tree::add` just pushes, and a mismatch silently breaks parent matching and fails restic
  `check`. Proposed fix: assert or sort in `TreeArchiver`, with a test over case variants
  and non-BMP names.
- `open_relative` passes `Attributes = 0`, but `obcaseinsensitive` (default 1) makes lookup
  case-insensitive anyway. In a case-sensitive directory, `stat_at` (no id check) can stat
  the wrong sibling. Which way it goes needs a Windows run.

(repo-datapath, hodd-source)

## HOST-008 - Archiver tree-name mapping trusts hodd-source to strip prefixes

`comp_to_osstr` maps `\\server\share` to `share` and `\\?\GLOBALROOT\…` to `GLOBALROOT`. That
is unreachable today, because roots reject UNC and shadow paths are mapped, but nothing pins
it. Proposed fix: a test that the archiver never sees `\\?\`. Synthesised directories get
Unix `0o755` with no mtime, which matches restic. (repo-datapath)

## HOST-009 - Event source registration assumed done by the task script

If `register-task.ps1` was not run, events land with "description cannot be found", silently.
Proposed fix: `check-config` checks the `EventLog\Application\hodd` key, or hodd registers
the source itself. (hodd-operator)

## HOST-010 - `sql-backup.ps1` host assumptions

- It uses `System.Data.SqlClient` (deprecated in favour of `Microsoft.Data.SqlClient`).
- It assumes SYSTEM is sysadmin and that the SQL service account can write `-Stage`, and does
  not check either up front, so the first failure comes mid-loop.
- `database_id > 4` includes `distribution` and SSISDB-style databases, probably on purpose.
- `CommandTimeout = 0` means only hodd's kill stops it, and that kill does not reach SQL
  Server.
- `register-task.ps1` `-Argument` would break on a config path ending in `\`.

The PowerShell version and cleanup-race defects are in the bugs document. (hodd-operator)

## HOST-011 - Interop binaries: linux/amd64 only, unverified, in a directory with two owners

`fetch-interop-bins.sh` fetches only `*_linux_amd64`, so on aarch64 or macOS the test fails
with an exec error. It verifies no checksums, although restic publishes `SHA256SUMS`.
`research/bin/` reuses `research/`, the ignored reference-source clone area, as a
test-fixture cache, so cleaning `research/` to re-clone breaks `brokkr check`. Proposed fix:
an arch precondition in the test, checksum verification in the script, and a dedicated
ignored directory with its own `.gitignore` comment. (vss-tooling)

## HOST-012 - vss-bindgen depends on whatever rustfmt is first on PATH

A formatter difference shows up as `bindings_are_current` failing in every `brokkr check`.
The design accepts this. `workspace_root()` bakes the build host's path in via
`CARGO_MANIFEST_DIR`. (vss-tooling)

## HOST-013 - The shipped Windows feature set is never linted

The sweep sets `hodd-vss/fault-injection`, and feature unification with `hodd` adds `serde`.
The shipped set (serde, no fault-injection) and the bare crate are never clippy-checked for
Windows. **Enforce:** one more `[[lint_sweep]]` without the feature. (vss-tooling)

## HOST-014 - Windows platform assumptions in hodd and hodd-source

- `contain` needs nested job objects (Server 2012+). On older hosts the run is refused with
  "starting worker: ...", which does not say why.
- `Instant` deadlines exclude suspend on Linux.
- `OBJECT_ATTRIBUTES` falls back to 48 bytes (`unwrap_or(48)`) and `FILE_FULL_DIR_INFO`
  alignment is asserted. Both assume x86_64, which is the only target today; the result is
  wrong rather than refused on 32-bit.
- The privilege ladder opens symlinks with full SD access and then never reads the SD.
- Remote ancestors (a junction to a share) are refused with a Win32 error rather than
  `NotLocal`. The 64-unit `mount_target` buffer assumes GUID name length, and fails loudly.
- Old hosts without `IsWow64Process2`, and missing admin rights, are detected and refused.
- design §9 should state which TLS root store the ring/reqwest build uses on Windows, since
  the `ts.net` chain depends on it.

(hodd-run, hodd-source, vss-tooling)

## HOST-015 - Directory durability and link-based renames

`sync_dir` is a no-op on Windows (documented as unverified). `create()` canonicalises to `\\?\`
paths, whose `ancestors()` would include `\\?\C:\` once Windows sync is implemented. On
non-Linux, non-Windows hosts `persist_noclobber` is link+unlink, which fails on FAT/exFAT. The
cache's mtime-based stale-temp eviction can drop a live temp after a clock step (documented).
The cache inherits the directory ACL, which is acceptable because it holds only encrypted
data. (repo-storage)

## HOST-016 - Tests writing outside locations they own

`backends/local.rs:660-667,707-714` create `rustic-local-backend-test-…` directly under
`env::temp_dir()` and leak them when a test fails. Every other test uses `tempfile`. They
also need `sh`. **Enforce:** a text rule against `env::temp_dir()` in `src/`. Repo-datapath
and hodd-source note that `tempfile::tempdir()` uses the system temp directory and suggest
`CARGO_TARGET_TMPDIR`, which `hodd-vss/tests/windows.rs` already uses. (repo-storage,
repo-datapath, hodd-source, vss-tooling)

## HOST-017 - The reserved DOS device list is incomplete

hodd-vss's path parser omits `CONIN$`, `CONOUT$` and the superscript `COM¹-³`/`LPT¹-³`, which
breaks its promise of "one meaning to both Win32 and the mapper". (vss-tooling)
