# Replacing restic and rest-server with hodd's own code

**On hold. Do not work from this.** The user is reconsidering restic's model, which this plan builds on; see
`hodd-2.0.md`. What this plan lists as decided is open again. The statement below that there are no deployments is false: hodd is running on the user's
servers.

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

This is a build plan, so an entry is a piece of work and not a defect, and "resolved" means landed
with its proof. Everything else in the rules holds as written. A dependency on an ID that is no longer
in this file has landed.

## How to read an item

**Sources.** All in `notes/replace-restic/`: "restore", "check", "prune" and "server" are the
`research-*.md` reports, "contract" is `contract.md`, and a number after the name is the section. Where
the contract differs from the prune or server report, the contract wins (its section 11). A lateral is
cited as report and L number, such as "check L4". `notes/findings.md` holds the laterals themselves;
an item here only says which ones it resolves on the way.

**Fields.** Each item has:

- **Build**: what comes to exist.
- **Rules**: what it must meet, with the section that argues it. Read the section; the line here is a
  pointer, not a replacement.
- **Depends on**: items that must have landed.
- **Owns**: its footprint. Paths are under `crates/` unless they start with another top-level folder.
  `{a,b}` abbreviates several files. "SURFACE" is the lane defined below.
- **Proved by**: what must be green, beyond `brokkr check`.
- **Leaves out**: what it must not grow into.
- **Size**: one implementer, or a chain.

**Reports are not proof.** The reports read source and ran nothing. An inferred claim that an item
rests on is tested by that item first.

**Before the first item**, run `scripts/fetch-interop-bins.sh`. `interop-bin/` is absent in this
checkout (server L11), and without it the interop tests, and so the gate, are red.

## What is decided

By the user:

- Every restic command and service goes. This is step one of removing every external tool.
- The on-disk format stays restic's for now and will be replaced later, so format detail stays behind a
  boundary: policy, engine, format and storage know different things (check 13, server 8, prune 11).
- No deployments and no backwards compatibility. Stock restic stays as a test-only checker.
- Maintenance causes no downtime.

## Decisions waiting for the user

Each is listed once, with the recommendation the items are written to. None blocks a start. An answer
that differs changes only the items named.

| # | Question | Recommendation | Items |
|---|---|---|---|
| 1 | Build the admitter, a local process with the key that checks uploads before they become visible, now or later? (contract U1, prune 13) | Later. Accept the narrower promise after a compromised client that contract 2 states | 033, 042, 061 |
| 2 | Will several hosts share one repository? (prune 13, contract U1) | No. One backup client per repository, enforced by the server | 040, 042, 047 |
| 3 | Grace time for forgotten snapshots (contract U2, prune 13) | 14 days | 034, 051 |
| 4 | Grace time for retired packs, which costs disk (contract U3) | 7 days | 035, 051 |
| 5 | A server restart fails running backups (contract U4) | Accept. Restart outside the backup window | 033, 044, 046 |
| 6 | Repositories are created on the NAS, not from the Windows host (contract U5) | Accept | 032, 045, 046 |
| 7 | Age cap for a session that blocks a barrier (contract U6) | 24 hours, configurable. Raise it before a longer first backup | 033, 040 |
| 8 | Alternate data streams (restore 10.1) | Detect and warn now. Real storage comes with the new format | 012, 022, 024 |
| 9 | What restore does with an existing file (restore 10.2) | Refuse unless asked to skip or replace | 020, 024 |
| 10 | Permissions when restoring somewhere else (restore 10.3) | Recorded permissions by default, inheriting from the new parent as an option | 022, 023 |
| 11 | Should restore be able to delete extra files? (restore 10.4) | Not in the first version. Coverage is still recorded, since it also protects placeholders and helps `find` | 010, 020, 024 |
| 12 | EFS-encrypted files on restore (restore 10.5) | Fail the entry by default. Plaintext only on request | 022 |
| 13 | Should a partial snapshot stop displacing a complete one in retention? (prune 13) | Yes, in the safe direction only: a partial one never takes a bucket that has a complete one, and is otherwise kept as today. The report names the hardening but does not settle it; the rule is this plan's | 047 |
| 14 | Should the server manage snapshot lineage instead of grouping by host and paths? (prune 13) | No. With decision 2 the principal is already in the group key. The report gives no recommendation; this one is the plan's | 047 |
| 15 | How much NAS memory may maintenance use, and how many blobs are expected? (prune 13) | A fact only the user has. Nothing waits for it: 055 measures at 10 and 50 million blobs, and the answer says whether splitting is needed | 055 |
| 16 | Does hodd's prune write pack marks into index files, and what of repositories that have them? (check, open decision 1) | Never write them. Check reports them, and maintenance refuses such a repository. The marked-pack read path stays, because excluded packs need it (contract L6) | 029, 046, 051 |
| 17 | Is the second repository a replica, an independent copy, or both? (check, open decision 2) | An independent copy, which also survives a stolen master key (check 11) | 061 |
| 18 | Where on the NAS do rotation state, loss manifests and quarantine live, and who may purge? (check, open decision 3) | Rotation state and manifests in maintenance's own state directory. Quarantine is the store's trash, with a hold that only an operator releases. The report leaves it open; this follows from contract 3.1 and 6.2 | 031, 058, 059 |
| 19 | In how many days must all data be re-read, and how loudly does hodd complain if it is not? (check, open decision 4) | 90 days, the report's example. Overdue bytes are a warning in every report and a metric, not a failing exit. The second half is the plan's | 030, 031, 053 |

## Contradictions resolved here

The contract settles prune against server. These are the ones left between the reports, and the gaps.

1. **Index view.** Restore wants a location table, check a compact view with a filtered second pass, prune
   its own catalogue. There is one reader of index records and one compact view (014, after check 5.2).
   Restore walks first and asks `locate` for the ids it wants, or loads full locations when it wants most of
   the repository. Prune fills its per-occurrence arrays from the same record stream. The backup's own
   index keeps ids only.
2. **Tree walker.** Three were proposed. There is one tree reader (015), lossless and tolerant per node,
   with two drivers: an ordered path walk for `ls`, `find`, `diff`, `dump` and restore, and a wave walk that
   visits each tree once for check and prune (027). Raw editing for snapshot repair uses the same reader.
3. **Pack header decoder.** Claimed by check and prune. Built once (004), to check's rules, which return the
   list together with its faults.
4. **Index rewriter.** Claimed by check's lane H and prune's catalogue. Built once (049).
5. **Crate layout.** Restore gets `hodd-restore`; the server gets `hodd-serve`, which never depends on
   `hodd-repo`; format-free storage gets `hodd-store`; messages get `hodd-wire`. Check, repair, planning and
   validation stay in `hodd-repo`. The small storage crate of server 8 grows to hold the whole store,
   because offline maintenance and local backups run the same code (contract 9).
6. **Trash.** Prune put it in `crates/hodd/src/trash.rs`, server in the server crate, check wanted a separate
   `quarantine.rs`. The contract says the store does all removing, so trash is in `hodd-store`, and quarantine
   is a retired batch in that trash with a hold. Check's rename becomes link, sync, unlink, sync.
7. **Repair against the batch rule.** Check 8.2 quarantines old indexes and damaged packs directly.
   Contract 6.4 lets repair withdraw coverage only through a batch. Repair keeps check's evidence rules and
   manifests, and removes through condemn, barrier and retire.
8. **What counts as a verified survivor.** Check 4.2 also accepts a pack hashed now plus a stored deep pass.
   Contract 4.9 wants the copy read and hashed directly in the run. The contract wins; stored passes only
   serve rotation.
9. **Locks and index reload for readers.** Restore 7.8 and prune 5 ask for one or the other. Neither: the
   trash answers for retired objects until the grace time ends (contract 4.13).
10. **Exit codes.** Restore reuses 0, 1, 3 and 130; check wants clean, damaged, incomplete and refused.
    Restore keeps its mapping. Check adds two codes, damaged and incomplete, and refused is 1 (031).
11. **Store root layout.** The contract says trash and state sit beside the restic layout. The plan fixes it: a
    store root holds the restic layout in one subdirectory, and trash, temporaries, state document and lock
    file beside it. Stock restic opens the subdirectory.
12. **Windows and the server.** Server 9 drops Windows support, and every write then needs a session. That
    breaks the Windows end-to-end run, which backs up to rest-server on the Windows runner. So `hodd-store`
    and the request-handling half of `hodd-serve` stay portable, and `hodd-test` serves from them in tests.
    Only `hodd serve` itself, systemd and the admin socket are Linux only.
13. **Deadlines.** Server 4.1 offers straumr-time's socket feature or a poll wrapper. Neither is needed: setting
    std's socket timeout from an absolute deadline before every call adds no dependency and works on Windows.
14. **Gaps in contract 6.2.** It has no command for key changes, though server 5.4 sends them to the admin
    socket, no hold on a retired batch, and no way to clear a damaged mark. 057 and 058 add these, each
    extending the model of 003 first.

## Order, and where it differs from the reports

The reports' order is mostly kept: shared pieces and capture, then `ls`, `find`, basic diff and restore, then
check, server, prune, and the rest. Four corrections:

- **The store comes before both the server and prune, and those two then run side by side.** Prune rests on
  the store's batches and trash, not on HTTP. Offline maintenance (051) needs no server at all, and prune's own
  roll-out starts offline (prune 13).
- **Dump is early (026).** It needs only the tree and content readers (restore 8, unit G), so it need not wait
  for repair and keys.
- **Capture and the readers run in parallel.** The readers do not need new captures to work, but every
  snapshot taken before capture is fixed lacks coverage for ever, so capture is not postponed either.
- **`no-start-after` goes only after online maintenance is proved (054)**, not with sessions.

Between 045 and 051 there is no way to apply retention to a new-style repository. That is accepted: there are
no deployments, and stock prune is never allowed on one (contract 7).

## Running items side by side

**Lanes that serialise.** Two items in the same lane are never in flight together.

- **SURFACE**: `crates/hodd/src/{cli.rs,commands.rs,exit.rs,lib.rs}`. One holder at a time. Every command's
  arguments live in its own `commands/<name>.rs`, as `maintenance::Args` does today, so an item needs the lane
  only to add or remove a command, and later flags do not need it.
- **MAINTENANCE**: `crates/hodd/src/maintenance.rs`, `crates/hodd/tests/maintenance.rs`,
  `docs/maintenance.md`, `systemd/hodd-maintenance.*`, `systemd/extra-repositories.conf`. In order: 031, 045,
  051, 053.
- **CLIENT**: `crates/hodd/src/{supervisor,worker,protocol,rest,repo,config}.rs`. In order: 008 (`rest.rs` and
  `repo.rs` only), 023 and 045 (`repo.rs`, either first), 046, 054.

**Module declarations and manifests** belong to 001. It declares every new module as an empty, documented file
and adds every dependency known now, so that later items own only their own files. An item that finds one
missing adds the line and says so.

