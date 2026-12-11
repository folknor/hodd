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

## CHN-001 - Operator output bypasses any channel

`password_set` and `init` print success with `eprintln!` (`commands.rs:112,132`), without
the log prefix. `vss_test` prints findings to stdout and the failure to stderr, so the order
differs between console and pipe. `password.rs:71` has a bare `eprintln!()`. Three commands
build column-aligned text ad hoc with three widths (`larger-than` breaks alignment).
`vss::print_created` is command output living in the run module. Proposed fix: a small
`report` module for human output, with `--json` via `Serialize`. **Enforce:** clippy
`print_stdout`/`print_stderr` deny, with `#[allow]` only in `report` and `logging`.
(hodd-operator, hodd-run)

## CHN-002 - The worker protocol shares stdout with every linked crate

Any `println!` in hodd-repo, hodd-source or a dependency corrupts the channel, and the
supervisor's response is to `warn!` the whole line back. Proposed fix: a dedicated pipe
(an inherited handle or fd 3). **Enforce:** at minimum, `disallowed-macros` on
`print!`/`println!` in the worker-linked crates. (hodd-run)

## CHN-003 - Status warnings and log lines disagree about the same run

The supervisor has `error()` (log and push), but about 15 sites push warnings directly. Some
are logged, most are not (unreadable snapshot files, listing failures, FNTB, VSS fallback,
VSS release, hook warnings). Aborting hook errors are pushed without logging. Proposed fix:
`fn warn()` plus private vectors in a `Report` type. **Enforce:** encapsulation. (hodd-run)

## CHN-004 - Walk notes are never logged and are capped before anyone sees them

`Notes::warn` only stores. The source's errors are logged one by one (`worker.rs:35`). The
101st note appears in no log and no status, only in a count. One deny-ACL folder fills all
100 slots with "security descriptor and EAs not readable", which pushes out every other
kind. Notes are assembled ad hoc in three phrasings. The once-per-run "SACL not backed up
for the rest of this run" note is charged to whichever file hit it first, with that file's
path. Proposed fix: a typed note enum (`BlockedMount`, `MetadataOnly`, `Sd`, `Ea`,
`SaclDropped`) grouped by kind with a count and the first N paths, a run-level slot for
process events, and a hodd-owned sink. (hodd-source)

## CHN-005 - Data-path events go straight to `log` while per-file errors go through `Progress`

The direct `warn!` sites are `parent.rs:89,95,233,301`, `archiver.rs:201,358` and
`packer.rs:747`. None reaches the journal or the summary (the unrepaired-trees case is in the
bugs document). "Missing blobs in index for unchanged file" warns once per file, which can
mean millions of lines. `parent.rs` lines name a tree id or node but not the path.
`report_source_error` depends on the source attaching a `path`. **Enforce:**
`disallowed_macros` on `log::warn` in `archiver/` and `blob/`, with aggregated counts in the
summary. (repo-datapath)

## CHN-006 - Levels chosen by the wrong party

`hooks::run` logs every hook failure at `error`, including `on-failure = "warn"` and
after-hooks that status records as warnings. The caller knows the policy and should choose
the level. `supervisor.rs:567` logs a deadline/interrupt stop at `error` with `{stop:?}`. In
hodd-vss, a phase timeout is warned inside the crate and then reported again as an `Error`,
and a retried attempt is warned in hodd-vss and pushed again by hodd (`vss.rs:336`) with
different text. Cache failures use `warn!` in three text shapes plus a fourth prefix in
`layout.rs:287` (repo-storage proposes one `cache_warn(op, tpe, id, err)`). (hodd-operator,
vss-tooling, repo-storage)

## CHN-007 - Rust `Debug` output in operator text

`commands::status` prints `commit {:?} quality {:?}` (`Committed`, `Some(Partial)`), while
the JSON says kebab-case. `resolve.rs:97` formats `Blocked` reasons with `{reason:?}`.
`hodd/src/vss.rs:341` prints `BlockReason` with `{r:?}`. hodd-vss's `WriterFinding`,
`WriterSelector`, `WriterState`, `BlockReason`, `StatusReport` and `DeletionOutcome` have no
`Display`, so hodd invents `finding_text`, `selector_text`, `state_name` and `error_text`.
`ErrorKind::Writers` names no writer. **Enforce:** `Display` impls owned by the type's crate,
with a test that `Display == serde name` for every variant. (hodd-operator, hodd-source,
vss-tooling)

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

## CHN-010 - Repository damage labelled as an internal bug

`decrypt.rs:127-133` (length mismatch, `Internal` + `ask_report`), `:49-65` (zstd
corruption), `:247` (bad JSON) and `:526-529` (unknown format byte as `Unsupported`) are all
caused by storage. `Tree::serialize` and "Failed to unpack tree type optional" also use
`ask_report`, which may still name upstream's tracker. `file_archiver.rs:168,174` names the
internal type `ReadSourceOpen`. **Enforce:** an `ErrorKind` for storage damage, with
`ask_report` reserved for hodd-owned invariants. (repo-storage, repo-datapath)

