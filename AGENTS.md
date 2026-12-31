# hodd

Backup tool for Windows servers to a restic-format repository (rest-server on the NAS).

## Project Structure

- `crates/hodd/` - The binary: CLI, scheduling, worker protocol, status and journal
- `crates/hodd-repo/` - Restic-format repository access: our hard fork of rustic_core plus rustic_backend's local backend. No upstream tracking. Keep upstream's licence files and record changes in the crate's README
- `crates/hodd-repo/scrypt/` - `hodd-scrypt`: the scrypt key derivation of key files, a package of its own so that the dev profile optimises it
- `crates/hodd-source/` - hodd's `ReadSource` for hodd-repo: original-path walk through a resolver, excludes, roots
- `crates/hodd-vss/` - Windows Volume Shadow Copy (VSS) requester: writer-coordinated snapshots
- `tools/vss-bindgen/` - Generates hodd-vss's VSS and COM bindings with `windows-bindgen`
- `hooks/`, `ps/` - PowerShell scripts run on the Windows hosts
- `scripts/` - Helper scripts, e.g. `fetch-interop-bins.sh`

## Commands

Use `brokkr` (not `cargo`) for check/test. Output is never capped or scoped: every diagnostic prints every time, and errors in files with unstaged changes are listed first.

- `brokkr check` - gremlins + textlint + PowerShell and workflow lint + clippy (including the Windows lint sweeps) + all tests, with the PowerShell mock tests
- `brokkr check -p <crate>` - scope to one package (e.g. `-p hodd-repo`). You generally do not want to run this; a single `brokkr check` is faster than 2-3 `-p` runs
- `brokkr check -- --test <file>` - select an integration test target. The nextest lane refuses trailing libtest arguments.
- `brokkr test -p <crate> <NAME>` - focused single-test runner. In this workspace it builds the dev profile by default (`brokkr.toml` sets `[test] debug = true`), and it always passes `--include-ignored --nocapture --test-threads=1`. `<NAME>` is a case-sensitive substring filter (matches both unit and integration tests). Streams the test's own stdout/stderr live and prints a `[test] PASS/FAIL` footer with wall time. Defaults to `--all-features`.
  - `-p, --package <PKG>` - cargo package. Required in this workspace - there is no default package.
  - `-N, --repeat <N>` - run the test N times per sweep (flaky-test hunting).
  - `-j, --jobs <N>` - parallel cargo compile jobs.
  - `--raw` - bypass output filtering, print everything cargo emits.
  - `--debug` - build and run the test in dev profile instead of release (already the default in this workspace). Use this for subprocess-lifecycle / IPC / boot-path tests where release-LTO compile time dominates wall time and the optimization level doesn't change the behavior under test. `BROKKR_TEST_BIN_DIR` points at `<target>/debug` accordingly.
- `brokkr fmt`, `brokkr run` - format, run

### Host setup

- The interop tests need release binaries of restic and rest-server in `interop-bin/` (gitignored). Fetch them with `scripts/fetch-interop-bins.sh`.
- Tests must not need programs installed on the host beyond a base system. Put a fake on `PATH` instead, as
  `crates/hodd/tests/iso.rs` does for ReaR and xorriso.
- On Linux some tests need a file capability, which an ordinary user sets from a new user namespace. They fail
  where that is refused, such as under Ubuntu's `kernel.apparmor_restrict_unprivileged_userns=1`. In a sandbox
  that cannot allow it, `HODD_TEST_NO_FILE_CAPABILITIES=1` leaves them out.
- On Linux x86_64 a test needs a block device node directly in `/dev`. It reads only the node's metadata. In a
  container without one, `HODD_TEST_NO_BLOCK_DEVICE=1` leaves the test out.
- The script checks need PowerShell 7.2, PSScriptAnalyzer and actionlint in `lint-bin/` (gitignored), pinned in `scripts/lint-versions.env`. Fetch them with `scripts/fetch-lint-tools.sh`.
- `scripts/lint.sh` runs PowerShell under `bwrap`, so that a dead network mount of the host cannot stall it. Where
  `bwrap` is missing or refused, it needs `python3`, refuses PowerShell the call that waits, and says so in a `note:` line.
- Codex's sandbox refuses user namespaces and has no block device, so the gate there is
  `HODD_TEST_NO_FILE_CAPABILITIES=1 HODD_TEST_NO_BLOCK_DEVICE=1 brokkr check`. Set neither outside such a sandbox:
  they fail where the test could have run.

## Invariants

- Repositories must stay restorable by stock restic. On Linux x86_64 the interop tests check it against the binaries in `interop-bin/`, in `brokkr check`.
- hodd runs on live servers. An upgrade must keep existing repositories, configs, scheduled tasks, `status.json`, the journal and snapshot lineage working. The worker protocol needs no compatibility, since supervisor and worker are the same build, and neither does the cache, which can be rebuilt.
- The supervisor sends the worker job only after their greetings match exactly. Brokkr
  and the Windows workflow stamp a digest of selected working-tree files into the executable.
  Without a stamp it greets with the package version.
- The `windows-msvc` lint sweeps clippy-check Windows code from Linux; they do not run it. Anything under `#[cfg(windows)]` is unproven until run on a Windows box. The GitHub workflows run only when the user starts them. Never start one, and never give one an automatic trigger.
- `windows-core` and `windows-bindgen` are pinned to the same release. Never bump one without the other.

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