**Shared documents** follow the swarm's rule for shared files: `README.md`, `crates/hodd-repo/README.md`,
`AGENTS.md`, `Cargo.lock` and this file are edited last, and left out of the commit if the diff holds someone
else's hunks. They never hold an item back. The exception is README's exit code table, which a test ties to
`exit.rs`, so it moves with SURFACE.

**Code without a caller yet** in a private module carries an expected dead-code lint with a reason. The first
caller removes it.

**The durable half.** Nothing durable may cite `notes/`. An item that builds part of the contract writes the
surviving rules into `reference/store.md`, and one that adds to the format writes `reference/snapshot-fields.md`.
Both are new. The contract and the reports die with this file.

**Windows code** is linted from Linux and not run. An item with a Windows half lands on a green gate and says
what is unproven. 062 runs it all; it needs a push, which is the user's.

**What opens when.** Items in a row have disjoint footprints apart from the lanes above.

| When this has landed | These can start |
|---|---|
| nothing | 001, 002, 003, 004, 005, 006 |
| 001 | 007, 009, 030, 037, 039, 040, 041, 047, and 038 with 002 |
| 007 | 008, and 032 with 003 |
| 009 | 011, 012 |
| 008 | 014, 015, and 010 with 009 |
| 032 | 033 |
| 033 | 034, and 042 with 037, 039, 040 |
| 014, 015 | 016, 027, and 028 with 004 |
| 010, 015 | 017, and 013 with 011 and 012 |
| 016, 017 | 018, 019 and 026 one after another; 020; 056 |
| 027, 028 | 029, 048, 049, then 050 |
| 020 | 021, 022, then 023, then 024 and 025 |
| 034 | 035, then 036, then 043 with 037, then 044 with 038, 041 and 042 |
| 029, 030 | 031, then 045 |
| 045 | 046 with 025 and 044; 051 with 036, 043, 047 and 050. They share no files. Then 052, 053, 054 |

The table shows the main openings; an item's own "Depends on" is what counts. At the widest, four groups run
independently: capture and restore, readers and check, the store, and the server's HTTP side. Several
dependency chains are thirteen items long, through the store (032 to 036, 043), through restore (014, 016, 020, 022,
023, 025, 046) and through check (027, 029, 031, 045), so no single lane is the bottleneck. When a choice has to be
made, prefer 007 and 008 first, then the store, whose items are the largest.

## Entries elsewhere this plan overtakes

Those files are left alone. Whoever lands the item updates them.

| Entry | What happens |
|---|---|
| `todo.md` M4, lock files in hodd-repo | Replaced by sessions (046). Never build it |
| `todo.md` M6 and "Undecided: how much of restic's CLI" | Decided: all of it. Also wrong that rustic's restore is a starting point (restore 6) |
| `todo.md` "Check backup freshness on the NAS" with `restic cat` and `ls` | 041, 044 and 052 answer it from the server |
| `todo.md` open questions on streams, the maintenance window and `hodd init` | Decision 8; no window after 053; decision 6 |
| `todo.md` "Compatibility once deployed" | The wire messages, server config and state document join its list of versioned formats |
| DEF-004, temporaries of killed writers | 032 sweeps them, since the store owns its directory |
| DEF-042, `no-start-after` and the prune window | Closed by 053 and 054 |
| DEF-061, `last_success` can name a pruned snapshot | Narrowed by the run query (046) |
| DEF-230, a snapshot read failure does not name the file | 008 |
| DES-001 and DES-003, storage layers and the write contract | Partly overtaken by 007, 008 and 045. Re-read before working them |
| DES-006, error codes as control flow | 008 |
| DES-013, remove the marked-pack read path | Refused as written; see decision 16 |
| DES-017, ancestors invented by the tree iterator | 013 |
| DES-018, index shape picked at runtime | 014 gives the readers their own type; the backup index half remains |
| DES-036, Windows node encoding in the wrong crate | 009 |
| DES-055, separate existence probe | 046 rewrites the client side; re-read afterwards |
| DES-063, `hodd snapshots` outside hodd's job | Premise gone: listing is hodd's job now |
| DES-066, task start time against `no-start-after` | Gone with 054 |
| VER-005, VER-006, VER-011 | Partly covered by 005, 013, 022 and 062 |
| VER-078, "missing repository" on the two backends | 045 and 046 change both sides |

BUG-058, durability of local writes on Windows, is **not** resolved. The store's guarantees are stated for Linux.

## OWN-001 - Create the new crates and declare every new module

**Build.** Empty, documented libraries `hodd-store`, `hodd-wire`, `hodd-serve` and `hodd-restore`, with the
module files the items below own. In `hodd-repo`: `content`, `walk`, `graph`, `check`, `repair`, `maintenance`,
`copy`, `index/{view,records,rewrite}` and `node_attrs`. In `hodd`: `scrub`, `retention`, `session`, `admin`.
Dependencies wired in the manifests, `ureq-proto` with its `server` feature among them.

**Rules.**
- `hodd-serve` does not depend on `hodd-repo`, directly or through another crate (server 8). A test on the
  dependency graph or a lint holds that.
- `hodd-repo` depends on `hodd-store`; `hodd-restore` on `hodd-repo` and `hodd-source`; `hodd-store` and
  `hodd-wire` on no hodd crate.
- The shipped Windows lint sweep lists the crates the Windows binary links.
- `hodd-repo`'s README records changes to forked code; new modules document themselves. Say so there.

**Depends on.** Nothing.

**Owns.** The four new crates' manifests and `lib.rs`; the empty module files; `Cargo.toml`, `brokkr.toml`,
`AGENTS.md`; `hodd/Cargo.toml`, `hodd/src/lib.rs`; `hodd-repo/Cargo.toml`, `hodd-repo/src/{lib,index}.rs`.

**Proved by.** `brokkr check`, both Windows sweeps included.

**Leaves out.** Any behaviour, any command, any type a later item should design.

**Size.** One implementer, mechanical.

## OWN-002 - Prove that stock restic completes a TLS handshake with straumr-tls

**Build.** An integration test: a listener that serves `Connection::server` with the existing test certificate and
one fixed HTTP answer, and the pinned restic run against it with the test CA. restic must report what the HTTP
answer says, not a TLS error.

**Rules.**
- This is the one external assumption of the whole transport plan (server 4.2, 11). If it fails, 038 to 044
  stop, and the result goes to the user before anything is designed around it.
- Cover an RSA and an ECDSA identity, a client that trusts no such CA, and a second connection. restic's
  handshake limit is 10 seconds.
- ALPN offers only `http/1.1`. A peer without ALPN counts as HTTP/1.1 (server 4.1).

**Depends on.** Nothing.

**Owns.** `hodd/tests/restic_tls.rs` (new), an ECDSA fixture beside `hodd/tests/fixtures/rest-tls/`.

**Proved by.** The test itself, with the pinned restic from `interop-bin/`.

**Leaves out.** A real HTTP loop, deadlines, any production code.

**Size.** One implementer.

## OWN-003 - Model the contract before writing the store

**Build.** `tools/hodd-model`: a small in-memory model of contract sections 4 and 5, and an explorer that runs
interleavings of two backups, maintenance, a server restart, power loss at any step and a rollback of the whole
store. It checks guarantees G1 to G8 after every step.

**Rules.**
- A file is modelled as visible, durable, covered and reusable separately (contract 9). A copy is also claimed or
  readable (prune 12.1).
- Expected results never come from the planner or the store.
- Cover prune 12.1's scenario list, with outcomes changed to the contract's, and every row of contract 5.1, 5.2,
  5.3 and 4.10.
- A counterexample changes the contract, not the model. Stop and report it: 032 to 036 are built from this.
- Give it an interface through which 032 to 036 can replay the same traces against the real store.

**Depends on.** Nothing.

**Owns.** `tools/hodd-model/`.

**Proved by.** Its own tests; deliberate breaks of single rules, such as skipping the second permit check or taking
the inventory before the barrier, must each be caught.

**Leaves out.** Files, sockets, time beyond a counter, and any format detail.

**Size.** A chain: file model and explorer, the protocol, then scenarios and deliberate breaks.

## OWN-004 - Read pack headers, returning the list together with its faults

**Build.** A pure parser beside the existing encoder. Given a file size, tail bytes and key, it returns the
authenticated blob list and any faults: bad framing, not authentic, malformed, size mismatch, unsupported.

**Rules.**
- All of check 7: 105-byte minimum, length bounds before allocation, checked subtraction, `u64` offsets, stored
  lengths plus header plus 4 equal the file size, no `MaxHeaderEntries` rejection of short entries.
- Whether the list is good enough to accept the pack is a separate answer from the list. Salvage needs it from a
  faulty pack.
- No IO. "Unreadable" is the caller's word.

**Depends on.** Nothing.

**Owns.** `hodd-repo/src/repofile/packfile.rs`.

**Proved by.** Round trips with the encoder, the stock pack fixtures in `hodd-repo/tests/fixtures/restic-v2/`,
sizes around 587 to 590 bytes (check 3.4), and a mutation test showing no panic and memory bounded by file size.

**Leaves out.** Reading files, verifying blobs, deciding what a fault means.

**Size.** One implementer.

## OWN-005 - Build damaged repositories and record what stock restic says about them

**Build.** In the test fixture crate: a `Restic` variant that returns status and output instead of failing, a
writer that seals authentic but wrong or unusual files, and one function per row of check 14's damage matrix. A
test runs the pinned restic over every row and checks the two restic columns.

**Rules.**
- The fixture must not use hodd's decoder to decide what it damaged (check 14), and may not depend on
  `hodd-repo`, which already depends on it.
- Each mutation asserts first that the clean copy passes and that the bytes changed (check 3.4).
- Judge by exit status, not `num_errors`. A panic is a checker failure, not a verdict.
- The restic columns are predictions from source. Where the binary disagrees, the test records what it does.

**Depends on.** Nothing.

**Owns.** `hodd-test-fixture/` whole, with `src/damage.rs` and `tests/restic_verdicts.rs` new.

**Proved by.** The verdict test. For row 18, also a stock restore showing the wrong content.

**Leaves out.** The hodd columns, which 029 and 031 fill.

**Size.** One implementer; a chain if the writer turns out large.

## OWN-006 - One pattern language that is right on Linux and Windows

**Build.** Pattern matching with explicit platform rules, usable for backup excludes and for restore's and `find`'s
includes and excludes, with pruning of subtrees that cannot match.

**Rules.**
- Today `match_key` folds ASCII case and turns every backslash into a slash, though a backslash is a legal
  Linux name byte (restore 4.1). The rules follow the snapshot's platform, not the host's.
- A pattern set can be validated without opening a repository, and can say which includes matched nothing.
- Windows exclude behaviour does not change.

**Depends on.** Nothing.

**Owns.** `hodd-source/src/excludes.rs`.

