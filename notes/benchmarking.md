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
The recipe lists three copies of the eight-size mix and defaults to 64 cycles.
The harness defaults slow-sink to eight cycles so the delayed writer still runs
for seconds without dominating each round. An explicit `--cycles` overrides
either default, and `--cycles 1` is a smoke size. The fixture is still a plain
JSON object with the same fields and types, so a second consumer can read it
without Lua. It must pass eight cycles explicitly to match the slow-sink
harness default. Data pack targets and limits are 1 MiB. A pack can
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
Use `--rounds 7 --versus sample` with `--sample baseline,repeat` to interleave
identical work. The label is stored as a parameter and never reaches the child.

## CLI smoke timing

The original first-backup smoke run `6e2265d8` ranked the measured CLI child
at 281.309 ms. Fixture generation, repository initialization and summarization
were separate child calls at 19.369, 178.330 and 17.623 ms respectively.
The worker archive took 10.288 ms. The few-edits smoke run `19f7caf5` took
281.118 ms with a 6.289 ms archive, and the large smoke run `c412ae42` took
282.163 ms with a 15.839 ms archive.

A Linux `strace -ff -ttt -T` of the pinned release binary backed up 128 files
directly to a preinitialized local repository in 281.306 ms from supervisor
exec to exit. The following intervals are from those syscall timestamps.

| Interval | Elapsed (ms) |
|---|---:|
| Supervisor exec to repository key-file open | 2.953 |
| Key-file open to state-binding log | 174.500 |
| State-binding log to worker exec | 1.069 |
| Worker exec to exit | 26.318 |
| Worker exit to supervisor observing it | 74.379 |
| Exit observed to supervisor exit | 2.087 |

The supervisor unlocks the repository with scrypt (N=131072, r=8, p=1).
The worker receives the master key and opens without another derivation.
The worker's archive took 22.829 ms under tracing. The first nonblocking
`waitid` found the worker still running. The supervisor slept for 100 ms,
resuming the remaining sleep after SIGCHLD, and then observed the exit.
A separate 16-file trace showed the same pattern with about 204 ms for
unlock and about 80 ms from worker exit to detection. The timing breakdown
places the fixed cost inside the CLI independently of the runner.

Keep the password unlock in whole-command timing. To remove avoidable exit
latency, make the supervisor wait on child-exit notification with an interrupt
and deadline wakeup, while continuing to drain worker messages. Preserve the
exit-before-reap ordering used to clean up the worker process group. A Linux
pidfd or a Windows process handle can supply the exit notification. The
100 ms polling interval currently adds up to one interval of exit-detection
latency and quantizes short-run wall.

## Baseline

Measured on 2026-12-12 on `bygg`, an AMD Ryzen 9 9950X3D2 with 16 cores,
32 threads, 30 GiB of RAM, Linux 7.3.8-x64v3-xanmod1 and a local NVMe ext4
filesystem. The CPU governor was `performance`. Brokkr was `575de67b6`.
The measured binaries came from the clean worktree of the commit below,
with the release profile and `bench-harness`. The registry, Lua and JSON
inputs came from the live checkout at bench version 2.

```sh
rev=1bc6d9a8af7842a09fbee7517fc458475485ff33d46a0bece4bff75bf680353a
brokkr bench --commit "$rev" --rounds 7 --versus mode backup --fixture small-v1 --mode first,few-edits
brokkr bench --commit "$rev" --rounds 7 --versus sample backup --fixture large-mixed-v1 --mode first --sample baseline,repeat
brokkr bench --commit "$rev" --rounds 7 --versus scenario pipeline --scenario steady,slow-head,slow-sink,cancel
brokkr bench --commit "$rev" --rounds 7 --versus sample pipeline --scenario steady --sample baseline,repeat
```

Each arm ran once per round, with the order reversed in alternating rounds.
All 70 cells completed. The large-backup invocation waited for the global
Brokkr lock before starting, so that queued work did not overlap its rounds.
Two-second host samples starting at the end of the small-backup invocation
showed a maximum one-minute load average of 2.42 on 32 logical CPUs. They
showed no sustained external load that warranted rerunning a cell.
The backup fixtures already specified the intended sizes, so these runs simply
drop the smoke limits. Small first and few-edits both walk 65,536 files of 16 KiB.
Few-edits does about 0.47 s of archive work at that size because it reuses the
other 65,472 files and reads only 1 MiB. Keep that short end-to-end result
alongside its archive time when comparing schedulers.

### Local backup

Values are medians [minimum, maximum]. Wall ranks the CLI child. Worker RSS
is the worker's own high-water mark. Throughput counts files traversed,
including reused files. Repository delta sums pack, index and snapshot bytes.

