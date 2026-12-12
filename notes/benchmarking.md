# Benchmarking hodd

Measure the existing pariter pipelines before replacing the scheduler. Use the
same fixture, worker counts, map windows, pack sizing and compression settings
when measuring the in-tree scheduler. Whole-command wall captures the user-facing
cost. Internal pipeline wall and edge counters show where work accumulates.

A benchmark measures performance. It may refuse a run that did different work
from the requested workload, or a child that did not complete. The Lua contracts
exercise benchmark orchestration, reservations, timing selection and recording.

## Local backup

`brokkr bench backup` runs the real release `hodd backup --config ...` command.
Each iteration gets its own source, repository, client state and disposable
password. Preparation and repository initialization run before measured wall.
The few-edits mode also performs a seed backup and rewrites the selected regions
before timing. Both backups use the same root and config. The helper requires the
chosen parent and source work counts to match the requested workload.

| Recipe | Default input |
|---|---|
| `small-v1` | 65,536 dense files of 16 KiB, 32 x 32 directories with 64 files per leaf, 1 GiB total. Each eighth file duplicates its predecessor. |
| `large-mixed-v1` | Eight dense files of 256 MiB, 2 GiB total. Each 64 KiB window contains half fixed records and half seeded pseudorandom material. |

The executable helper `benches/fixtures/backup-v1.py` defines the frozen byte
format. Each SHAKE-256 seed is the recipe domain followed by unsigned 64-bit
little-endian file and block indices. The small recipe uses one-quarter
pseudorandom bytes. The helper writes files and blocks in increasing index order
and records the generator SHA-256 and a digest of the concatenated per-file
SHA-256 digests in that order. The recipe JSON is bound by Brokkr as a file input.
The helper and its interpreter are external to the built revision. Keep the v1
byte and metadata format when adjusting the harness.

All source mtimes and file and directory modes are fixed. Few-edits replaces
256 bytes at the midpoint of each of 64 evenly spaced files and advances those
files' mtimes by one day. It preserves the existing files and directories. A
scaled input uses the same edit density rounded down, with at least one edit.
The manifest records the exact regions and byte counts. `--files` limits the
file count and `--mib` limits per-file size for large-mixed.
The helper needs Python 3.11 or later. Paths are encoded as TOML basic strings.

The cache policy is `as-prepared`. Setup writes the source, and for few-edits the
seed reads it before the mutation. There is no residency preparation. The
first backup starts with an initialized empty repository and empty client cache.
The incremental has a seeded repository and client cache. Record the snapshot, index and pack file counts and
bytes before and after the measured backup. CLI initialization uses a
fresh repository and picks a random Rabin polynomial. Exact chunk boundaries
and pack counts for the large recipe can vary across iterations with identical
source bytes.

The build enables `bench-harness` and gives the measured worker an owned report
path. On Linux the worker reads its own `VmHWM` near exit. Brokkr's sidecar samples
the launched supervisor. The report includes source opens, chunks and bytes
emitted by the chunker, plus file reuse and data/tree counters from the archive
summary. Worker bytes read describe completed chunks. Logical source bytes are
reported separately. The archive timer ends before snapshot publication, while
the ranked Brokkr wall includes supervisor startup, worker exit and final status.

## Production pipeline

`brokkr bench pipeline` builds the feature-gated `hodd-bench` binary. It calls
the production archiver, data and tree packers, indexer and pack writers through
a synthetic `ReadSource` and a counting backend. The backend counts accepted
writes and drops their payloads. No filesystem source or repository participates.
The driver prepares a frozen xorshift64 byte template and uses a fixed Rabin
polynomial. The source copies from the shared template and inserts the file
number at each 4 KiB page, keeping chunks distinct across files. The recipe
cycles through its file size distribution, with sizes from 16 KiB to 8 MiB.
`--cycles 1` is a smoke size. Data pack targets and limits are 1 MiB. A pack can
exceed the target by the blob that triggers its save.

| Scenario | Workload |
|---|---|
| `steady` | Drive the source and writers without forced delay. |
| `slow-head` | Stall the first file's first read by the recipe's 50 ms. |
| `slow-sink` | Delay each data pack write by 50 ms. |
| `cancel` | Hold the first data pack write until the writer has one pack queued and a second sender entering or blocked in its send. Inject a backend failure at that point. The gate has a 10-second watchdog. |