**Proved by.** Unit tests for both rule sets, including names with backslashes and names that differ only in case.

**Leaves out.** Commands, and any change to the exclude presets.

**Size.** One implementer.

## OWN-007 - Move durable file handling and strict listing into hodd-store

**Build.** `hodd-store` takes over `durable.rs`, the object type table, object names and shards, and the strict
listing, with its own error type. New: a durable removal, a move that links, syncs, unlinks and syncs again, and a
listing that returns files together with anomalies.

**Rules.**
- A missing type directory is its own answer, not an empty list. Right for a new repository, dangerous for repair
  and prune (check L5, prune 7).
- Wrong or uppercase shards, oversized files, odd names and leftover temporaries come back as findings for check;
  the strict form still refuses (check L6).
- Removal of an absent file succeeds; removals sync their directory (check L4, prune L4). At no moment is a moved
  file without a name (contract, K11).
- Callers move to the new paths. No re-export stays behind.

**Depends on.** 001.

**Owns.** `hodd-store/src/{durable,object,list}.rs`; `hodd-repo/src/{durable,backend}.rs`,
`hodd-repo/src/backend/{layout,cache}.rs`, `hodd-repo/src/backends/local.rs`; the import lines of
`hodd/src/{journal,lock,password,status}.rs`; the path exceptions in `brokkr.toml`.

**Proved by.** The moved tests, the existing sync-trace tests extended to removal and moving, and both Windows
sweeps.

**Leaves out.** Locks, state, catalogue and sessions. Cache cleanup stays in `hodd-repo`.

**Size.** One implementer.

## OWN-008 - Give every read a typed outcome

**Build.** Reads in `hodd-repo` answer one of: verified (and what was verified), absent, wrong (which check and
which claim), unavailable (cause), refused (unsupported or over a limit). A read can name one exact copy without
falling back, and can report every attempt.

**Rules.**
- "Could not read" must never become "is damaged" (check 1, 15). This is the ground under check, repair and
  prune.
- Range, authentication, decoding and identity failures stay distinct. A range past the end of a file says so and
  is not a backend fault (check L7).
- `read_first` falls back silently, so no survivor check may use it (check 4.2). Give check a read that credits
  only the location actually read, and one that bypasses the cache (prune 11).
- A corrupt download of an uncached blob is fetched again before it counts (restore L11).
- An intact range of a damaged tree pack stays readable (restore 3, hindrances).
- A failed read names the file.

**Depends on.** 001, 007.

**Owns.** `hodd-repo/src/{error,backend}.rs`, `hodd-repo/src/backend/{decrypt,cache,scripted}.rs`,
`hodd-repo/src/backends/local.rs`, `hodd-repo/src/repofile/{keyfile,snapshotfile}.rs`; `hodd/src/{rest,repo}.rs`.

**Proved by.** Scripted faults: once, lasting, permission denied, short, vanished, corrupt with and without a
second copy. A lasting fault is never "wrong", and no backup behaviour changes.

**Leaves out.** Moving `rest.rs` into another crate, and any new command.

**Size.** One implementer; a chain if the error type reaches further than these files.

## OWN-009 - Move the Windows attribute codec into hodd-repo and record what is unknown

**Build.** One typed encoder and decoder for a node's platform metadata, used by capture and restore. Each family
is present, absent or unknown. The walker's stat type and the node builder carry every field that 011 and 012
will fill, and the note kinds they need.

**Rules.**
- "Not captured" is explicit. Today an uncaptured attribute looks absent, and that is where most destructive
  restore failures start (restore 1.3, 2.2, 7.6).
- New keys are unknown generic attributes; stock restic warns once and continues (restore 2.2).
- Raw extended attribute names and flags have a lossless form beside restic's lossy one (restore L15). Link kind,
  substitute target, relative flag and the 128-bit file id have fields.
- atime is still written. Leaving it out gives restic a zero time (restore 2.2.9).
- Decoding never fails the node: an attribute that does not decode is unknown, with its raw bytes kept.

**Depends on.** 001.

**Owns.** `hodd-repo/src/node_attrs.rs`, `hodd-repo/src/backend/node.rs`, `hodd-repo/tests/restic_windows_node.rs`;
`hodd-source/src/{winattrs,source,lib}.rs`, `hodd-source/src/sys/{mod,unix,windows}.rs`; `.gitattributes`;
`reference/snapshot-fields.md` (new).

**Proved by.** Byte-identical output for today's nodes, round trips for the new keys, and a stock restic restore and
rewrite of a snapshot that carries them.

**Leaves out.** Capturing anything new.

**Size.** One implementer.

## OWN-010 - Record what a snapshot does not contain

**Build.** Omissions travel through the archive pipeline as events. A directory gets a positive marker when its
immediate membership is complete, and the snapshot gets a field for the root. Each entry says whether its content
was captured, and why not. The snapshot records its source platform and naming rules.

**Rules.**
- Absence of a marker means unknown. The marker is bound to the subtree id it certifies, and the root's to the root
  tree id, because restic's rewrite keeps attributes and replaces subtrees (restore 2.2.1).
- Exclusions, marker files, size limits, cloud entries, blocked mounts and access failures all count, not only
  source errors (restore 2.1).
- The directory marker is set in `TreeArchiver::add` at `EndTree`, the root's in `finalize`.
  `archiver.rs::walk` drops scan errors before that point today.
- Directories are marked real or synthesised.

**Depends on.** 008, 009.

**Owns.** `hodd-source/src/source.rs`, `hodd-source/tests/walk.rs`; `hodd-repo/src/{archiver,backend,bench,verify}.rs`,
`hodd-repo/src/archiver/`, `hodd-repo/src/verify/fixture.rs`, `hodd-repo/src/repofile/snapshotfile.rs`;
`reference/snapshot-fields.md`.

**Proved by.** One test per kind of omission; an unchanged second backup still reuses its trees; a stock restic
`rewrite --exclude` of a marked snapshot leaves no valid marker; `brokkr run verify`.

**Leaves out.** Any reader of the markers.

**Size.** A chain: events through the pipeline, then markers and the snapshot field.

## OWN-011 - Capture extended attributes, ACLs, capabilities and names on Linux

**Build.** Linux capture fills the existing extended attribute field, which covers POSIX ACLs and capabilities, and
user and group names.

**Rules.**
- A family that could not be read is unknown, not empty. Stock restic treats an empty list as the wanted state and
  strips ACLs and capabilities from live files (restore L6).
- Links are read without following them. A namespace the account may not read gives one note per run, not one per
  file.
- Names are recorded beside the numeric ids and never replace them (restore 2.2.2).
- README says Linux backups do not record these. That line changes here.

**Depends on.** 009.

**Owns.** `hodd-source/src/sys/unix.rs`, `hodd-source/tests/xattrs.rs` (new).

**Proved by.** A walk over files with user attributes, an ACL and, where privileged, a capability; a stock restore
compared by attribute; a filesystem without support.

**Leaves out.** Inode flags, and restoring any of it.

**Size.** One implementer.

## OWN-012 - Capture Windows links and extended attributes exactly, and warn about streams

**Build.** Windows capture records link kind, the substitute target and the relative flag; security descriptors and
extended attributes of links; raw extended attribute names and flags; and it detects alternate data streams and
raises a run note.

**Rules.**
- The substitute name is the target. The print name is display text (restore L2). Volume and UNC targets must not
  read as relative paths, and the test that pins the volume form changes (restore L1).
- Streams are detected and reported, never stored as `name:stream` files or as blob ids in attributes: stock prune
  would delete those blobs (restore 2.2.6, L5). Decision 8.
- A SACL lost to access denied gives the same note as one lost to a missing privilege (restore L26).
- Provider bits are treated alike for all entry kinds (restore 2).

**Depends on.** 009.

**Owns.** `hodd-source/src/{reparse,fntb,dirinfo,le_cursor}.rs`, `hodd-source/src/sys/windows.rs`,
`hodd-source/tests/walk_windows.rs`, `hodd-source/tests/fixtures/reparse_*`.

**Proved by.** Parser tests on Linux over real buffer layouts and both Windows sweeps. The walk itself is unproven
until 062.

**Leaves out.** Storing streams, EFS raw backup, short names and object ids.

**Size.** One implementer.

## OWN-013 - Record real metadata for ancestors and volume roots

**Build.** The source emits the directories above a root, and the volume root itself, with their real metadata. The
tree iterator only opens and closes directories.

**Rules.**
- Today `C` and `Data` above `C:\Data\Shares` get mode 0755, the backup user's ids and no times, unmarked. A stock
  restore in place resets the live ones to that (restore 2.1, L3).
- Real metadata does not claim real coverage: an ancestor's membership is never marked complete.
- For a crossed mount, the target volume root's own metadata is recorded (restore 2.1).
- What cannot be read is synthesised and marked so.

**Depends on.** 010, 011, 012.

**Owns.** `hodd-source/src/source.rs`, `hodd-source/tests/walk.rs`; `hodd-repo/src/archiver/tree.rs`,
`hodd-repo/src/archiver.rs`; `reference/snapshot-fields.md`.

**Proved by.** Walk tests with nested and several roots, VSS-shaped resolver tests, and a stock restore whose
ancestors keep mode, owner and times.

**Leaves out.** Changing how roots are configured or validated.

**Size.** One implementer.

## OWN-014 - Build the shared index view

**Build.** Two pieces for every reader except backup. A stream over a frozen list of index files that yields each
record with its source file, active, marked or rejected. And a compact view on top: a pack table with a digest of
each blob list, data ids with plaintext lengths, tree entries with all locations, and a flag saying whether every
index was read. `locate` streams every record that matches a set of blobs or packs.

**Rules.**
- Building takes two passes: a blob is admitted only from a consistent record whose pack is present at the right
  size (check 5.2).
- An unreadable index file does not stop the load; it makes absent blobs unknown (check 5.2.4, restore L10).
- Digest: type, id, offset and both lengths, versioned (check 15.4). Conflicting lengths for one blob are reported,
  never resolved by taking the first (restore 3, check 4.4).
- Pack size is computed, never taken from the stored override (check 13). Counters are wide (prune L8). A zero
  uncompressed length reads as uncompressed (check L13).
- A caller that wants most of the repository loads full locations instead of the compact view, not beside it.
- This is a separate type from the backup index, so nothing asks that one for data locations.

**Depends on.** 001, 008.

**Owns.** `hodd-repo/src/index/{view,records}.rs`, `hodd-repo/src/repofile/indexfile.rs`.

**Proved by.** Comparison with `verify/storage.rs::read_index` over generated repositories; split, duplicate,
conflicting and unreadable index files; a listing that changes between the passes.

**Leaves out.** Changing the backup's index. Spilling to disk.

**Size.** One implementer.

## OWN-015 - Read trees tolerantly, name paths, walk in order and select snapshots

