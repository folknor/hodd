# Hygiene: code that is no longer load-bearing

From the hygiene hunt (six scopes, one Opus hunter each), question 10. Hunt reports are work
documents: an entry may be wrong, and the fix pass verifies before acting. The raw reports
are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-channels.md`, `hygiene-policy.md`, `hygiene-host.md`, `bugs.md`.

Three hunters gave the same mechanical answer for this whole document. hodd-repo and
hodd-source export far more `pub` surface than hodd uses, so rustc's `dead_code` cannot see
any of it. Making each crate's API `pub(crate)` wherever hodd does not import it lets the
existing lint report the rest. The evidence below is the hunters' repo-wide greps.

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

## DEAD-001 - `IndexedFull` state and its blob cache

`Repository::to_indexed`, `into_indexed_with_index`, `IndexedFull`, `IndexedFullStatus`,
`BytesWeighter`, `get_blob_cached`, `get_index_entry`, the cache constants with their TODO,
the `quick_cache` dependency, and `IndexType::Full`/`GlobalIndex::new`. hodd uses only
`to_indexed_ids`. This is upstream restore support. Confirm against the M6 plan before
deleting, or keep it on purpose and say so in the README. (repo-storage)

## DEAD-002 - Index-state transitions and tree lookups

`drop_index`, `drop_data_from_index`, `into_indexed_tree`, `IndexedTreesStatus`,
`GlobalIndex::drop_data`/`into_index` (which sleeps 100 ms and then `expect`s the `Arc` is
free), `Index::drop_data`, `get_tree`, and `node_from_path` on both `Repository` and `Tree`.
hodd uses `node_from_snapshot_and_path`. Repo-datapath asks to verify against the artifacts
path before deleting. Same M6 caveat. (repo-storage, repo-datapath)

## DEAD-003 - Prefix-id lookup plumbing

`FindInBackend` (`backend.rs:489-539`), `find_starts_with_from_iter`, `FindResult`,
`FindUniqueResults`, `FindUniqueMultiple`, `find_ids`, `get_snapshots`, `update_snapshots`,
`update_from_ids`, and `fill_missing` (whose filter is always `|_| true`). The README says the
selection syntax was removed. (repo-storage)

## DEAD-004 - Streaming, key and config wrappers

`stream_files`, `stream_files_list`, `get_file`, `list`, and `DecryptReadBackend::stream_list`.
`add_key`, `add_current_key_to_repo`, `add_key_to_repo`, `delete_key`, `key()` and `key_id()`.
`KeyOptions::{username, with_created}` are never set. `apply_config` and
`commands::config::apply_config` (see the bugs document for its latent defect).
`progress_spinner` and `progress_bytes`. `ConfigOptions`'s `Deserialize` derive with
`deny_unknown_fields`, which nothing deserialises. (repo-storage, repo-datapath)

## DEAD-005 - `RusticError` fields and enums nothing sets

`docs_url`, `existing_issue_urls`, `new_issue_url`, `severity`, `status`, their `attach_*`
setters, the `overwrite_*` methods, `RusticError::from`, the `Severity`/`Status` enums
(re-exported), their `Display` branches, and `ErrorKind::{Vfs, MissingInput}`. The README
confirms these are dead by intent. (repo-storage)

## DEAD-006 - Upstream semver shims and small helpers

`Id::from_hex` (deprecated since 0.14.0), `StringList::sort` (a deprecated no-op),
`blob_matches_reader`, `as_u32`, `random_from_rng`, `RusticTime::parse_system`, and
`hash_reader` (packer use only). `RepositoryBackends` wraps one `Arc` and is left over from
the hot/cold split. `WriteBackend::create`'s default `Ok(())` is overridden by both real
backends, so a new backend that forgets silently creates nothing. `DryRunBackend::set_zstd`
and `set_extra_verify` branches decide nothing. `deserialize_null_default` carries a TODO
about RON tests that don't exist. (repo-storage, repo-datapath)

## DEAD-007 - Local-backend hooks: a second hook system

`post-create-command`, `post-delete-command`, `CommandInput`, and the `aho-corasick` and
`shell-words` dependencies. A hook is shell-parsed on every write, a malformed command is
found only at first use, and a failure is only a warning while the write still succeeds.
Nothing in hodd documents or tests the hooks, and they bypass `hooks.rs`'s timeout, logging
and status. This is an intent question: strip them in the fork and have typed options refuse
the keys, or parse them once at construction and fail hard. (repo-storage, hodd-run)

## DEAD-008 - `BackupOptions`/`ParentOptions` knobs hodd never sets

hodd builds `BackupOptions::default().no_scan(true).dry_run(..)` and nothing else.
- `as_path` is never set. Its only effects are the panics in the bugs document and
  `parse_dot`.
- `no_scan` is always true, so the size-scan thread in `walk` is dead in production. Delete
  it, or turn it on for an ETA.
- `skip_if_unchanged`, `ignore_ctime` and `ignore_inode` have had one value since they were
  added.

(repo-datapath)

## DEAD-009 - Single-use error kinds and public surface in the data path

`PackerErrorKind` has one variant for a conversion that cannot fail.
`TreeErrorKind::PathIsNotUtf8Conform` can only come from a drive letter. `PackSizer`'s and
`PackerStats`'s `pub`, `impl_blobid!`'s `#[macro_export]`, `rabin::random_poly` and
`chunker::rabin` are public with one consumer. (repo-datapath)

