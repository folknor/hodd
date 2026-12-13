# Backup pipeline parity

Run `brokkr run verify all` from the hodd checkout. Use `brokkr run verify --list`
for case names, or pass one or more names to run a subset. The verifier needs
Linux procfs and Python 3.11 or later. The slow-head case needs two available
file-reader slots.

The tool drives the repository backup API with files and edits from the
`small-v1` benchmark fixture generator. It constructs expected trees from the
fixture metadata and plaintext, reads back the published snapshots, trees, and
data, and compares the sets of indexed data and tree IDs. The same-input case
uses two repositories with different pack targets and compression settings. The ordering cases delay the
first reader or writer and observe the assembler's input because the saved trees are sorted.

Fatal-error cases check the returned first cause. Panic cases check unwind propagation and recovery. A skippable
read error must produce one reported error and a snapshot of the remaining
files. The tool also checks for thread leaks, guards each case with a subprocess
watchdog, and verifies a subsequent backup in the affected repository. Scratch
repositories live under the shared test scratch root (`data/test-scratch` in the
checkout, or `HODD_TEST_SCRATCH`) and are removed after each case.