**Build.** The one tree reader: raw names, unknown fields and node types kept, faults per node, and lossless
editing of a node list. A path type of raw components parsed the same on every host. An ordered walk with pruning,
errors per subtree, cancellation, bounded prefetch and a two-sided form. A snapshot selector.

**Rules.**
- One bad entry never loses its tree: an unknown node type, an undecodable name on Windows or a missing field is a
  finding on that node (restore L7, L8, check L2, restore 7.1).
- Reject empty names, `.`, `..`, slash and NUL; require strictly increasing byte order and a subtree id for
  directories (restore 4.17, check 4.4). Windows name rules belong to the destination.
- Untouched nodes stay byte-identical, and an unchanged tree keeps its id (check 8.4).
- `C:\Users\x`, `C:/Users/x` and `/C/Users/x` name the same subtree on every host. `SNAPSHOT:PATH` splits at the
  first colon (restore 4.1, 6).
- An ambiguous prefix is an error, and so is `latest` when an unreadable snapshot could hide a newer one, unless
  accepted (restore 4.1). Snapshots are compared by id, never by time (prune L1).
- Very large trees and content lists count against a memory budget (restore 3).

**Depends on.** 001, 008.

**Owns.** `hodd-repo/src/walk/{tree,path,ordered,select}.rs`.

**Proved by.** Hostile trees from restore 9, `"nodes":null`, trees written by stock restic, and byte identity over an
edit that changes nothing.

**Leaves out.** The wave walk of 027, and replacing the backup's own `Tree`.

**Size.** One implementer; a chain if the two-sided walk is argued into its own link.

## OWN-016 - Read file content by blob id, in bulk and in order

**Build.** Two readers over the index view. A push reader takes a request and delivers verified blobs in the engine's
order. An ordered reader gives one file front to back with bounded lookahead.

**Rules.**
- The contract in restore 3: one outcome per requested id, checked offsets that sum to the file size, repository
  failures separate from sink failures, bounded queues, cancellation in the middle of a blob.
- Order packs by first use, merge ranges, split at 32 MiB and at gaps over 1 MiB, buffer a range before
  delivering, try other copies of a failed blob, isolate errors per file (restore 4.6).
- Account in bytes across all workers, with an own ceiling before a declared length is trusted (restore 3).

**Depends on.** 008, 014.

**Owns.** `hodd-repo/src/content/`.

**Proved by.** Restic's stream-pack cases named in restore 9, scripted faults, one blob needed in very many places, and
a memory bound that holds under a slow sink.

**Leaves out.** Writing files, and retry after an index change: the trash covers that (contract 4.13).

**Size.** One implementer.

## OWN-017 - Add hodd ls, and the frame every reading command uses

**Build.** `hodd ls`: a snapshot or path, recursive on request, long form and JSON. With it, what the next commands
share: opening from a hodd config, or from a repository location and password file on a recovery machine that has no
config, plus quoting for terminals and JSON.

**Rules.**
- A missing path fails. Restic exits 0 (restore 5).
- Show escaped raw names, link kind, and what was not captured.
- An unreadable subtree is reported, the listing goes on, and the exit is not 0.
- Read-only commands run beside backups and leave the cache off, as `snapshots` does.

**Depends on.** 010, 015.

**Owns.** SURFACE; `hodd/src/commands/{ls,repository,quote}.rs`, `hodd/tests/read_commands.rs` (new); README.

**Proved by.** The same listing as `restic ls` on an interop repository, and each path form for a Windows snapshot
listed on Linux.

**Leaves out.** ncdu output, blob and pack listings.

**Size.** One implementer.

## OWN-018 - Add hodd find

**Build.** Patterns over many snapshots, with host, path, tag and time filters, grouped into presence intervals.

**Rules.**
- A, A, absent, A stays visible as such, or "when did it vanish" has no answer. Absent, not captured, outside the
  roots and unreadable are different answers (restore 5).
- Reject impossible time ranges. Any unreadable tree gives a nonzero exit.
- Cache by tree id and pattern state, with a bound.

**Depends on.** 006, 010, 017.

**Owns.** SURFACE; `hodd/src/commands/find.rs`, `hodd/tests/find.rs` (new); README.

**Proved by.** A sequence of snapshots with a file that appears, changes, goes and returns; one with an excluded
directory.

**Leaves out.** Searching for blobs and packs.

**Size.** One implementer.

## OWN-019 - Add hodd diff for structure and metadata

**Build.** Compare two snapshots or subpaths: added, removed, type, content and named metadata changes. Equal
subtrees are skipped.

**Rules.**
- Compare decoded metadata by family, not raw JSON as `Node::cmp` does (restore 5). Unknown on one side is not a
  change.
- Flag content that changed while everything else stayed the same.
- Every nested error reaches the exit status. Restic loses several (restore 5).

**Depends on.** 009, 017.

**Owns.** SURFACE; `hodd/src/commands/diff.rs`, `hodd/tests/diff.rs` (new); README.

**Proved by.** Comparison with `restic diff` where the two agree, with the intended differences written out.

**Leaves out.** Byte statistics and comparing with live files, which are 060.

**Size.** One implementer.

## OWN-020 - Build the restore engine against an abstract destination

**Build.** `hodd-restore`: the destination trait, selection, preflight walk, execution walk, directory
finalisation, hard link table, report, verifier, and an in-memory destination to test them with. It restores into a
new or empty target.

**Rules.**
- Two walks, with a dry run that touches nothing (restore 4.3). Preflight finds conflicts and builds the link table;
  execution checks every entry again.
- Files are published from a private staging directory by rename (restore 4.4). The trait works relative to
  handles, with no path calls (restore 4.17).
- Link only if ids are non-zero, the recorded count is above 1, and content and all shared metadata agree. Unknown
  on both sides is not agreement (restore 4.9).
- Errors stay with their file. A full disk or lost repository stops the run (restore 4.15).
- Metadata that was recorded and not applied is a failure unless opted out.
- An include that matches nothing is an error. Zero runs become holes for sources that were sparse (restore 4.10).
- Staging is cleaned only when it is proved to be hodd's by owner, marker and held lock (restore 4.13).

**Depends on.** 006, 009, 010, 015, 016.

**Owns.** `hodd-restore/src/` except `dest/unix.rs`, `dest/windows.rs` and `existing.rs`.

**Proved by.** Restore 9's fault, race, hostile-tree and hard-link lists against the in-memory destination, with an
interruption at each step.

**Leaves out.** Real filesystems, existing files, deletion of extras (decision 11), in-place rewrites.

**Size.** A chain: trait, types and preflight; execution with staging and links; verifier and report.

## OWN-021 - Restore onto Linux

**Build.** The Unix destination: handle-relative creation, metadata, special files, and read-back.

**Rules.**
- `openat` without following links, one component at a time, with the target root pinned and mount crossings checked
  separately (restore 4.17).
- Order in staging: owner, attributes and ACLs, mode, capabilities, times. Without ownership, no setuid, setgid or
  capabilities (restore 4.8).
- Numeric ids by default; by name only when asked and recorded, never falling back to 0.
- Never change the mode of a symlink's target. Fifos need no root; sockets are reported and skipped.
- Judge by the rights actually held, not by the user id.

**Depends on.** 020.

**Owns.** `hodd-restore/src/dest/unix.rs`, `hodd-restore/tests/unix.rs` (new).

**Proved by.** Restore of a hodd backup and of a stock restic backup, compared with the source in every recorded
field; a parent swapped for a link between the walks; a default ACL on the target's parent.

**Leaves out.** Inode flags.

**Size.** One implementer.

## OWN-022 - Restore onto Windows

**Build.** The Windows destination: creation relative to a root handle, security descriptors, attributes, extended
attributes, links, junctions, compression, sparse files and times, all read back.

**Rules.**
- The contract for security is the resulting meaning, checked by reading back. Try `NtSetSecurityObject` first; do
  not assume it is verbatim. Never touch children outside the selection (restore 4.7).
- Recorded permissions by default. The inheriting option publishes restricted and widens afterwards, so a failure is
  too strict and never too open. Decision 10.
- EFS files fail by default; compression and encryption conflicts are settled before data is written. Decision 12.
- Junctions come back as junctions. Volume mounts become a reported directory (restore 4.9).
- Reject names Windows cannot store, and notice when two snapshot names mean one object (restore 4.17).
- Directories take storage policy before their children, security and times after.
- Privileges are enabled first, and a missing one is reported before anything is written (restore 4.16).

**Depends on.** 012, 020.

**Owns.** `hodd-restore/src/dest/windows.rs`, `hodd-restore/tests/windows.rs` (new).

**Proved by.** Both sweeps and platform-free unit tests here. The matrix in restore 9, "what source reading cannot
settle", runs in 062.

**Leaves out.** Stream content, EFS raw restore, FAT and SMB beyond a clear refusal or report.

**Size.** A chain: creation, links and names; security; the rest of the metadata.

## OWN-023 - Add hodd restore

**Build.** `hodd restore` on both platforms: snapshot, subpath, includes and excludes, target, dry run, verify,
permission mode, JSON report.

**Rules.**
- A target is required. Restoring to original locations is an explicit mode and never follows from the target being
  a root (restore 4.2).
- Exit 0 complete, 3 with entry failures, 1 not run or stopped, 130 interrupted; the table's text is extended
  (restore 4.15).
- The report counts per kind and names failed paths, unfinished directories and partial link groups.
- Documents that say stock restic does the restoring change here: README, `hodd/src/lib.rs`, `hodd-repo`'s README
  and the `Repository::get_tree` comment, and the passed-over key warning in `repo.rs` (restore L13).

**Depends on.** 017, 021, 022.

**Owns.** SURFACE; `hodd/src/commands/restore.rs`, `hodd/tests/restore.rs` (new); the doc comment in
`hodd-repo/src/repository.rs`; the warning text in `hodd/src/repo.rs`; README, `hodd-repo/README.md`.

**Proved by.** Backup with hodd, restore with hodd and with stock restic, compare both; stock backup, hodd restore;
a file whose content is wrong under check row 18 is refused.

**Leaves out.** Overwriting (024), deletion.

**Size.** One implementer.

## OWN-024 - Restore over existing files

**Build.** The skip and replace modes, and reruns as the way to resume.

**Rules.**
- Refuse by default when preflight sees a selected entry that exists and is not a directory. Decision 9.
- Replace hashes existing content and compares metadata; size and time are never trusted (restore 4.11, 4.13).
- A metadata-only change is made in place only when the link count is known to be 1 (restore 4.5).
- Type changes are conflicts. Never write through a destination link. Never apply synthesised metadata to an existing
  directory. Never replace a file from a node whose content was not captured.
- Streams that would be destroyed, or that cannot be listed, are a conflict unless the user chose to lose them.
- Existing attributes are removed only when the snapshot says captured and absent (restore 4.7).

**Depends on.** 023.