## DEAD-010 - hodd-source surface only tests use

`WindowsAttributes::from_generic`, `WinAttrError`, `Filetime`'s `Deserialize`, `is_empty`,
`LinkTarget::{tag, relative}`, and `dirinfo::{FILE_ATTRIBUTES, EA_SIZE}` (referenced only by
offset asserts, and a remnant of the design's plan to take the tag from enumeration data:
use them and save an `NtCreateFile` per reparse child, or delete them). Also `pub` beyond
hodd's use: `dirinfo`, `mode`, `reparse`, all of `sys`, `fntb` internals, `preset`,
`normalise`, `larger_than`, `resolve` helpers, `find_alias`, `BackupReader`. `log` is a
dependency only for `check_aliases`'s debug line. `ShadowWalk::root` resolves non-volume
roots twice. `PrefixResolver`'s "blocked by test resolver" text is production code, because
the non-Windows fake VSS uses it. `tests/restic_windows_node.rs` mostly tests hodd-repo.
(hodd-source)

## DEAD-011 - hodd switches with one value

`Job.privileges` (always the same two names) and `Job.cache_dir: Option` (always `Some`).
`cfg!(windows)` in `worker::execute` is redundant, because the non-Windows
`enable_privileges` returns no failures, and its doc contradicts the code. `pub`
`rest::install_tls_provider` and `repo::classify` are used only in their own modules.
`vss::Options` is `allow(dead_code)` off Windows, so the propagation of the deadline into VSS
create is untested; the fake could log `opts.timeout`. `RawConfig`'s public fields.
`PasswordFormat::Plain` is "tests only" but ungated in production config. `register-task.ps1`
sets `-RunLevel Highest` while its comment says it is meaningless for SYSTEM.
`/etc/hodd/hodd.toml` is a second install layout nobody uses. (hodd-run, hodd-operator)

## DEAD-012 - hodd-vss leftovers

- `fault::set_hold_after_start`/`hold_after_start` have no caller, because the contention
  test was never written (and the hold sleeps outside the budget).
- `sys/mod.rs` allows `unused_qualifications` and `clippy::pedantic`, which nothing enables.
- The `cfg_attr(not(windows), allow(dead_code))` list is maintained by hand.
- `names_table`'s `ends_with("_u32") ||` is subsumed by the second test.
- `split_volume_path` is portable but tested only inside the `cfg(windows)` module; move it
  to `path`.
- `Verdict` is rebuilt at `requester.rs:289` just to call `warned_instances`.

(vss-tooling)

## DEAD-013 - Documentation describing artefacts that do not exist

- `scripts/check.sh` is cited in `commands.rs:52` and design §6.4 as if local; it is an
  out-of-repo consumer.
- `hooks/systemstate.ps1` and a top-level `tests/` appear in the design §9 tree.
- design.md lists jiff `0.2.46` (the workspace has 1.x).
- design-vss mentions `bin/win`, and lists msdb, contention and VHDX tests that are not in
  `tests/windows.rs`.
- design-vss §2.1 says `rust-version = "1.85"` is declared, contradicting itself, §8 and
  Cargo.toml.
- `cli.rs` `snapshots --json` has no doc comment.
- design.md §7 describes a lost reply followed by a 403 as an unresolved outcome, but
  `write_new` in `rest.rs` now resolves it by reading back the matching bytes.
- `config.rs:59` still describes plain password files as "first line". Plain files are now
  read restic-style: surrounding whitespace trimmed, interior newlines kept.

Per the documentation rule, reword these rather than restate new specifics.
(hodd-operator, vss-tooling)
