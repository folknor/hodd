# Backup pipeline fault cases and stock-restic restorability

Run `brokkr run verify all` from the hodd checkout. Use `brokkr run verify --list`
for case names, or pass one or more names to run a subset. The verifier needs
Linux x86_64 with procfs, Python 3.11 or later, and the pinned stock restic in
`interop-bin/` (fetch it with `scripts/fetch-interop-bins.sh`); it refuses to
start without restic. The verifier uses four-core stage widths on every host.
This gives slow-head three file readers so a second reader can finish while
the first is gated.

The tool drives the repository backup API with files and edits from the
`small-v1` benchmark fixture generator, and answers two separate questions.

Pipeline behaviour. Fatal-error cases check the returned first cause. Panic
cases check unwind propagation and recovery. A skippable read error must produce
one reported error and a snapshot of the remaining files. The ordering cases
delay the first reader or writer and observe the assembler's input because the
saved trees are sorted. The incremental case checks the exact set of files
opened and the summary counts. Every case checks for thread leaks, that no
snapshot is published after a failure, and a subsequent backup in the affected
repository. Before recovery, failure cases check which data and tree pack
writes were attempted and compare the pack inventory with the successful
writes. The in-walk pack-write failure also checks source pulls against when
the pipeline observed cancellation. The verifier constructs expected trees
from the fixture and reads the repository back through hodd-repo's own reader,
comparing the sets of indexed data and tree IDs and requiring each blob to be
indexed once. That reader shares
the serializer, node model, index reader and crypto with the writer, so on its
own it cannot see restic-format drift.

Restorability. Every snapshot a case publishes, including the recovery backup
after each failure case, both incremental snapshots and both same-input
repositories, goes through stock `restic check --read-data` and a `restic
restore` of its exact id. The restored tree must match the fixture's plaintext,
permission bits and mtimes, with no path missing or extra.

Each case runs in a subprocess under a watchdog, which on timeout kills the
case's descendants (a hung restic) before the case itself.
Scratch repositories live under the shared test scratch root (`data/test-scratch`
in the checkout, or `HODD_TEST_SCRATCH`) and are removed after each case.