**Owns.** `hodd-restore/src/existing.rs` and its call sites in the engine; both `hodd-restore/src/dest/` files;
`hodd/src/commands/restore.rs`, `hodd/tests/restore.rs`; README.

**Proved by.** Restic's overwrite cases named in restore 9; files already linked outside the selection; interruption
and rerun; a placeholder over a live file.

**Leaves out.** Deleting extras, trusting timestamps, if-newer, in-place rewriting of very large files.

**Size.** One implementer.

## OWN-025 - Use hodd restore in the Windows scripts and the pilot guide

**Build.** The smoke test, the SQL run, the end-to-end run and the pilot guide restore with `hodd restore`.

**Rules.**
- Operator scripts and guides need no restic: `-ResticExe` leaves `ps/server-smoke.ps1`, and its password
  parameter loses the name.
- The Windows end-to-end run keeps one stock restic check, one stock restore and the node comparison, as tests
  (restore L13).
- `ps/smoke-compare.ps1` requires a junction to come back as a junction from hodd's restore, and still accepts
  restic's form where restic restored.

**Depends on.** 023.

**Owns.** `ps/{server-smoke,smoke-compare}.ps1`, `scripts/{test-smoke-password,windows-e2e,windows-sql}.ps1`,
`docs/windows-pilot.md`; README.

**Proved by.** The script tests that run on Linux and a read-through against `hodd restore --help`. Real runs are 062.

**Leaves out.** The server the scripts talk to, which changes in 046.

**Size.** One implementer.

## OWN-026 - Add hodd dump

**Build.** One file to stdout or a file; a directory as tar.

**Rules.**
- File output goes through a temporary and a rename. The tar trailer is written only when every producer succeeded
  (restore 5).
- Content length must match the entry size. Links in a tar name only entries that were emitted. PAX for long names
  and attributes, with a stated policy for names that are not Unicode.
- Correct mode bits and device numbers; rustic gets both wrong (restore L22).
- Diagnostics never go to stdout. Refuse binary output to a terminal.

**Depends on.** 015, 016, 017.

**Owns.** SURFACE; `hodd/src/commands/dump.rs`, `hodd/tests/dump.rs` (new); README.

**Proved by.** Byte comparison with `restic dump`, extraction by the system's tar, and a corrupt blob in the middle.

**Leaves out.** Zip. The document says tar carries no Windows ACLs.

**Size.** One implementer.

## OWN-027 - Walk everything reachable, once per tree

**Build.** The wave walk that check and prune share: from a set of roots, visit each distinct tree once, and yield
references, sizes and faults. A second, separate query names the files and snapshots a lost blob affects.

**Rules.**
- Sort the frontier by pack and offset, merge neighbouring ranges, mark trees when queued, keep one parent number per
  tree for an example path (check 5.3).
- Iterative and bounded in memory; a hostile client can upload very deep or very large trees (prune 8).
- Below an unreadable tree the answer is unknown, never "nothing".
- Every copy of a tree can be read on request, since a bad copy hides behind a good one (check 3.1).
- Roots are given by the caller, so trashed snapshots can be roots.
- Type and id together identify a blob (prune 7, invariant 7).

**Depends on.** 014, 015.

**Owns.** `hodd-repo/src/graph/`.

**Proved by.** Agreement with a naive walk over generated repositories, shared and deep trees, and directories with a
missing or null subtree.

**Leaves out.** Judging what the faults mean.

**Size.** One implementer.

## OWN-028 - Verify packs, and salvage what can be saved from bad ones

**Build.** Two depths of pack check: the stored bytes against the name, with no password, and a deep read of header and
every blob. A lenient reader that accepts any candidate range whose plaintext matches its id.

**Rules.**
- Stream the body once. The header seen in the stream must equal the one read first; if not, the reads are unstable
  (check 5.4).
- A deep read takes the blob list from the header and compares its digest with the index view (check 5.2).
- A result says what was covered. Exceeding hodd's own limit is "refused", not damage. Bypass the cache.
- Salvage decodes under its own limit, checks the id and records the true length; ordinary reads stay strict
  (check 8.2).
- A stored deep pass counts only under all conditions of check 4.1.

**Depends on.** 004, 008, 014.

**Owns.** `hodd-repo/src/check/{pack,salvage}.rs`.

**Proved by.** The deep column of check 14's matrix for pack rows, read faults that never become damage, and a new
wrong index after a stored pass.

**Leaves out.** Choosing which packs to read, and writing anything.

**Size.** One implementer.

## OWN-029 - Check inventory and graph

**Build.** The two parts of the default check, as a library: every listed metadata file is sound and every indexed pack
is present at its size; every blob a snapshot needs has a consistent record in such a pack. A result carries
requested and achieved coverage, findings with evidence, and whether it finished.

**Rules.**
- List snapshots, then indexes, then packs (check 4.3).
- All findings of check 4.4 with their severities, and the hodd marks of check 9: marked and intact, marked and
  damaged, marked and unknown.
- One unreadable index does not end the run. "Clean" says what was covered. Degraded counts as damaged (check 4.5).
- `data/` missing while indexes name packs is operational: is the volume mounted? (check 4.4)
- A missing pack is looked up again before it is reported (contract 6.4). An old unindexed pack is a note.
- Marks written by other tools are a finding. Decision 16.

**Depends on.** 005, 014, 027.

**Owns.** `hodd-repo/src/check/{inventory,graph,report}.rs`, `hodd-repo/tests/check_matrix.rs` (new).

**Proved by.** The hodd graph column of check 14's matrix over the fixture of 005, an empty repository at every level,
and lasting read faults that give incomplete and never damaged.

**Leaves out.** The command, reading data packs, any repair.

**Size.** One implementer.

## OWN-030 - Schedule data reads so that everything is read in time

**Build.** A pure scheduler and its state file: which packs to read deeply in this run, given a byte and time budget,
the listing and the history.

**Rules.**
- All of check 6: separate queues for new and due packs, credit carried from run to run, a guaranteed share for
  retries with growing delay, one pack may always start, batches in due order.
- The goal is stated in days, 90 by default, and the report says whether it is reachable. Decision 19.
- State is keyed by repository id and storage location, protected by a checksum, and saved durably with checkpoints.
  Anything doubtful counts as never verified, and it never justifies removing anything.
- The clock is passed in.

**Depends on.** 001.

**Owns.** `hodd/src/scrub.rs`.

**Proved by.** Simulations: endless new packs, a failing pack at the front, a pack larger than its share, runs with time
for one pack, lost and damaged state.

**Leaves out.** Reading packs.

**Size.** One implementer.

## OWN-031 - Add hodd check, and stop maintenance from running restic check

**Build.** `hodd check` with a structure check by default and a data budget on request, reading from the NAS
filesystem or over REST. `hodd maintenance` uses it for both of its checks.

**Rules.**
- New exit codes for damaged and incomplete; refused is 1. Both conditions are shown when both hold, and damaged wins
  the exit (check 4.5).
- Over REST the shard layout is not visible, and the report says so (check 4.3).
- Report on each run: never-verified and overdue bytes, oldest good read, unresolved failures, blobs known to have
  another copy.
- What no check proves goes into the document in check 4's words. An operator with damage gets a way forward
  (check L8, L20).
- `forget` and `prune` still run stock restic until 051.

**Depends on.** 017, 028, 029, 030.

**Owns.** SURFACE; MAINTENANCE; `hodd/src/commands/check.rs`, `hodd/tests/check.rs` (new); README, exit table included.

**Proved by.** The full matrix end to end, clean repositories passing both checkers, and `hodd maintenance` stopping at
damage and at an unreadable disk with different exits.

**Leaves out.** Running beside maintenance, which comes with 053, and repair.

**Size.** One implementer.

## OWN-032 - Create the store: root, lock, state document, catalogue and recovery

**Build.** Opening a store root takes the exclusive lock, probes the filesystem, syncs the directories, builds the
catalogue, loads the state document and settles interrupted snapshot steps. A new root can be initialised.

**Rules.**
- Contract 3, 4.1, 5.1, 5.4, 6.3. State changes are one atomic, durable step made through one owner.
- Lost state means unadopted: backups go on, destruction stops, and that survives restarts (contract 3.1, G8).
- An error while looking is never "absent". A file without a record is kept, protected and never counted.
- The catalogue is built from the disk and compared with the state; every difference is an alarm.
- Refuse a filesystem that cannot link without replacing or sync a directory; refuse NFS, SMB and FUSE by default
  (server 7.5). Reserve real space for the state document.
- Temporaries in the store's own directory are swept at start.
- The initialiser prepares the directories and state. The caller writes key and config through the store, once.

**Depends on.** 003, 007.

**Owns.** `hodd-store/src/{root,lock,probe,state,catalogue,recover}.rs`; `reference/store.md` (new).

**Proved by.** A crash after every write, link and sync, compared with the model of 003; each row of contract 5.1; two
processes; every difference between disk and state.

**Leaves out.** Sessions, uploads, batches. It never reads repository content.

**Size.** One implementer; a chain if the crash harness is argued into its own link.

## OWN-033 - Give the store sessions, publication and reads

**Build.** Sessions with leases and excluded packs, the upload path with its two checks and permit, snapshot
publication as a commit, the run query, quotas, and reads with trash fallback.

**Rules.**
- Contract 4.2 to 4.5, 4.13 and 6.1, exactly. The second session check, at the permit, is the safety property.
- Nothing is listed or readable before its directory sync. A repeated upload is answered from session memory and
  never publishes again.
- Sessions live in memory only. Registering one and reading the excluded list are one step with respect to
  condemning. A run id is never reused, and a session or run commits at most one snapshot.
- Reserve the declared size against quota and free space before the body, and release it on any failure. Backups stop
  at a free-space floor above maintenance's (server 7.2, 7.3).
- After an uncertain publication, stop publishing until recovery has run (contract 5.4). Never retry a failed fsync.
- Looking up a name and opening the file fit together, even while it is being retired.

**Depends on.** 032.

**Owns.** `hodd-store/src/{session,publish,quota,read}.rs`; `reference/store.md`.

**Proved by.** Traces from 003 replayed against the store; the races of contract 5.3 that involve only backups; full
disk, quota, I/O errors and failing syncs at every step; an aborted first upload that must not remove the second.

**Leaves out.** HTTP, and condemning.

**Size.** One implementer; a chain if quotas and faults do not fit.

## OWN-034 - Give the store the maintenance slot, forget, undo, hold and the clock check

**Build.** The slot, the inventory, snapshot moves to and from the trash, holds, purging expired snapshots, and the
clock guard.

**Rules.**
- Contract 4.11, 4.12 for snapshots, 4.14 and 4.15.
- The slot belongs to the running operation, not to the connection. A new slot inherits nothing.
- A trashed snapshot stays a root until its grace time ends, 14 days by default. Decision 3.
- A snapshot marked `purging` that is still on disk is still a root. Nothing completes by itself.
- A clock that goes backwards or jumps ahead stops forgetting and purging until an operator confirms.