| Arm | CLI wall (ms) | Archive (ms) | Worker RSS (MiB) | Files/s | Source bytes read | Repository delta (bytes) |
|---|---:|---:|---:|---:|---:|---:|
| Small first | 2384.300 [2371.070, 2489.702] | 2194.984 [2173.224, 2264.322] | 89.02 [80.73, 92.51] | 27486 | 1073741824 | 248939406 [248938569, 248939955] |
| Small few-edits | 690.591 [677.495, 789.112] | 467.075 [426.974, 488.310] | 26.51 [26.16, 28.11] | 94898 | 1048576 | 3287058 [3286773, 3287540] |
| Large first | 2505.701 [2502.839, 2606.372] | 2286.454 [2270.533, 2353.845] | 243.96 [226.09, 278.72] | 3.19 | 2147483648 | 1075731350 [1075653140, 1075753837] |
| Large first repeat | 2510.387 [2499.751, 2622.691] | 2279.004 [2229.889, 2333.578] | 233.39 [222.21, 308.89] | 3.19 | 2147483648 | 1075731737 [1075701287, 1075747919] |

For large first, the median paired repeat change was +0.30% [-4.00%, +4.11%].
The median absolute paired change was 3.16%. The CLI samples cluster roughly
one 100 ms supervisor poll apart. Fresh repositories also choose separate
Rabin polynomials, so chunk boundaries, archive time and write sizes can vary
across otherwise identical arms.

### Synthetic pipeline

Steady and slow-head process 1,536 files and 4,646,240,256 source bytes.
Slow-sink processes 192 files and 580,780,032 bytes. Compare each scenario
with its own baseline because their file counts and delays differ.
Cancel uses the full input recipe but stops at the first backlogged writer,
so it remains a millisecond-scale probe.

The fixture exercises both file readers, all four data compressors and the
single data writer. Slow-sink reaches two sends waiting to start (one queued
pack and a sender-held pack). The peaks and item totals show that these
stages fill and repeat work. The records contain no occupancy time series.
The synthetic source is flat. It produces two tree compression items and
one tree pack on successful runs regardless of how many times the size mix
repeats. This committed driver cannot establish steady tree-stage occupancy
by scaling the recipe. The tree counters here describe finalization.

| Arm | Child wall (ms) | Archive (ms) | Peak retained bytes | Data writer submissions |
|---|---:|---:|---:|---:|
| Steady | 5155.199 [5104.249, 5200.632] | 5151.719 [5100.988, 5197.675] | 10475083 [10475083, 10551956] | 2465 [2456, 2470] |
| Slow-head | 5206.166 [5147.844, 5330.698] | 5203.202 [5144.792, 5327.257] | 10475083 [10475083, 10551956] | 2469 [2463, 2482] |
| Slow-sink | 15891.650 [15644.391, 16192.532] | 15888.610 [15640.501, 16188.833] | 13190006 [13190006, 13190006] | 317 [312, 323] |
| Cancel | 23.657 [22.949, 24.243] | 20.646 [20.405, 21.673] | 11257989 [11257900, 11257989] | 3 [3, 3] |
| Steady noise run, baseline | 5130.243 [5117.976, 5178.849] | 5126.595 [5093.889, 5175.793] | 10475083 [10475083, 10551956] | 2470 [2455, 2486] |
| Steady noise run, repeat | 5127.397 [5104.558, 5187.574] | 5123.683 [5101.258, 5183.950] | 10475083 [10475083, 10551956] | 2469 [2454, 2471] |

For steady, the median paired repeat change was -0.01% [-0.81%, +0.86%].
The median absolute paired change was 0.17%.

The full steady and slow-head runs always emitted 4,630 chunks. Pack counts
still varied. The two file readers submit chunks to the packer as they read,
so a fixed Rabin polynomial stabilizes file chunking while concurrent
submissions can change pack boundaries. At 50 ms per write, the slow-sink
spread covers eleven writes, which accounts for most of its wall spread.

| Cancel milestone | Median [minimum, maximum] (ms) |
|---|---:|
| Archive start to injection | 18.256 [17.950, 18.776] |
| Injection to cause recorded | 0.056 [0.051, 0.116] |
| Injection to stop observed | 0.123 [0.102, 0.163] |
| Injection to last stage join | 2.446 [1.976, 3.406] |
| Injection to archive return | 2.455 [1.986, 3.416] |

Each injection saw one writer running and two sends waiting to start.
After injection the file map submitted two more items and data compression
submitted one. No additional data writer service started.

### Run UUIDs by round

Use `brokkr results --invocation ID` to review the interleaving and
`brokkr results UUID --json` for individual records.

Small backup invocation `39fd587cc27f42d09d8a75241c673172`.