The measured child reports internal archive wall from archiver construction to
return, after its scoped work and pack writers are joined. Brokkr ranks the
child's full wall, including template setup and report serialization. Cancel
records the injection time, cause-recording and stop-observation intervals,
stage join times, time to return, backlog at injection and edge work after the
request. The gate has to be reached to measure the requested cancellation
workload.

The shared instrumentation sink is enabled only by the pipeline driver. A
ticket follows each measured item from submission at the map input, through
the transform, to ordered yield and the downstream readahead handoff. Dropped
items release their tickets. File map item counts include tree delimiters. For
writers, submission includes a sender-held pack and the one-pack queue,
running covers pack write service, and completion and yield are adjacent after
backend return. Durations marked as joins refer to the file map scope,
compression map scope and pack writer joins respectively. Pariter refills its
input window before returning the next ordered item. That item can still count
as completed at the external yield edge while the newly admitted item finishes.
Consequently the completed-before-yield peak can exceed the configured window
by one. The cancel smoke run observed this on the two-reader file map.

Reported bytes cover plaintext compression inputs, encoded outputs,
file chunk-ID vector capacity at the map output, and pack payloads from actor
send through backend return. The combined peak is simultaneous across these
boundaries. It excludes the synthetic source template, allocations inside
transforms, codec scratch, pre-map readahead, the assembling pack before actor
send, and nodes accumulated in the tree consumer. During compression the
ticket accounts for the input up to the completion edge. This is retained
payload accounting at observed edges. The sink uses a shared mutex to update
occupancy and simultaneous high water. Use the same accounting on both
scheduler revisions and use CLI wall for the whole-command effect.

## Running and reading the measurements

Use runner flags before the bench name and workload parameters after it.

```sh
brokkr bench --test
brokkr bench --dry-run backup --files 128 --mode few-edits
brokkr bench backup --files 128 --mode few-edits
brokkr bench --dry-run pipeline --cycles 1 --scenario cancel
brokkr bench pipeline --cycles 1 --scenario cancel
brokkr results RUN_UUID
brokkr sidecar RUN_UUID --child N --samples
```

Take the full local first/small, first/large-mixed and few-edits/small baselines
with one iteration per cell. Interleave rounds on the same host and use matching
fixture limits and cache policy. Use repeats to estimate noise and report wall
along with file throughput, source read bytes, repository write bytes, worker RSS
or retained payload bytes, depending on the workload. For cancellation, report
the distribution of request-to-stop times from the record. Ranked child wall
includes work before injection.

For committed revisions, Brokkr builds the selected revisions in worktrees and
uses the live registry and scripts for both. Use run UUIDs to identify samples
and invocation IDs to locate paired rounds. See the local `brokkr man bench`,
`brokkr man bench-config` and `brokkr man results` topics. Iteration files expire
after the run. Brokkr stores the compact record and sidecar observations.

## Registry conventions

The registry is `brokkr.d/benches.toml`, using the layout from pbfhogg. Each
benchmark has one script at `benches/FAMILY/NAME.lua`, a description, version,
date and changelog. Change version and bind a new workload dimension when a
change invalidates historical comparisons. Declare parameter domains in the
registry. The Lua contract tests live in `benches/tests`. Brokkr captures
`HODD*` and `MALLOC*` environment settings and reserves the fixture JSON files.

## Later measurement work

Add explicitly warm and cold file-data cache arms when preparation can establish
source page residency close to launch. Record the client cache, repository
state and OS cache policy independently. Extend local timing to unthrottled
loopback REST and then a fixed-bandwidth, fixed-RTT arm. Record server resource
usage, request traffic and retries separately. Keep Windows worker working set,
private commit and VSS timing separate from Linux measurements.

Add phase markers, queue wait intervals, per-process CPU and allocation
profiling if needed to explain an observed effect. Pariter 0.6.0 can continue
pulling its readahead input after downstream disconnects. Report post-request
work before deciding whether that drain is significant. The encode helper
creates a zstd compressor per call. Measure its setup cost separately from a
scheduler change.