**Depends on.** 033.

**Owns.** `hodd-store/src/{slot,inventory,snapshots,clock}.rs`; `reference/store.md`.

**Proved by.** Replayed traces, a crash in every step, undo racing expiry, clock jumps across restarts, and a restore of
an undone snapshot.

**Leaves out.** Deciding what to forget (047) and the walk that must precede a purge (051).

**Size.** One implementer.

## OWN-035 - Give the store condemn, barrier, retire, return and purge

**Build.** The batch and everything done to it, as commands with fixed order inside.

**Rules.**
- Contract 4.6, 4.7, 4.9, 4.10 and 4.12 for batches, and `mark_damaged`. One batch at a time; it never grows, and its
  phase never goes back.
- No permission to delete is ever on disk. After a crash everything is judged from what is there (contract 1.4, 3.2).
- Sync `index/` and `snapshots/` before packs leave, even if nothing was removed in this run (prune 4).
- The barrier fences only sessions in its set that lapsed or passed the age cap.
- Grace starts when the batch completes, 7 days by default. Decision 4.
- The store enforces slot, barrier and batch. It cannot judge the proof, and says so in its interface.

**Depends on.** 034.

**Owns.** `hodd-store/src/{batch,trash}.rs`; `reference/store.md`.

**Proved by.** Every row of the tables in contract 4.10, 5.2 and 5.3 as a replayed trace against real files, with a crash
after each operation and unsynced operations dropped.

**Leaves out.** Finding survivors, writing replacement indexes.

**Size.** A chain: condemn and barrier; retire and its interrupted states; return, release and purge.

## OWN-036 - Adopt a repository and set unreadable files aside

**Build.** `adopt` for a repository from elsewhere or one that lost its state, and setting aside an unreadable index or
snapshot file.

**Rules.**
- Contract 6.3 and 6.4. Adopting ends every session and admits new ones only when the new state is in place.
- Every snapshot, live or trashed, must be readable; the caller, who has the key, proves that. Unknown ones get no
  receipt and are never counted. File times are not evidence (contract, K10).
- It never recreates a batch, a barrier or permission to delete.
- Setting an index aside leaves the repository unadopted, since it may take coverage from good packs. After setting a
  snapshot aside, destruction stays off until it is repaired or given up.
- This is the way out of one bad index stopping every backup (contract L3, prune L3).

**Depends on.** 035.

**Owns.** `hodd-store/src/adopt.rs`; `reference/store.md`.

**Proved by.** Adoption of a stock restic repository, of one with leftovers from each interrupted state, and of one with
only its state document restored from an old copy.

**Leaves out.** The operator command (052).

**Size.** One implementer.

## OWN-037 - Define the messages between client, server and maintenance

**Build.** `hodd-wire`: session requests and replies, admin commands and replies, typed reasons, header names, object
type names, limits announced by `hello`, and a version.

**Rules.**
- The tables in contract 6.1 and 6.2 are the content. A reason is typed, never text to be matched.
- An integrity failure is its own reason, so the client can tell it from a refusal and send again (server L6).
- Unknown fields are refused, as the worker protocol does today. A version mismatch is a clear error; there is no
  fallback.
- A large list of excluded packs can be a separate download, fixed when the session opened.

**Depends on.** 001.

**Owns.** `hodd-wire/src/`.

**Proved by.** Round trips, strictness tests like those of `hodd/src/protocol.rs`, and a mutation test of the parsers.

**Leaves out.** Any transport.

**Size.** One implementer.

## OWN-038 - Listen, speak TLS and keep deadlines

**Build.** The server's transport: listener or inherited systemd socket, TLS with certificate reload, absolute deadlines
over every read and write, connection and handshake caps, readiness messages to systemd.

**Rules.**
- Server 4.1, 7.4, 7.6. The handshake has no deadline of its own, and per-call timeouts let a peer send one byte at a
  time, so the deadline is absolute.
- A failed reload keeps the old certificate, retries and raises an alarm.
- Plain HTTP only when configured, and never by accident on a network address.
- Ed25519 certificates are refused with a clear message.
- The deadline and TLS halves are portable; systemd is Linux only (resolution 12, 13).

**Depends on.** 001, 002.

**Owns.** `hodd-serve/src/{tls,listen,systemd,deadline}.rs`; moves the test of 002 to `hodd-serve/tests/restic_tls.rs`.

**Proved by.** That test against the real transport, plus a stalled handshake, a slow writer, a reload with a bad file,
and an inherited socket.

**Leaves out.** HTTP, session resumption, client certificates.

**Size.** One implementer.

## OWN-039 - Speak HTTP/1.1

**Build.** The connection loop over `ureq-proto`'s server half, with typed requests and responses for the handlers.

**Rules.**
- Server 4.3: head at most 16 KiB, counted alone; `Content-Length` required on uploads; only HTTP/1.1 and origin-form
  paths; one bounded answer or a close for a parser error; `Expect: 100-continue`; one set of response headers.
- A streamed listing that fails midway closes without the final chunk (server 7.5).
- Never log headers. The library's trace output includes `Authorization`.
- An early refusal closes the connection without reading the body.
- One thread per connection, through `thread::Builder`.

**Depends on.** 001.

**Owns.** `hodd-serve/src/http/`.

**Proved by.** Framing cases, slow head, slow body and slow reader over in-memory and socket streams, and a mutation test
of the head parser.

**Leaves out.** Routes and authentication.

**Size.** One implementer.

## OWN-040 - Configure the server and its principals

**Build.** The server's configuration file, principals with roles, and a command helper that makes tokens.

**Rules.**
- Server 6.3: basic authentication, a 256-bit random token generated by hodd, only its SHA-256 stored, compared in
  constant time. Roles are `backup` and `read`; `init` is gone (contract 11.2).
- One principal has one repository, and one `backup` principal per repository. Decision 2.
- Never derive a path from a name or a URL. No implicit open mode. Refuse secrets with loose file modes.
- Limits, graces, floors, the age cap and quotas are settings with the contract's defaults. A reload is parsed whole
  and then swapped.

**Depends on.** 001.

**Owns.** `hodd-serve/src/{config,auth}.rs`.

**Proved by.** Refusals for each bad configuration, a failed reload that keeps the old set, and an example file that a
test parses.

**Leaves out.** Moving the client's token out of the repository URL (server L12).

**Size.** One implementer.

## OWN-041 - Measure the server and log what it does

**Build.** Prometheus text written by hand, liveness and readiness, and one structured line per write, removal, failed
login and session change.

**Rules.**
- Server 7.6's list. Labels come from configured names, never from a URL.
- Served on the admin socket or loopback only.
- What the server knows is the last committed snapshot, not that a backup was good (contract 11.2). Name the metric
  so.
- Include what blocks a barrier, the oldest session, trash size, last maintenance and overdue reads (prune 10.11).

**Depends on.** 001.

**Owns.** `hodd-serve/src/{metrics,health,access_log}.rs`.

**Proved by.** Golden text, hostile names that cannot become labels, and no secret in any line.

**Leaves out.** Alerting, dashboards.

**Size.** One implementer.

## OWN-042 - Serve objects and sessions

**Build.** The routes: restic's paths for reading by anyone authorised and for writing inside a session, and hodd's own
session requests, all over the store.

**Rules.**
- The answers in contract 4.5 for uploads and in server 7.1 for reads, where contract 11.2 leaves it standing. Exact
  status codes and content type; restic compares the whole value.
- Match the raw path against an exact grammar and refuse any percent sign. Another principal's repository is 404.
- No removal of any kind on this listener: no code path, not a flag. Config and keys are not writable
  (contract 6.3).
- `locks/` lists as empty and accepts nothing.
- At the upload limit, wait before reading the body rather than refusing; reads and renewals have their own capacity
  (server 7.4).
- Listings come from the catalogue in one moment, which also ends the 404 a concurrent upload can cause (check L1).
- One place maps store errors to status codes.

**Depends on.** 033, 037, 039, 040.

**Owns.** `hodd-serve/src/{route,objects,sessions}.rs`.

**Proved by.** Every handler against every role, generated from the route table; the upload answers in order; range cases;
mutation tests of route and range parsers.

**Leaves out.** Listing format v1, several ranges, HTTP/2.

**Size.** One implementer.

## OWN-043 - Let maintenance and operators talk to the server

**Build.** The admin socket on the server and its client in `hodd`, behind one interface that offline maintenance
implements with the store directly.

**Rules.**
- The commands of contract 6.2, with `begin` holding the slot for the operation, not the connection (4.14).
- Uploads send bytes; the server writes them. No other process holds a writable handle to a published file.
- Access by socket permissions and peer credentials.
- Losing the connection never leaves an operation half known: the client starts again from the inventory.
- `status` needs no slot.

**Depends on.** 036, 037.

**Owns.** `hodd-serve/src/admin.rs`; `hodd/src/admin.rs`.

**Proved by.** The same scenario script through the socket and in process, a client killed inside each command, and two
clients asking for the slot.

**Leaves out.** Deciding what to condemn. Key changes (057).

**Size.** One implementer.

## OWN-044 - Add hodd serve

**Build.** The running server: `hodd serve`, start-up order, bounded shutdown, a service and a socket unit, and
`docs/server.md`.

**Rules.**
- Ready only after probe, sync, catalogue and recovery. The start may be long; tell systemd so (server 7.6).
- On SIGTERM stop accepting, finish within a bound, exit 0. The unit's stop timeout is above it.
- The unit runs unprivileged, without the repository password.
- The document says in contract 2's words what is not guaranteed, that a restart fails running backups, and that
  filesystem snapshots are the protection against a compromised NAS. It also describes separate repositories per
  client (server L4).
- `/healthz` needs no login.

**Depends on.** 038, 041, 042, 043.

**Owns.** SURFACE; `hodd-serve/src/server.rs`; `hodd/src/commands/serve.rs`; `hodd/tests/serve_conformance.rs` (new);
`systemd/hodd-serve.{service,socket}` (new), `docs/server.md` (new); README.

**Proved by.** One request script against the pinned rest-server and `hodd serve`, with intended differences written out
(server 10.3); stock restic reading, checking and restoring through it with `--no-lock`; kills at each upload step;
the unit files through `systemd-analyze verify` where available.

**Leaves out.** Remote status pages, TLS client certificates.

**Size.** One implementer.

## OWN-045 - Write local repositories through the store

**Build.** A `local:` target that names a store root and publishes through the store, holding its lock for the whole
run. `hodd init` creates one.

**Rules.**
- Contract 6.4, last row, and 6.3. Local init on the NAS starts adopted, with history `never-published`. Key and config
  are written once.
- A bare restic directory stays readable for every reading command and for maintenance preview, and is adopted rather
  than written.
