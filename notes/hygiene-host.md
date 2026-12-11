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

`AR_x86_64_pc_windows_msvc` is still an absolute path into one checkout. A comment in
`brokkr.toml` now records why, along with the `CC=true` PATH assumption: brokkr passes
`lint_sweep.env` values literally and has no project-root variable or config-relative path
resolution. This is blocked on that brokkr capability; once brokkr has it, switch to a
relative path. (vss-tooling, hodd-operator, repo-storage)

## HOST-003 - Tree blobs depend on the host time zone

`RusticTime` serialises node times with `TimeZone::system()` (`repofile.rs:170`), so the same
files produce different tree bytes on hosts with different TZ settings or across a DST
change, which costs dedupe. This is restic-compatible. hodd-source's
`restic_windows_node.rs::with_times_of` exists to mask it. Proposed fix: hand the zone in, or
write UTC (restic parses either). **Enforce:** `disallowed-methods` on
`TimeZone::system`. (repo-storage, hodd-source)

## HOST-005 - Parallelism sized by the core count, three times over

The rayon global pool drives `stream_sized` and `list_all`, so the number of concurrent NAS
requests equals the number of logical cores (possibly 64 or more against a small
rest-server). pariter's default threads are used in the archiver and in both packers, so on a
64-core box that is three pools of 64, each holding up to 8 MiB chunks. Nothing caps this or
logs it. Proposed fix: values in the tunables structs, logged once at start. The hunter could
not open pariter's source to confirm its default. (repo-storage, repo-datapath)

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

## HOST-007 - Configured root casing is used as-is

Tree serialization order, duplicate rejection and native-order parent lookup are now settled,
and design §2 says roots keep their configured spelling, letter case included. Changing a
root's case in the config therefore starts a new parent lineage, which means one full read, and
nothing says so. Canonicalising has to be owned by the supervisor, because parent selection
compares snapshot `paths` with `cfg.root_strings()`. The steps:
- Read each component's on-disk name once, before VSS and parent selection, with `FindFirstFileW`
  on `\\?\<prefix>\<component>`. That does not follow a junction at the component.
- Keep the configured spelling from the first component that fails the lookup or differs by
  more than case.
- Use the one canonical list for `Job.roots`, VSS `for_paths`, the hooks' root check and
  `root_strings()`.

Switching to canonical roots starts a new parent lineage, but there are no live hosts, so that
is acceptable (AGENTS.md). `open_relative` with `Attributes = 0` and a `stat_at` without a file-id check
also need a Windows run with case-distinct siblings. (repo-datapath, hodd-source)

## HOST-016 - No rule keeps tests out of the system temp directory

The tests that wrote under `env::temp_dir()` now own RAII temporary directories, and no
`env::temp_dir()` call remains under `crates/`. No brokkr textlint rule keeps it so. One
local-backend test still needs `sh`. (repo-storage)
