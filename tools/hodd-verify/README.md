# Backup pipeline fault cases and stock-restic restorability

Run `brokkr run verify all` from the hodd checkout. Use `brokkr run verify --list`
for case names, or pass one or more names to run a subset. The verifier needs
Linux x86_64 with procfs, Python 3.11 or later, and the pinned stock restic in
`interop-bin/` (fetch it with `scripts/fetch-interop-bins.sh`); it refuses to
start without restic. The verifier uses four-core stage widths on every host.
This gives slow-head three file readers so a second reader can finish while
the first is gated.

The tool drives the repository backup API with files and edits from the
`small-v1` benchmark fixture generator. The chunked-content case uses a 9 MiB
file from `large-mixed-v1` alongside an empty file and a zero-filled file
with two full chunks and a short tail.

Pipeline behaviour. Fatal-error cases check the returned cause. The
source-contract-error case supplies a file entry at a valid path without the
required opener, exercising the source contract. The skippable source and scan cases check the
reported path and stage and verify a snapshot of the remaining files. Panic
cases check unwind propagation and recovery. The ordering cases observe the
assembler's input. Slow-writer gates the first data write until the packer
submits another pack beyond the writer queue's capacity, then checks that
every submission was written and that the writes match the pack inventory.
Failure cases check for thread leaks and no snapshot, account for attempted
and published packs, and retry in the affected repository. The in-walk
pack-write failure also checks source pulls against when the pipeline observed
cancellation. The incremental case checks the exact set of files opened and
the summary counts. Same-input checks that the root is stable across two
storage configurations and that compression reduces packed file bytes.

The verifier constructs expected trees using the production decoded-name
ordering key. It hashes chunks in file order, compares each distinct blob
with its fixture bytes, and requires each expected blob to be indexed once.
For mixed data the model uses the configured chunker to derive boundaries.
It derives zero-chunk IDs directly from the fixture bytes. The reader shares
the serializer, node model, index reader and crypto with the writer.

Restorability. Every snapshot a case publishes, including the recovery backup
after each failure case, both incremental snapshots and both same-input
repositories, goes through stock `restic check --read-data` and a `restic
restore` of its exact id. The restored tree must match the fixture on disk:
plaintext, permission bits, owner and mtimes to the nanosecond, with no path
missing or extra. The fixture is read with plain `stat`, not with hodd's walker,
so this does not check how hodd captures metadata. The interop tests in
`crates/hodd/tests/rest_server.rs` do.

Each case runs in a subprocess under a watchdog. Gates wait for pipeline
events within that case budget. On timeout the watchdog kills the case's
descendants (such as a hung restic) before the case itself, and reports any
gate that was still active.
Scratch repositories live under the shared test scratch root (`data/test-scratch`
in the checkout, or `HODD_TEST_SCRATCH`) and are removed after each case.