- `hodd maintenance --apply` refuses a store root until 051: stock prune is never allowed there (contract 7).
- The same code on Windows, where the store's durability is only as good as BUG-058 allows. Say so.

**Depends on.** 031, 033.

**Owns.** SURFACE (`init`); MAINTENANCE (the refusal); `hodd/src/{repo,config}.rs`; `hodd-repo/src/backends/`,
`hodd-repo/src/commands/init.rs`; `hodd/tests/e2e.rs`, `tools/hodd-bench/`, `brokkr.d/`; README.

**Proved by.** The end-to-end suite on local targets, a second process refused while a backup runs, a kill mid-backup and
a clean next one, and stock restic on the inner directory.

**Leaves out.** REST clients.

**Size.** One implementer.

## OWN-046 - Back up inside a session, and move every test off rest-server

**Build.** The supervisor opens a session just before the worker starts, renews it, passes it in the job and finishes it
when the worker is gone. The run query replaces guessing from tags. All backup tests run against `hodd serve`, or on
Windows against the driver's server.

**Rules.**
- Contract 6.1, client side. The session opens before the worker loads its index and lasts past the artifact check,
  which loads it again. A dry run needs none.
- Excluded packs are split off before either collector is filled. Their blobs count as absent, and their trees stay
  readable as parents (contract 4.2.3, prune 11).
- The parent must be exactly the snapshot the journal recorded, not one that carries its tag (check 9, prune L13).
  Reconciliation asks for the run (contract L4, L5); two claims stay unresolved.
- A lost session fails the run with a clear reason, and the next starts clean. An integrity reason is retried
  (server L6). `Retry-After` is honoured within the budget (server L9).
- `hodd init` over REST is gone; the message says where to create the repository. Decision 6.
- Backup to rest-server stops working here, so everything that names it for backups changes here too.

**Depends on.** 025, 044, 045.

**Owns.** SURFACE (`init`); CLIENT; `hodd/src/{session,journal}.rs`, `hodd/src/worker/seams.rs`, `hodd/src/bin/hodd-test.rs`;
`hodd-repo/src/{index,repository}.rs`, `hodd-repo/src/index/binarysorted.rs`; `hodd/tests/rest_server.rs` (becomes
`served_backup.rs`); `ps/server-smoke.ps1`,
`scripts/{windows-e2e,windows-sql}.ps1`, `docs/windows-pilot.md`; README, `AGENTS.md`.

**Proved by.** The former rest-server scenarios, lost replies among them; a client paused after index load, after reuse,
before the index and before the snapshot (prune 12.4); a server restart mid-run; stock check and restore of the result.

**Leaves out.** An automatic second attempt after a fence. Sessions that survive a restart.

**Size.** A chain: supervisor, protocol and worker; exclusion, parent and run query; tests, then Windows scripts and
documents.

## OWN-047 - Decide retention by when the server received a snapshot

**Build.** A pure function from snapshots, receipts and policy to what to keep and why, with the brakes.

**Rules.**
- Prune 6: buckets and window use the receive time; the window is anchored at the group's newest eligible receipt, not
  at now; never empty a group; keep the oldest while a count is unfilled.
- Snapshots without a trustworthy receipt are kept and not counted (contract 4.15). Suspicious client times are kept, not
  counted and reported.
- Only snapshots tagged `hodd` are candidates. The group is principal, host and one canonical form of the paths.
- Repaired and copied snapshots never displace an intact one or count as a fresh backup (check 9).
- Partial snapshots follow decision 13; the client's own claim can only cause more to be kept.
- Brakes per group, in total, by bytes and cumulatively since the last approval. An approval covers one plan.
- ISO weeks, every enclosing unit, and a stated time zone (prune 6).

**Depends on.** 001.

**Owns.** `hodd/src/retention.rs`.

**Proved by.** Comparison with `restic forget --dry-run --json` over generated histories whose client and receive times
agree; backdated and postdated floods; week, daylight saving and month ends.

**Leaves out.** Forgetting anything.

**Size.** One implementer.

## OWN-048 - Plan what to repack and condemn

**Build.** A pure planner from pack summaries, usage and budgets to proposals.

**Rules.**
- The heuristics of prune 8: 5% unused allowed with the correct formula and 100 rejected, tree packs always, small packs
  merged when that fills one, limits on bytes, time and space.
- Duplicates count in the unused share. A zero budget means zero.
- It proposes only. Pack summaries cannot prove coverage (prune 11).
- Unindexed packs are classified from their headers: unneeded ones may be condemned; needed ones stop destruction with
  an exact instruction to run repair (prune 4, contract 4.6).
- Packs spared for damage stay out of ordinary optimisation. When space is short, unused packs go before repacking.
- Memory per occurrence as in prune 8, allocated once, with wide counters.

**Depends on.** 004, 014, 027.

**Owns.** `hodd-repo/src/maintenance/plan.rs`.

**Proved by.** Generated catalogues against a naive oracle, and the upstream regressions of prune 12.8 that concern
planning.

**Leaves out.** Reading blobs, removing anything.

**Size.** One implementer.

## OWN-049 - Repack blobs and rewrite indexes

**Build.** Copying verified blobs into new packs without recompressing, and writing replacement index files, for prune and
for repair.

**Rules.**
- Verify each blob against its id, then copy its stored bytes. Assert that every planned blob arrived and that no new
  pack has the name of an old one (prune 7, 8).
- New packs and indexes are read back before they count, and the final set of indexes is checked without the old ones
  (check 8.2.5).
- Replacements keep every entry of every pack outside the final set, used or not (contract 4.9).
- A record is never split and never empty; 50,000 blobs is a target, not a cap; stay under restic's 128 MiB
  (check 8.2, L11).
- Verification cannot be switched off here (check L17). Replace only indexes that change or merge.
- Output goes through a publisher the caller supplies, so that it works online and offline.

**Depends on.** 008, 014, 028.

**Owns.** `hodd-repo/src/maintenance/repack.rs`, `hodd-repo/src/index/rewrite.rs`, `hodd-repo/src/blob/packer.rs`,
`hodd-repo/src/index/indexer.rs`.

**Proved by.** The index regressions of check 3.4, a wrong blob in a source pack, a failed upload that forbids any
removal, and stock check with full data afterwards.

**Leaves out.** Deciding what to repack, removing the sources.

**Size.** One implementer.

## OWN-050 - Prove that a pack can leave

**Build.** The validator: from a proposed set, real locations and the walk, either the final set or a refusal.

**Rules.**
- Contract 4.9: every blob a root uses stays covered at a location that exists, and every blob still listed afterwards has
  one staying copy read and hashed in this run, used or not. Two packs that both leave do not vouch for each other.
- If a check fails, spare the pack, record the bad copy and repeat until the set is stable.
- The check reads one named copy, past the cache. A pack counts as missing only by contract 4.10.
- The final proof does not reuse the planner's counts (prune 7).
- The same check serves the purge (contract 4.12). Any unknown from the walk is a refusal.

**Depends on.** 008, 027, 028, 048.

**Owns.** `hodd-repo/src/maintenance/validate.rs`.

**Proved by.** Good and bad copies in every arrangement, the forged pack and index of server 5.2, an unused blob whose
good copy would leave (prune 4), and random cases against a naive oracle.

**Leaves out.** Executing anything.

**Size.** One implementer.

## OWN-051 - Run maintenance offline with hodd's own code

**Build.** `hodd maintenance` performs the run of contract 4.8 on a store root with the server stopped: check, barrier,
retire, forget, purge, repack, condemn. Stock restic leaves the command.

**Rules.**
- The order of contract 4.8 and the interrupted states of 4.10. Compute, walk and validate before the first change.
- Preview runs the same planner after retention, takes no slot and changes nothing (prune 7).
- Refuse when a server is alive on the root, and when the repository is unadopted or carries foreign marks.
- Report snapshots with reasons, packs and bytes to condemn, retire, repack and spare, what blocks, and space needed. A
  brake stops for approval of that plan.
- When data is damaged and needed, stop, name the snapshots, and mark the packs so that clients send them again
  (prune 7).
- The units still stop the server. `--restic` and every restic path go from command, units and document, and the
  retention text is rewritten for receive times (prune L6).

**Depends on.** 031, 036, 043, 045, 047, 048, 049, 050.

**Owns.** MAINTENANCE.

**Proved by.** Prune 12.2: rebuild and recheck after every operation of a run, with unsynced ones dropped; full runs until
space returns; `restic check --read-data` and a restore of every kept snapshot between condemning and purging.

**Leaves out.** Running while the server is up.

**Size.** A chain: preview and forget; retire, repack and condemn; crash suite and documents.

## OWN-052 - Give the operator commands on the NAS

**Build.** Commands to see status and to undo a forget, hold and release a snapshot, adopt, confirm the clock, set a file
aside and mark a pack, online or offline.

**Rules.**
- Each takes the slot and waits for it, except status (contract 5.3, last row).
- `adopt` and setting aside end sessions; they say so and ask for confirmation.
- Status answers freshness per repository: last committed snapshot, its receive time, open sessions, what blocks the
  barrier, batch, trash and last run.
- Undo keeps the original receipt and adds a hold (contract 4.11).

**Depends on.** 043, 044, 051.

**Owns.** SURFACE; `hodd/src/commands/store.rs`, `hodd/tests/store_commands.rs` (new); `docs/server.md`; README.

**Proved by.** Each command against a running and a stopped server, and during a maintenance run.

**Leaves out.** A repair decision; those are 058 and 059.

**Size.** One implementer.

## OWN-053 - Run maintenance while backups run

**Build.** The same run through the admin socket. The units no longer stop the server.

**Rules.**
- Contract 1 and 4.8: no phases, no waiting for backups. If the barrier is blocked, forgetting and purging still run and no
  new batch starts.
- Every rule of 4.8 about taking the inventory after the barrier and about names the inventory lacks.
- Refuse offline mode when the server is alive but its socket does not answer (prune 10.10).
- First with condemning but no retiring, comparing plans, then with both (prune 13). Keep that as an option.
- Data checking runs in the same service with its own budget.
- The unit keeps `LoadCredential`, gets a state directory and read-only access to the repository. `Conflicts=`,
  `OnSuccess=` and the start check go, and with them the socket-activation hazard (server L3).

**Depends on.** 046, 051.

**Owns.** MAINTENANCE; `docs/server.md`; README; `hodd/tests/online_maintenance.rs` (new).

**Proved by.** Prune 12.4 and 12.6 against the real server: paused, sleeping and hostile clients, a server restart and a
maintenance kill in each step, stock restic checking while nothing is being retired, and a restore crossing an index
replacement.

**Leaves out.** Waiting for the barrier in the same run, early purging when space is short.

**Size.** One implementer.

## OWN-054 - Remove the maintenance window from the client

**Build.** `no-start-after` and exit code 23 go.

**Rules.**
- They exist only to keep a backup out of the prune window, and there is none after 053.
- The task time limit and its margin stay; they bound the run itself.
- Remove the key, the check, the code, its row in the exit table and every mention, without a fallback for old
  files.

