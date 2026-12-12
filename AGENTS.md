# hodd

Backup tool for Windows servers to a restic-format repository (rest-server on the NAS).

## Project Structure

- `crates/hodd/` - The binary: CLI, scheduling, worker protocol, status and journal
- `crates/hodd-repo/` - Restic-format repository access: our hard fork of rustic_core plus rustic_backend's local backend. No upstream tracking. Keep upstream's licence files and record changes in the crate's README
- `crates/hodd-source/` - hodd's `ReadSource` for hodd-repo: original-path walk through a resolver, excludes, roots
- `crates/hodd-vss/` - Windows Volume Shadow Copy (VSS) requester: writer-coordinated snapshots
- `tools/vss-bindgen/` - Generates hodd-vss's VSS and COM bindings with `windows-bindgen`
- `hooks/`, `ps/` - PowerShell scripts run on the Windows hosts
- `scripts/` - Helper scripts, e.g. `fetch-interop-bins.sh`

## Commands

Use `brokkr` (not `cargo`) for check/test. Output is never capped or scoped: every diagnostic prints every time, and errors in files with unstaged changes are listed first.

- `brokkr check` - gremlins + textlint + clippy (including the Windows lint sweeps) + all tests
- `brokkr check -p <crate>` - scope to one package (e.g. `-p hodd-repo`). You generally do not want to run this; a single `brokkr check` is faster than 2-3 `-p` runs
- `brokkr check -- --test <file>` - forward args to `cargo test` (args after the second `--` go to the test binary)
- `brokkr test -p <crate> <NAME>` - release-mode focused single-test runner. Always passes `--release --include-ignored --nocapture --test-threads=1`. `<NAME>` is a case-sensitive substring filter (matches both unit and integration tests). Streams the test's own stdout/stderr live and prints a `[test] PASS/FAIL` footer with wall time. Defaults to `--all-features`.
  - `-p, --package <PKG>` - cargo package. Required in this workspace - there is no default package.
  - `-N, --repeat <N>` - run the test N times per sweep (flaky-test hunting).
  - `-j, --jobs <N>` - parallel cargo compile jobs.
  - `--raw` - bypass output filtering, print everything cargo emits.
  - `--debug` - build and run the test in dev profile instead of release. Use this for subprocess-lifecycle / IPC / boot-path tests where release-LTO compile time dominates wall time and the optimization level doesn't change the behavior under test. `BROKKR_TEST_BIN_DIR` points at `<target>/debug` accordingly.
- `brokkr fmt`, `brokkr run` - format, run

### Host setup

- The Windows lint sweeps need `rustup target add x86_64-pc-windows-msvc`. Without it every dependency fails with `can't find crate for core`.
- The interop tests need release binaries of restic and rest-server in `interop-bin/` (gitignored). Fetch them with `scripts/fetch-interop-bins.sh`.

## Invariants

- Repositories must stay restorable by stock restic. On Linux x86_64, the interop test proves it against the binaries in `interop-bin/`.
- There are no live hosts and no deployments. We keep no other backwards compatibility: not in config keys, the worker protocol, `status.json`, the journal, cache layout or snapshot lineage. Rip and tear, move fast, break things.
- The `windows-msvc` lint sweeps clippy-check Windows code from Linux; they do not run it. Anything under `#[cfg(windows)]` is unproven until run on a Windows box.
- `windows-core` and `windows-bindgen` are pinned to the same release. Never bump one without the other.

## Workspace Conventions

- Shared dependencies are defined in root `Cargo.toml` under `[workspace.dependencies]` and referenced via `.workspace = true` in member crates
- `[workspace.package]` sets shared edition (2024) and license (MIT OR Apache-2.0)
- `[workspace.lints.clippy]` enforces strict lints (`unwrap_used`, `unwrap_in_result`, the cast lints and more, all deny) on every member except `hodd-repo`, which keeps upstream rustic's lint set in its own manifest. No `.unwrap()`; in a function returning `Result` or `Option`, not even `.expect()` - use `?`. Tests return `anyhow::Result<()>`
- Project-specific textlint rules in `brokkr.toml` route repeated patterns (drive prefixes, verbatim paths, repository layout names, run tags, temporary paths) to their owning helpers. Use the helper the message names rather than adding an exception

## Rules

### General rules

- Don't use gremlins! Em-dash, en-dash, strange quotes, whatever - they're all verboten.
- Don't remind the user of the rules. They wrote them, so they know them.
- The user can exempt you from any rule at any time.

### Bash rules

- Never read or write from `/tmp`. All data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`. Use `brokkr`.

## Document folders

The standing layout, across every project. Three live folders plus one retired,
split by durability first, subject second.

| Folder | Contents | Rule |
|---|---|---|
| `reference/` | Durable in-repo reference for anyone working on or with the code - how the thing is built and why: `architecture.md`, `technical-implementation-spec.md`, `performance.md` (the durable record of measured numbers over time), invariants, protocol contracts | Citable from source as a source of truth. What it says must be true. |
| `docs/` | Durable in-repo documentation of how the thing is used - guides, CLI reference, the consumer-facing API surface. Sometimes exposed as a hand-edited VitePress gh-pages site | Same must-be-true rule. |
| `notes/` | Transient - work items (`todo.md`), future plans, hypotheticals, bug reports, research, analysis. Things that will die | No truth guarantee. Nothing durable cites it. |
| `plans/` | Retired | Plan documents are transient: they go in `notes/`. |

`reference/` and `docs/` are both durable and both binding. The difference is
subject, not audience: `reference/` covers how the thing is built and why - what
you need in order to change it safely - while `docs/` covers how it is used. A
developer or library consumer reads both. Where a project publishes a site,
`docs/` is what gets published; the folder means the same thing either way.
`notes/` is neither durable nor binding, which is the whole point of keeping it
separate: a document that may be wrong must not sit where a document that must
be right is expected.

The dependency direction is therefore one-way. `notes/` may cite `docs/` and
`reference/`; nothing durable may cite `notes/` - not a code comment, not
`docs/`, not `reference/`. A code comment must carry its full context, because
it outlives the note.

**Root-level convention files are exempt.** `AGENTS.md`, `CLAUDE.md`,
`README.md`, `LICENSE`, `CHANGELOG.md` and their kin are found by tooling and by
convention at the repository root, and stay there. These folders govern
documents we chose where to put, not files whose location is dictated.

In `notes/`, `docs/` and `reference/` alike, avoid citing source line numbers -
they drift fast.