## CHN-011 - Stale or foreign guidance in error text

- `cache.rs:469` says "set XDG_CACHE_HOME or HOME", which is wrong on Windows.
- `local.rs:313,350,358,405,632` carry rustic CLI advice.
- `decrypt.rs:570,624` repeat a `restic check --read-data` sentence.
- `repository.rs:191` has an unreachable "more than one repository found".

(repo-storage)

## CHN-012 - Guidance placeholders are unchecked and substituted iteratively

A `{key}` with no matching context prints literally. A context value that contains `{other}`
is rewritten by a later pass (`error.rs:369-385`). The lint that would catch format-looking
literals is allowed crate-wide. **Enforce:** single-pass substitution, plus a source-walking
test or a builder macro. (repo-storage)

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

## CHN-014 - Aborts on operator-controlled input

- `local.rs:159` `to_str().unwrap()` on the repository path, when a hook is set.
- `cache.rs:520-524` `Cache::location()` unwraps the cache dir, called unconditionally, with
  a "Does this need to panic?" TODO.
- `node.rs:249,269` `to_link` panics as public API.
- `binarysorted.rs:77,224` `expect` on pack counts read from the repository.
- `hooks.rs:76,89` index `command[0]`, safe only because another module rejects empty
  commands. **Enforce:** a `NonEmpty`/`(program, args)` type.
- `commands.rs:170` `[..8]` on an id string.

(repo-storage, hodd-operator)

## CHN-015 - `status` collapses every failure to exit 1

Missing file, unparsable file, a config error, a bad `--max-age` and "too old" all exit 1, so
a check script cannot tell "never ran" from "stale" from "typo". clap's exit 2 is
undocumented in §6.3. Proposed fix: distinct `Exit` variants. (hodd-operator)

## CHN-016 - `Cancel::fail` recognises a stop by string matching

`err.to_string().contains(STOPPED)`: any rewording silently reclassifies stops. **Enforce:**
an `ErrorKind::Stopped` checked with `is_kind`. (repo-datapath)

## CHN-017 - Fallible signatures that cannot fail, with stale docs

`Packer::new` is `allow(clippy::unnecessary_wraps)`, which makes three archiver constructors
`RusticResult` for nothing. Stale `# Errors`/`# Panics` docs: `PackerStats::apply`,
`PackSizer::add_size`, `RawPacker::new` (nonexistent parameters), and
`BasicPacker::take_data`. `Node::name` documents a panic that cannot happen. **Enforce:**
delete the `allow`. (repo-datapath, repo-storage)

## CHN-018 - `PoisonError` policy differs

`Cancel` recovers from poison. `LiveReadFailures`, the indexer locks and `raw_packer.read()`
panic on it, which cascades and buries the original panic. **Enforce:** one wrapper type, or
`disallowed-methods`. (repo-datapath)

## CHN-019 - Repository URLs with credentials may reach stderr and status

`rest::redact` covers only the sites that call it. `Probe::Other(e.to_string())` and
`warn!("REST error {e}, retrying")` format `reqwest::Error`, whose Display includes the URL.
The hunter could not verify whether the locked reqwest strips userinfo. If it does not, the
basic-auth password reaches stderr on every retry and reaches status. Proposed fix: clients
built with a default `Authorization` header and a userinfo-free `Url`. **Enforce:** a
`RepoUrl` type without userinfo, or `Redacted<Url>`. (hodd-run, hodd-operator)

## CHN-020 - Key material and passwords have derived `Debug`

`aespoly1305::Key`, `MasterKey`, `Mac`, `DecryptBackend`, `OpenStatus`, the `Indexed*Status`
types, `Repository<S>`, `FoundKey`, `Indexer` and `Credentials` (the password in clear) all
derive `Debug`, and so does hodd's `Job` (with the password). `Job` is also `Clone`, and the
JSON buffer and the worker's input are dropped without zeroing. No `{:?}` of these exists
today. `Key` also derives `Default`, which is the all-zero key, while `MasterKey::default()`
is random. **Enforce:** a `Secret<T>` newtype with redacting `Debug`, plus a test; remove
`Default` from `Key`. (repo-storage, hodd-run)

## CHN-021 - Personal data flows undocumented

The event-log message is the full status JSON. It carries paths (so user names), hook error
text and artifact paths, lands in the Application log (readable by any local user), and is
shipped to whistle. `check-config` prints full hook argv, which nothing forbids from carrying
`-Password x`. hodd-source paths go verbatim into notes, status and the event log.
`gethostname()` and argv are written into snapshots by the library default (hodd sets
`command`). Proposed fix: state a data-flow policy. (hodd-operator, hodd-source,
repo-storage, repo-datapath)

## CHN-022 - The cached `CoInitializeSecurity` failure is sticky

`com.rs:53` stores the first HRESULT in a `OnceLock`, so a transient failure fails every
later create in the process, and the error does not say it was cached. This is latent
because hodd creates once per process. (vss-tooling)