**Depends on.** 053.

**Owns.** SURFACE; CLIENT (`config.rs`, `supervisor.rs`); `hodd/src/commands/{config_json,report}.rs`,
`hodd/src/eventlog.rs`, `hodd/tests/e2e.rs`; README.

**Proved by.** A backup started and finished during a full maintenance run, and no remaining mention outside history.

**Leaves out.** Other supervisor clean-up.

**Size.** One implementer, mechanical.

## OWN-055 - Measure check and maintenance at real scale

**Build.** Synthetic catalogues of 10 and 50 million blobs, with recorded peak memory and time for the index view, the walk,
the planner and the validator.

**Rules.**
- Promise no NAS sizing before measuring (prune 8). Compare with the arithmetic in check 5 and prune 8.
- Settle what check left open for lack of numbers: reading all tree packs by default, how many readers help, faster id
  lookup, and the cost of the flattened index decoder (check L14).
- Benches only measure. Results that should last go to `reference/performance.md`.
- If memory exceeds decision 15's answer, file the split by first hex digit as a new item.

**Depends on.** 029, 048, 050.

**Owns.** `tools/hodd-bench/src/` in a new module, `brokkr.d/benches.toml`, `benches/maintenance/` (new),
`reference/performance.md` (new).

**Proved by.** Repeatable runs recorded by brokkr.

**Leaves out.** Optimising anything.

**Size.** One implementer.

## OWN-056 - List repository keys

**Build.** `hodd key list`: id, creation time, host, user, and whether the file is sound, untested with this password, or
opened the repository. The envelope functions for making, unwrapping and proving one exact key.

**Rules.**
- A key that needs another password is not damaged (check 4.4).
- Say when the number of keys nears the 16 that hodd tries (check 10).
- New keys record when, by whom and where they were made.

**Depends on.** 008, 017.

**Owns.** SURFACE; `hodd/src/commands/key.rs`; `hodd-repo/src/commands/key.rs`, `hodd-repo/src/repofile/keyfile.rs`; README.

**Proved by.** Repositories with stock keys, damaged keys and several passwords.

**Leaves out.** Changing keys.

**Size.** One implementer.

## OWN-057 - Add, remove and change keys

**Build.** `hodd key add`, `remove` and `passwd` on the NAS, and the store and admin commands they need.

**Rules.**
- Add: write, read that exact file back, unwrap it with the new password, open the config with the result. An uncertain
  read-back is not enough (check 10, L16).
- Remove: by full id, never the key in use, only after another was proved by exact id and by a fresh ordinary open. Key
  changes exclude each other through the slot.
- Refuse a 17th key. Reject passwords restic would alter.
- Say plainly that a new password does not revoke access: the master key is unchanged.
- Extend the model of 003 with the two commands first; the contract has none (resolution 14).

**Depends on.** 043, 051, 056.

**Owns.** `hodd/src/commands/key.rs`, `hodd/src/admin.rs`; `hodd-repo/src/commands/key.rs`; `hodd-store/src/keys.rs`;
`hodd-serve/src/admin.rs`; `hodd-wire/src/`; `tools/hodd-model/`; `docs/server.md`, `reference/store.md`.

**Proved by.** Stock restic opening with each result, two removals at once, a crash in every step, and a lockout that
cannot be reached.

**Leaves out.** Changing the master key; that is a new repository filled by 061.

**Size.** One implementer.

## OWN-058 - Repair indexes and packs as one operation

**Build.** `hodd repair storage`: a plan that names every file and what will be lost, then an apply that gathers its
evidence again.

**Rules.**
- Check 8.1 and 8.2: the table of pack states, salvage before anything is dropped, stop on implausible loss, a second run
  changes nothing, an interrupted one finishes.
- Never run index repair alone first: the old record may be the only map of a damaged pack.
- Verified packs and indexes may be added at any time with the slot. Coverage is withdrawn only through a batch
  (contract 6.4). No successful walk is needed to add (contract 4.10).
- A manifest per pack, written durably before anything is withdrawn, in maintenance's state directory. Old index files
  stay whole in the trash.
- The batch gets a hold: nothing in it is purged until an operator releases it. A damaged mark ends when the pack is
  retired or verified. Both extend the contract and the model of 003 first (resolution 14).
- The report says to back up every host next and names them: an unchanged file recreates its lost chunks once the index
  stops claiming them (check 8.3).

**Depends on.** 028, 029, 049, 051, 052.

**Owns.** SURFACE; `hodd/src/commands/repair.rs`; `hodd-repo/src/repair/storage.rs`; `hodd-store/src/{batch,state}.rs`;
`hodd-serve/src/admin.rs`, `hodd/src/admin.rs`, `hodd-wire/src/`; `tools/hodd-model/`; `docs/repair.md` (new),
`reference/store.md`.

**Proved by.** The matrix of 005: afterwards `restic check --read-data` passes where full repair is possible, and nothing
is lost where it is not; crash injection at every write and removal; lasting read faults that withdraw nothing; lose a
chunk, repair, back up, restore the old snapshot.

**Leaves out.** Snapshots. Guessing at blob boundaries without header or index.

**Size.** A chain: evidence and plan; salvage and apply; the hold; crash suite.

## OWN-059 - Repair snapshots whose data is gone for good

**Build.** `hodd repair snapshots`: a replacement snapshot for one with lost content, and a loss manifest.

**Rules.**
- Check 8.4 in full. A damaged file becomes an empty file with a suffix and its own hard link identity; a damaged
  directory, an empty one; a damaged root is only reported.
- Edit raw trees and snapshot files. A field hodd does not know survives, restic's `excludes` among them (check L3).
- The manifest is durable before the snapshot is published; packs and indexes before that; the tree is verified first.
- Set `original`, add the repaired tag, drop the run tag. Retention treats it by 047's rule.
- The original stays unless its retirement was asked for, and the plan says which surviving chunks may then go.
- An unreadable, unsupported or oversized tree blocks this step; only a proved loss is replaced.

**Depends on.** 015, 047, 058.

**Owns.** `hodd/src/commands/repair.rs`; `hodd-repo/src/repair/snapshots.rs`; `docs/repair.md`.

**Proved by.** Stock restic restoring the replacement with every intact file exact; hard link groups around a
placeholder; names at the length limit; the original still reported as damaged.

**Leaves out.** Recovering lost snapshot files, exporting partial files.

**Size.** One implementer.

## OWN-060 - Give diff byte statistics and compare with live files

**Build.** Opt-in byte totals between snapshots, and comparison of a snapshot with a live path.

**Rules.**
- Totals count distinct blobs with lengths from the index view, and must visit equal subtrees too, or shared blobs look new
  (restore 5).
- Live comparison uses restore's verifier, with the destination's own name rules (restore 4.14, 6).
- Content is hashed, not guessed from size and time.

**Depends on.** 014, 019, 021, 022.

**Owns.** `hodd/src/commands/diff.rs`, `hodd/tests/diff.rs`; README.

**Proved by.** Agreement with `restic diff` totals, and a live tree changed one field at a time.

**Leaves out.** Changing anything on disk.

**Size.** One implementer.

## OWN-061 - Copy snapshots to a second, independent repository

**Build.** `hodd copy`: walk, verify, seal under the target's own key and publish there.

**Rules.**
- Check 11 in full, for the independent copy. Decision 17.
- Before publishing, every blob the new snapshot needs is present and verified at the target, those skipped as already
  there included. A blob missing at both ends fails that snapshot.
- Check every blob against its id; copy tree bytes unchanged; never skip a missing one silently (check 3.3).
- Drop the run tag and `parent`, and set the retention class of 047.
- Finished work is recorded by source repository, snapshot, settings and target snapshot, and checked again before it is
  skipped.
- The target is written inside a session or under its lock, like any backup.

**Depends on.** 027, 028, 046, 047, 049.

**Owns.** SURFACE; `hodd/src/commands/copy.rs`, `hodd/tests/copy.rs` (new); `hodd-repo/src/copy.rs`; `docs/copy.md` (new);
README.

**Proved by.** Restore from the copy by hodd and by stock restic after the source is gone; damaged copies on either side;
an interrupted and repeated run; a target changed between runs.

**Leaves out.** Replicas, deletion that follows the source, scheduling.

**Size.** One implementer.

## OWN-062 - Run on Windows everything that only Linux has checked

**Build.** Dispatch the Windows workflow over the finished capture, restore and session work, and fix what it shows.

**Rules.**
- Needs the user: the workflow runs what has been pushed, and agents do not push. Ask when 046 has landed; asking once
  after 025 as well finds restore problems sooner.
- Restore 9's Windows list is the bar: security setters under different parents, propagation to unselected children,
  sharing during publication, ChangeTime after rename, compression and EFS inheritance, FAT and SMB targets.
- Extend the comparison to SACLs, link metadata, extended attributes, streams and varied inheritance.
- A wrong assumption is fixed in code and in the document that states it.

**Depends on.** 012, 022, 024, 025, 046.

**Owns.** `.github/workflows/windows.yml`, `scripts/windows-*.ps1`, `hodd-restore/src/dest/windows.rs`,
`hodd-restore/tests/windows.rs`, `hodd-source/src/sys/windows.rs`, `hodd-source/tests/walk_windows.rs`.

**Proved by.** A green workflow, the SQL job included, with its URL in the report.

**Leaves out.** A real server; `docs/windows-pilot.md` covers that.

**Size.** A chain of runs and fixes.

## OWN-063 - Remove restic and rest-server from everything but the tests

**Build.** A last sweep: the project describes, installs and runs only its own programs. The repository format is still
called restic's, because it is.

**Rules.**
- By now each item has fixed what it made wrong. This removes the rest: `AGENTS.md`, README's credits and wording, the
  `about` text, package descriptions, unit descriptions and paths, script variables and comments that present restic as a
  tool hodd needs.
- rest-server remains only in the conformance test, restic only in interop tests, fixtures and `tools/hodd-verify`. Their
  pins and `scripts/fetch-interop-bins.sh` stay, and say that they are for tests.
- Stock restic stays documented as something that can read the repository without hodd, with `--no-lock`, and as
  something that must never write or prune it (contract 7).
- A text rule in `brokkr.toml` fails the gate when shipped code, a unit or an operator script runs either program.
- Remove what no longer has a caller, such as the backend's old removal path (DES-003).
- Delete `notes/replace-restic/` when neither this file nor `notes/findings.md` cites it.

**Depends on.** 025, 046, 052, 053, 054, 057, 058, 059.

**Owns.** Everything it names; run it alone.

**Proved by.** The new text rule, a search whose every remaining hit is listed with its reason, and a walk through the
documents from an empty NAS to a restored file with no restic installed.

**Leaves out.** Changing the format. The admitter. The next external tool.

**Size.** One implementer.
