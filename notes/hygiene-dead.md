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

## DEAD-007 - Local-backend hooks: a second hook system

`post-create-command`, `post-delete-command`, `CommandInput`, and the `aho-corasick` and
`shell-words` dependencies. A hook is shell-parsed on every write, a malformed command is
found only at first use, and a failure is only a warning while the write still succeeds.
Nothing in hodd documents or tests the hooks, and they bypass `hooks.rs`'s timeout, logging
and status. This is an intent question: strip them in the fork and have typed options refuse
the keys, or parse them once at construction and fail hard. (repo-storage, hodd-run)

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
