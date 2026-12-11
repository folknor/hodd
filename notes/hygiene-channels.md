# Hygiene: channels, errors, and secrets in diagnostics

From the hygiene hunt (six scopes, one Opus hunter each), questions 3, 4 and 9. Hunt reports
are work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-policy.md`, `hygiene-dead.md`, `hygiene-host.md`, `bugs.md`.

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

## CHN-002 - The worker protocol shares stdout with every linked crate

Any `println!` in hodd-repo, hodd-source or a dependency corrupts the channel, and the
supervisor's response is to `warn!` the whole line back. Proposed fix: a dedicated pipe
(an inherited handle or fd 3). **Enforce:** at minimum, `disallowed-macros` on
`print!`/`println!` in the worker-linked crates. (hodd-run)

## CHN-006 - Levels chosen by the wrong party

`hooks::run` logs every hook failure at `error`, including `on-failure = "warn"` and
after-hooks that status records as warnings. The caller knows the policy and should choose
the level. `supervisor.rs:567` logs a deadline/interrupt stop at `error` with `{stop:?}`. In
hodd-vss, a phase timeout is warned inside the crate and then reported again as an `Error`,
and a retried attempt is warned in hodd-vss and pushed again by hodd (`vss.rs:336`) with
different text. Cache failures use `warn!` in three text shapes plus a fourth prefix in
`layout.rs:287` (repo-storage proposes one `cache_warn(op, tpe, id, err)`). (hodd-operator,
vss-tooling, repo-storage)

## CHN-008 - Lines that omit the identifier needed to act

- `Id`'s `Display` prints 8 hex characters (`id.rs:78`), so every
  `attach_context("id", id.to_string())` (`check_id`, `check_at_most`, `cache.rs`,
  `decrypt.rs:175-211`, `index.rs:177,198-202`) gives a short id, while other sites use
  `to_hex()`. design.md already requires full ids in status and the journal.
  **Enforce:** full hex in `Display`, `short()` on demand.
- `NoProgress::finish` logs a bare `finished.`, and `to_indexed_ids` passes `""` as a
  progress prefix, which gives an empty info line.
- `repository.rs:317` logs `using no cache` whether the cache was disabled or failed.
- hodd: `repository access denied (HTTP {s})` and `repository probe failed` name no
  repository. `deadline: worker stopped` omits the limit. `worker ended without a report`
  drops the `ExitStatus` (a panic, a signal, OOM).
- hodd-vss: cleanup and timeout lines carry no snapshot-set id, and hodd never logs the set
  id either, although it is what `vssadmin list shadows /set=` needs. `verify_edges` warnings
  show shadow device paths instead of the operator's path.
- `Packer::add`'s send failure names the blob id but not its type or the file.

(repo-storage, hodd-run, vss-tooling, repo-datapath)

## CHN-009 - Errors that shed their cause or subject

- hodd-vss `ErrorKind::Win32` displays "CreateFileW failed for C:\Data" without the
  `io::Error`, and hodd's `error_text` never walks `source()`, so "Access is denied" is lost.
  The same applies to `WorkerSpawn`.
- Worker panics drop their payload (`WorkerPanicked`).
- `create` silently skips a retry when the budget is short, so "failed after 1 attempts"
  cannot be told apart from "retries off".
- hodd fs calls without paths: `hooks.rs:70,75`, `status::write`, `Journal::append` (all but
  the open), and `Journal::latest`'s `line?`. Repo-storage and hodd-operator suggest
  `fs-err`, or `disallowed-methods` on `std::fs::*`, as the mechanical rule.
- Hook failures do not name the log file. `HookStatus` has no `log` path, so an operator
  must know the `runs/<id>/<name>.log` convention.
- `archiver.rs:253` turns `parent.process(..).ok()` into a fresh Internal error with no
  directory.
- `construct_size_too_large_error` says u64 when it converts to u32/usize, and it is
  `Internal` for operator input.
- hodd-source identity failures are `io::Error::other(...)`, which a caller cannot tell from
  real I/O errors. A root that is a junction gets "not a directory (or a reparse point)"
  rather than "configure its target".
- `vss::release` reports a thread-spawn failure as `Unfinished`, with the false text "did not
  return within Ns".

(vss-tooling, hodd-operator, repo-datapath, hodd-source, hodd-run)

## CHN-013 - Failures swallowed

- `Cache::new(...).ok()` (`repository.rs:309-311`): permission denied or a full disk becomes
  an info-level "using no cache", although hodd always configures a cache, so every run
  refetches tree packs. **Enforce:** review only.
- `serde_json::to_string(&st).unwrap_or_default()` (`supervisor.rs:821`) writes an empty
  event. The status JSON is also serialised twice, in two styles.
- A stale manifest removal discards its error (`hooks.rs:73`).
- hodd-source `node()` EAs via `from_value(...).unwrap_or_default()`, a JSON round trip that
  exists only because hodd-repo does not export `ExtendedAttribute`. `winattrs::raw().ok()`.
  `unwrap_or(48)`/`unwrap_or(i32::MAX)` conversions.
- `check_aliases` (the bugs document has the defect).
- `SnapshotSummary::finalize` "ignoring Datetime error" and `Indexer::add`'s clock warning
  name no snapshot.

(repo-storage, hodd-operator, hodd-run, hodd-source)

## CHN-021 - Personal data flows undocumented

The event-log message is the full status JSON. It carries paths (so user names), hook error
text and artifact paths, lands in the Application log (readable by any local user), and is
shipped to whistle. `check-config` prints full hook argv, which nothing forbids from carrying
`-Password x`. hodd-source paths go verbatim into notes, status and the event log.
`gethostname()` and argv are written into snapshots by the library default (hodd sets
`command`). Proposed fix: state a data-flow policy. (hodd-operator, hodd-source,
repo-storage, repo-datapath)

## CHN-012 - Unmatched guidance placeholders print literally, and some paths feed formatted text into the template

Substitution is now a single pass, and context values are copied verbatim. Two gaps remain:
- A `{key}` with no matching context still prints literally, and nothing checks the source.
- Cache and local-backend errors (`cache.rs` around line 292, `local.rs` around line 493)
  prepend already-formatted text to the guidance, so braces in an interpolated value still
  enter the template and can match attached context.

**Enforce:** a source-walking test or a builder macro. (repo-storage)

## CHN-007 - `Debug` output still reaches operator text in a few places

The hodd-vss types now have `Display`, and hodd's VSS text uses it. `Debug` formatting still
reaches operator-facing text in hodd-source `resolve.rs` (blocked reasons), hodd
`commands/report.rs`, hodd `supervisor.rs`, and the VSS timeout error's optional cancellation
result in hodd-vss `error.rs`. (wave-4 lateral finding)

## CHN-020 - Password buffers are not wiped when they grow

Secrets now have redacting `Debug` throughout: `Credentials`, the AES key, `MasterKey`, `Mac`,
`DecryptBackend`, and the worker `Job` through a `Password` newtype. The job password and the
serialized job are held in `Zeroizing`. Two gaps remain:
- Buffers reallocated away from while a `Vec` grows (serde's deserialize, `read_to_end`) are
  not wiped.
- `password::load` returns a plain `Vec<u8>`, and its intermediate buffers are not wiped either.
- `repo::open` copies the bytes into hodd-repo's `Credentials` (`Secret<Vec<u8>>`), which is
  redacted but not zeroized, because hodd-repo has no zeroize dependency.

Pre-sizing the buffers or reading into a zeroizing fixed buffer would close this.
(repo-storage, hodd-run)

## CHN-005 - The packer's clock warning bypasses the diagnostics channel, and no lint keeps it so

Archiver and parent warnings now reach status through the worker's result or early warnings,
and they are logged once by the supervisor. Two gaps remain:
- The `SystemTime::elapsed` warning in `blob/packer.rs` still logs directly.
- No scoped `disallowed_macros` rule keeps `log::warn!` out of the data path.

Scan errors also still depend on the source attaching an optional `path` context.
(repo-datapath)

## CHN-014 - Remaining aborts on operator-controlled input in hodd-repo

The hodd side is done: hook commands are a non-empty `HookCommand`, and snapshot id display no
longer slices. Still to check in hodd-repo: `local.rs` `to_str().unwrap()` when a hook is
configured, `cache.rs` `Cache::location()` unwrapping the cache directory, the public
`NodeType::to_link` panic, and the `expect`s on pack counts read from index files
(`binarysorted.rs`). Some may have been removed in later waves; verify each. (repo-storage)