| Round | first | few-edits |
|---:|---|---|
| 1 | `30c7166fd1614ce9980bbe4051bc0990` | `aa694790cd8248dbb6d370c0c19bfa61` |
| 2 | `7c062e5725784d81b7b6dd63bdf3da7d` | `f332e9f8aa9e4129a821dcfa0409fdc6` |
| 3 | `250920e2a1554ecc92abae63cb224f23` | `8c39a6ed4e4b4c29b9aa7e5ad7a91816` |
| 4 | `f262fcc6e12943faa6016990dafeedf1` | `352498bda5c142e68389d42930a57361` |
| 5 | `d15416e63eb745eebc10b4a0320d262b` | `88550748f08b4a3ea9e809df4ec241b3` |
| 6 | `53388e8f154d4fa3ab3a0b2ec2eb1546` | `10322fac843344cbaf8e3094ebe42cb1` |
| 7 | `ba8c806abfd3492685ca124557fdb0fb` | `6eeaf4b9a16d407ca1fe6b6c02949295` |

Large backup repeat invocation `fb6cdc3a082f4ac8ab0db9e82a44e3f4`.

| Round | baseline | repeat |
|---:|---|---|
| 1 | `fc81b540c7554a8db2c0d1cb4c14318a` | `74a49bdd192c4855a92bc14cda32f02d` |
| 2 | `faa11e1d904747598697d3548e3172cd` | `34729a8db690482eb8796a5dafe151eb` |
| 3 | `36e24e00a1704b6493a6a899faeba1cb` | `c05fe7f9b85c4d5982be14f81bd48882` |
| 4 | `63ab946d677a4bddbeb46a9008021062` | `11135f271a204a3697b6912edcfbed95` |
| 5 | `e5c8b821775340498071b1461171a93d` | `41c8dffc4d914ac1bff4f879fef74a2f` |
| 6 | `1bd62f1132484e14a83a100c32d30dbd` | `e7aeac73fa56488eba51800affab3ed8` |
| 7 | `e83e246f0acb48f5957d1e7ee514b329` | `bf1a3e35d2804eb686418dd98ecde04a` |

Pipeline scenarios invocation `2af718a9458b41db9069c345803ebce7`.

| Round | steady | slow-head | slow-sink | cancel |
|---:|---|---|---|---|
| 1 | `c64a2062bad94176a77c9a364599dea4` | `a46768293cab47e6b75b66ce958d64b3` | `d370acb634d44f03893fe0abe4bdc212` | `f30b2cafced04b41877f5503077cff7c` |
| 2 | `4ab75e9ed2624408adc63715a79fe5da` | `ec97fcf62e6944fa92d29fb95ed20c8b` | `12c540f9572243c7a1a56964a084973b` | `d5d61dc11f2f47e88f25c61bc338b8f8` |
| 3 | `ae4065eb80fe4644acb9149ab51dfde2` | `69c70806ed1a468c8fa3a1e2abec1bd5` | `c8d5425bd3424242b83d3a6187b36c79` | `bbe055187a9c49be945577b08e5f7d87` |
| 4 | `3c28978eac5e486ebd39e457c214d9bf` | `f813dffa55834e65b10eed9a95973dc8` | `160181c8cd914003929d53452712e26c` | `97726b397d0e4d118c7a5a4ed091582e` |
| 5 | `fea14ccbad394ee880f3dcc61ceef9e7` | `d252ec1330894aa48cb3e4f3c39b0007` | `a8ac88470cc942eabf4e68b94a8b5b21` | `a0bacde51c864ed99238384b55d561d2` |
| 6 | `47fe857c6828452090cac12efb42a187` | `bf49b7f4c69741159bb5a7c841dd5c50` | `bd4e3b13fa7c4c0487cd1c8de61d0202` | `93234f0803ea4216b8921fa87d6a6ecf` |
| 7 | `2e9b7b3d7bd946188b73958eb6932fbf` | `ffcc8392f90f48e09ef69a7d8a73a1e4` | `8dc4f252b40c4cae9ca25774003b45a5` | `732fa6726bf347efb19db303512a7124` |

Steady pipeline repeat invocation `bb2f5f9ddfb84932a8d527b58783e2d1`.

| Round | baseline | repeat |
|---:|---|---|
| 1 | `9dd9109bd1ab4b9b8d966daf66d4a8c8` | `935da6c073524cd7980bb97e4f03f22b` |
| 2 | `2199573bcb9941aaa480898ddd35fd41` | `7a50f2ea216b46a3ab96a75b4415f47b` |
| 3 | `78cdf423499049ef8282a7dfe7858b37` | `c4248e49f24c420fa49fc562ee75f554` |
| 4 | `9f5b6f6dce454b9aa5adcd34b008153e` | `ae0ab20a1a7747c8b18d8f910cfab259` |
| 5 | `569a2ffa3b1b4605b0581750637c742a` | `6d53d4a92b8f4b91b97d9666e2c50750` |
| 6 | `08ea6609e83f4d6baf4d2f8af4951a05` | `6b0efa136f5c4202afc318cb5cf4da7d` |
| 7 | `571ae7ccc7fa444daa3aee4b548fa6fd` | `958d26e84dc940c9955b52ac1fba7e5d` |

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
