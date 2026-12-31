# Benchmarking hodd

Compare the pariter baseline with the in-tree scheduler using the same fixtures,
worker counts, map windows, pack sizing and compression settings. Whole-command
wall captures the user-facing cost. Internal pipeline wall and edge counters
show where work accumulates.

A benchmark measures performance. It may refuse a run that did different work
from the requested workload, or a child that did not complete. The Lua contracts
exercise benchmark orchestration, reservations, timing selection and recording.

## Local backup

`brokkr bench backup` runs the real release `hodd backup --config ...` command.
Each iteration gets its own source, repository, client state and disposable
password. Preparation clones the repository fixture before measured wall.
The few-edits mode also performs a seed backup and rewrites the selected regions
before timing. Both backups use the same root and config. The script requires the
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
bytes before and after the measured backup. All clones share the initialized
repository's Rabin polynomial. Chunk boundaries are repeatable for a given
source recipe, while pack counts can still vary with the pipeline schedule.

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
writes and drops their payloads; the `unchanged` scenario keeps the index files. No filesystem source or repository participates.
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
harness default. Data pack targets and limits are 1 MiB. The default
`pipeline-v1` fixture is flat. The `nested-v1` fixture builds a tree per
file and uses fixed 4 KiB tree packs. The `budget-v1` fixture has production 128 MiB
data packs, fixed 1 MiB chunks, three long files side by side in the root and short ones
in directories of their own. The `long-nested-v1` fixture has files of 64 MiB, each in a
directory of its own. A pack can exceed the target by the
blob that triggers its save.

| Scenario | Workload |
|---|---|
| `steady` | Drive the source and writers without forced delay. |
| `slow-head` | Stall the first file's first read by the recipe's 50 ms. |
| `slow-sink` | Delay each data pack write by 50 ms. |
| `cancel` | Hold the first data pack write until the writer has one pack queued and a second sender entering or blocked in its send. Inject a backend failure at that point. The gate has a 10-second watchdog. |
| `stalled` | Hold a data pack write until the data packer is full, then a tree pack write until the tree packer is. Each gate checks the number of blobs and packs in every slot the payload budget counts, and fails the run on any other. Needs `budget-v1`. |
| `unchanged` | Archive the source twice, the second time over the index the first wrote, so every tree is skipped. Only the second archive is measured. |

The measured child reports internal archive wall from archiver construction to
return, after its scoped work and pack writers are joined. Brokkr ranks the
child's full wall, including template setup and report serialization. Cancel
records the injection time, cause-recording and stop-observation intervals,
stage join times, time to return, backlog at injection and edge work after the
request. The gate has to be reached to measure the requested cancellation
workload.

The stage measurements are an observer the pipeline driver attaches to its one archive. A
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

Since pipeline version 4 the reported bytes cover blobs from the packer's input on,
encoded outputs, the packs being assembled, pack payloads from actor send through
backend return, skipped trees retained for repair, and file chunk-ID vector capacity at
the map output. Earlier versions began at the compressor's input and left out the pack
being assembled and the retained trees, so their peaks are not comparable. The combined peak is simultaneous across these
boundaries. It excludes the synthetic source template, allocations inside
transforms, codec scratch, chunks a reader has not offered to the packer yet, and nodes
accumulated in the tree consumer. During compression the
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
pidfd or a Windows process handle can supply the exit notification. At that revision, the 100 ms polling interval added up to one interval of
exit-detection latency and quantized short-run wall.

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

## After the pariter replacement

Measured on 2026-12-12 on `bygg` with Brokkr `575de67b6`. The baseline is
`1bc6d9a8`. The replacement ran from the uncommitted working tree based on
`b4dd8049`. Omitting `--commit` builds the live checkout. Both sets used the
version 2 recipes, release profile, `bench-harness`, and the same worker
limits and map windows. All 70 working-tree cells completed.

```sh
brokkr bench --rounds 7 --versus mode backup --fixture small-v1 --mode first,few-edits
brokkr bench --rounds 7 --versus sample backup --fixture large-mixed-v1 --mode first --sample baseline,repeat
brokkr bench --rounds 7 --versus scenario pipeline --scenario steady,slow-head,slow-sink,cancel
brokkr bench --rounds 7 --versus sample pipeline --scenario steady --sample baseline,repeat
```

Tables compare medians over seven rounds. Brackets give [minimum, maximum].
Percent changes use the original measurements before rounding. The CLI reports
worker peak RSS. Only the synthetic pipeline measures retained payloads, and
only its cancel arm injects a failure and measures time to stop.

### Local backup

| Arm | Baseline wall (ms) | New wall (ms) | Change | Baseline worker peak RSS (MiB) | New worker peak RSS (MiB) | Change |
|---|---:|---:|---:|---:|---:|---:|
| Small first | 2384.300 | 2482.500 [2476.548, 2512.888] | +4.12% | 89.02 | 88.82 [76.28, 90.15] | -0.22% |
| Small few-edits | 690.591 | 679.606 [673.869, 682.169] | -1.59% | 26.51 | 26.39 [25.95, 28.26] | -0.43% |
| Large first | 2505.701 | 2481.740 [2479.674, 2573.079] | -0.96% | 243.96 | 243.28 [231.22, 300.26] | -0.28% |
| Large first repeat | 2510.387 | 2481.007 [2472.544, 2601.753] | -1.17% | 233.39 | 250.77 [236.10, 310.55] | +7.45% |

| Arm | Baseline archive (ms) | New archive (ms) | Change | Files/s | Source bytes read | Repository delta (bytes) |
|---|---:|---:|---:|---:|---:|---:|
| Small first | 2194.984 | 2237.350 [2223.781, 2278.708] | +1.93% | 26399 | 1073741824 | 248936375 [248935578, 248937124] |
| Small few-edits | 467.075 | 432.893 [406.072, 448.179] | -7.32% | 96432 | 1048576 | 3283642 [3283346, 3284175] |
| Large first | 2286.454 | 2271.024 [2240.336, 2333.845] | -0.67% | 3.22 | 2147483648 | 1075723746 [1075714414, 1075745944] |
| Large first repeat | 2279.004 | 2273.740 [2227.634, 2298.905] | -0.23% | 3.22 | 2147483648 | 1075722176 [1075693793, 1075795816] |

Small first took 98.200 ms longer at the CLI and 42.366 ms longer in the
archive. The CLI difference is close to one supervisor poll. Few-edits
archive time fell 34.182 ms. The two large arms stayed within 1.2% of
baseline wall. Their median paired repeat change was -0.05% [-3.58%, +4.85%].
Large repeat had a 7.45% higher median worker peak RSS, while large first
was nearly unchanged. The ranges overlap on both revisions.

All fourteen few-edits records across both revisions reused 65,472 files
and reported all 1,068 directories changed, with 1,068 tree blobs added.
This fixture also exercises tree rewrites. The generator sets old access
times. A separate file read on this ext4 `relatime` mount advanced `atime`
without changing `mtime` or `ctime`. Parent reuse copies content IDs and
retains the current node metadata, so access time changes alone can change
the serialized trees.

### Synthetic pipeline

| Arm | Baseline wall (ms) | New wall (ms) | Change | Baseline peak retained bytes | New peak retained bytes | Change |
|---|---:|---:|---:|---:|---:|---:|
| Steady | 5155.199 | 5387.436 [5278.713, 5460.671] | +4.50% | 10475083 | 7991445 [7991445, 8010606] | -23.71% |
| Slow-head | 5206.166 | 5393.487 [5295.283, 5508.065] | +3.60% | 10475083 | 7991445 [7991445, 8045800] | -23.71% |
| Slow-sink | 15891.650 | 16064.578 [15911.481, 16270.795] | +1.09% | 13190006 | 13190006 [11871182, 13190006] | +0.00% |
| Cancel | 23.657 | 17.481 [16.458, 19.498] | -26.11% | 11257989 | 7044393 [7044393, 7044393] | -37.43% |
| Steady noise, baseline | 5130.243 | 5321.257 [5272.088, 5337.559] | +3.72% | 10475083 | 8010555 [7991445, 8010638] | -23.53% |
| Steady noise, repeat | 5127.397 | 5311.873 [5283.971, 5392.927] | +3.60% | 10475083 | 7991445 [7991445, 7991445] | -23.71% |

| Arm | Baseline archive (ms) | New archive (ms) | Change | Data writer submissions |
|---|---:|---:|---:|---:|
| Steady | 5151.719 | 5384.174 [5275.598, 5456.234] | +4.51% | 2474 [2459, 2482] |
| Slow-head | 5203.202 | 5390.113 [5291.728, 5504.609] | +3.59% | 2470 [2461, 2478] |
| Slow-sink | 15888.610 | 16061.733 [15908.571, 16267.204] | +1.09% | 319 [316, 323] |
| Cancel | 20.646 | 14.481 [13.589, 16.719] | -29.86% | 3 [3, 3] |
| Steady noise, baseline | 5126.595 | 5318.378 [5268.544, 5333.898] | +3.74% | 2462 [2452, 2473] |
| Steady noise, repeat | 5123.683 | 5308.989 [5280.195, 5389.559] | +3.62% | 2468 [2462, 2477] |

Steady and slow-head processed 4,630 chunks each, slow-sink 577. Steady and
slow-head used 23.71% less peak retained payload with 4.50% and 3.60% longer
wall respectively. The two steady repeat arms had a median paired wall
change of +0.38% [-0.77%, +1.60%] and a median absolute change of 0.60%.
The slow-sink median peak was unchanged. The median write count rose from
317 to 319. At 50 ms each, those two writes account for about 100 ms of
the 173 ms wall difference.

All synthetic runs ended with zero retained payload bytes. On the working
tree, the peaks for completed items waiting for yield stayed within two file
slots, four data compression slots and one tree compression slot.

### Cancellation

| Cancel milestone | Baseline (ms) | New (ms) |
|---|---:|---:|
| Archive start to injection | 18.256 [17.950, 18.776] | 12.193 [11.747, 12.839] |
| Injection to cause recorded | 0.056 [0.051, 0.116] | 0.059 [0.046, 0.130] |
| Injection to stop observed | 0.123 [0.102, 0.163] | 0.107 [0.089, 0.271] |
| Injection to last stage join | 2.446 [1.976, 3.406] | 2.346 [0.989, 3.861] |
| Injection to archive return | 2.455 [1.986, 3.416] | 2.367 [1.009, 3.880] |

Every injection saw one pack being written, one queued and a third
submitted. No file, compression or writer work started after injection.
The file map submitted zero additional items in every run, down from two.
Data compression logged one more submission in rounds 2 and 6 and zero in
the others, down from one in every baseline run. A pull already in progress
can cross the submission edge before the stop check discards the item.

The file map peaked at two completed items waiting for yield in every
cancel run. The baseline peaked at three in some runs. The shorter cancel
wall mostly reflects reaching the injection point earlier. After injection,
median time to observe the stop fell by 0.016 ms and median time to return
fell by 0.088 ms. Both ranges widened.

### Working-tree runs

| Workload | Invocation | Release artifact |
|---|---|---|
| Small backup | `2e2854f5d65248f0b46208df34ad8426` | `47139270ad3465f97d1d3d55ae7725b4` |
| Large backup repeat | `9ec5c830b51d49a9bca5a3703af8c9b5` | `47139270ad3465f97d1d3d55ae7725b4` |
| Pipeline scenarios | `a865265543334d38a5572bc3de374909` | `efe6d29aa3287a246467330dca37aee7` |
| Steady pipeline repeat | `db1b581365c046d4b2de7e6a86279109` | `efe6d29aa3287a246467330dca37aee7` |

<details>
<summary>Measurements by round and working-tree run UUIDs</summary>

Each pair gives baseline / working tree for the same arm and round. The
two revisions ran separately. The baseline run UUIDs are in the preceding section.

| Arm | Round | Wall (ms) | Worker peak RSS (MiB) | Working-tree UUID |
|---|---:|---:|---:|---|
| Small first | 1 | 2371.070 / 2482.500 | 89.02 / 90.15 | `6ad35a74827f41a4a706e513a8ceb276` |
| Small first | 2 | 2384.300 / 2512.888 | 87.22 / 84.88 | `9baf369e0d9843bea50004bdeb351ca6` |
| Small first | 3 | 2481.060 / 2476.548 | 82.33 / 89.98 | `887a54334f09494ca05eca896d6c9752` |
| Small first | 4 | 2384.216 / 2483.459 | 80.73 / 77.25 | `fb13fc5f4fd948a9a3613540fe964cfa` |
| Small first | 5 | 2489.688 / 2482.214 | 91.52 / 88.82 | `fc2f343159b2419a9414ff74b621e4c0` |
| Small first | 6 | 2380.947 / 2480.955 | 90.07 / 89.99 | `573a909c51a542e9925f03af7a902534` |
| Small first | 7 | 2489.702 / 2482.706 | 92.51 / 76.28 | `50a3bbafbc204e77af62149740ce235f` |
| Small few-edits | 1 | 680.908 / 679.671 | 26.67 / 26.18 | `71d2647cc2ca468c9269ca17225a1832` |
| Small few-edits | 2 | 781.268 / 679.092 | 26.45 / 26.39 | `6b609b692c814fbba38d69569e01b3e6` |
| Small few-edits | 3 | 679.010 / 677.264 | 26.16 / 28.26 | `4b51353f3d5e4eadbc4e11f321662e21` |
| Small few-edits | 4 | 677.495 / 679.606 | 26.51 / 25.95 | `4855f4caf586442cb7e4cdec77f8186a` |
| Small few-edits | 5 | 782.748 / 680.397 | 28.03 / 26.17 | `0a29100de0eb4d52af92e66abc40e60c` |
| Small few-edits | 6 | 690.591 / 682.169 | 28.11 / 26.40 | `a9320f028fae40a5ae2fb2cccee09756` |
| Small few-edits | 7 | 789.112 / 673.869 | 26.27 / 28.07 | `445a1251932f4af1bed36b72e412b036` |
| Large first | 1 | 2504.159 / 2489.178 | 243.96 / 231.22 | `847ba02aae29493798400850f7698428` |
| Large first | 2 | 2505.701 / 2481.311 | 231.48 / 242.12 | `2ee78d888efa4309ba81f20c862841d8` |
| Large first | 3 | 2590.578 / 2481.740 | 270.59 / 286.43 | `3ac99726fb584b7da6a8a121c0652e88` |
| Large first | 4 | 2504.169 / 2482.237 | 229.99 / 236.76 | `428086ed40e24b8599397e82a163c0cb` |
| Large first | 5 | 2599.413 / 2479.674 | 278.72 / 263.44 | `37fb281a75174d1bb129868cba5b6123` |
| Large first | 6 | 2606.372 / 2481.714 | 226.09 / 243.28 | `2ad3f4555b5a40f29069f340fe2ef68c` |
| Large first | 7 | 2502.839 / 2573.079 | 264.80 / 300.26 | `b59516ab550546bd9cbbf0a18cd41786` |
| Large first repeat | 1 | 2597.908 / 2472.544 | 308.89 / 310.55 | `cd5e61e7d1c34cf7b689a37c347b5957` |
| Large first repeat | 2 | 2608.712 / 2601.753 | 233.39 / 244.53 | `855f7721bbf0445eb2922f9eb4a7b94e` |
| Large first repeat | 3 | 2508.774 / 2480.538 | 240.53 / 255.53 | `fb97e8689afd4c12ae2ae660327f190c` |
| Large first repeat | 4 | 2499.751 / 2482.681 | 239.87 / 309.32 | `1d4f014bf730415089a36e8ea62107f6` |
| Large first repeat | 5 | 2622.691 / 2473.951 | 224.25 / 250.77 | `0e9b586eed4d4bf5ac879c565aa8bac2` |
| Large first repeat | 6 | 2502.210 / 2481.142 | 222.21 / 236.10 | `a094ac8fafbe4a25b028f081443c6a26` |
| Large first repeat | 7 | 2510.387 / 2481.007 | 224.35 / 249.88 | `018783a9d6ff4c7f80854b916701ba48` |

| Arm | Round | Wall (ms) | Peak retained bytes | Stop observed (ms) | Working-tree UUID |
|---|---:|---:|---:|---:|---|
| Steady | 1 | 5120.904 / 5407.675 | 10475083 / 8010606 | - | `9ab8bedc4cda41d89ce20c9fdce85527` |
| Steady | 2 | 5138.245 / 5335.451 | 10475083 / 7991445 | - | `20b800282fb6448798f4bf3129d1084d` |
| Steady | 3 | 5155.199 / 5278.713 | 10475083 / 7991445 | - | `9fb49d167cfd48a296866e5483f2a9df` |
| Steady | 4 | 5183.859 / 5460.671 | 10475083 / 8010523 | - | `dccb5141ca16437a9421de80855586ad` |
| Steady | 5 | 5157.853 / 5283.986 | 10475083 / 7991445 | - | `cf459698906142078d5cb598dbe6522a` |
| Steady | 6 | 5200.632 / 5404.114 | 10475083 / 7991445 | - | `7ea8482b5019430e85b8bd07be4c933f` |
| Steady | 7 | 5104.249 / 5387.436 | 10551956 / 7991445 | - | `6af26f477d34462895589d0356d3db36` |
| Slow-head | 1 | 5206.166 / 5406.434 | 10475083 / 8045800 | - | `fc3a972bb8f7490cb8b14f170235400c` |
| Slow-head | 2 | 5242.888 / 5393.487 | 10551956 / 7991445 | - | `4aa89b49db2540f680db9fb1fbd4e2c4` |
| Slow-head | 3 | 5147.844 / 5508.065 | 10475083 / 7991445 | - | `691f2fe0f7e047ef91dcb36ffd33200e` |
| Slow-head | 4 | 5183.453 / 5295.283 | 10475083 / 7991445 | - | `c54ab111408049c59b1f31d21add8d44` |
| Slow-head | 5 | 5227.832 / 5379.297 | 10475083 / 7991445 | - | `63f0736ebfe947e4abbf02506a24308b` |
| Slow-head | 6 | 5172.346 / 5371.917 | 10475083 / 7991445 | - | `7f6844b8bd6343ed96d34f72ca621a1b` |
| Slow-head | 7 | 5330.698 / 5438.554 | 10551956 / 7991445 | - | `62db72bbbea44a7cbdb9a117c3e45d1d` |
| Slow-sink | 1 | 15843.220 / 16270.795 | 13190006 / 12572855 | - | `fcedb76648ce491499112460f54ce25a` |
| Slow-sink | 2 | 15891.650 / 16023.967 | 13190006 / 13190006 | - | `8238eb31ad8f4e2d9335fc883aad1d1b` |
| Slow-sink | 3 | 15989.431 / 16013.778 | 13190006 / 13190006 | - | `9813cd74695a4499b558f32e8cdc359e` |
| Slow-sink | 4 | 15891.061 / 16207.392 | 13190006 / 13190006 | - | `9cb8b8e9c4d34bc2bb8e325debe1dbd7` |
| Slow-sink | 5 | 16192.532 / 16228.522 | 13190006 / 11871182 | - | `30f8257ff78744a7a3f35f21a366f72a` |
| Slow-sink | 6 | 16042.870 / 15911.481 | 13190006 / 13190006 | - | `93ae657faf5743f8bb93bbe43783b8f8` |
| Slow-sink | 7 | 15644.391 / 16064.578 | 13190006 / 13190006 | - | `ec028922011b48328e3be888cdb37a6d` |
| Cancel | 1 | 22.949 / 17.481 | 11257989 / 7044393 | 0.123 / 0.107 | `aaf71c7ab7a44e038c8a6b8e74118159` |
| Cancel | 2 | 24.243 / 19.498 | 11257989 / 7044393 | 0.163 / 0.089 | `cd01f4858beb4af39b4be06a7863fc59` |
| Cancel | 3 | 23.686 / 17.049 | 11257989 / 7044393 | 0.102 / 0.271 | `d1ed8941c5624232bb5ed8dcc30bb51d` |
| Cancel | 4 | 23.351 / 16.611 | 11257900 / 7044393 | 0.138 / 0.094 | `90fd206dcc5649f8866378e9f6bc43ee` |
| Cancel | 5 | 23.657 / 17.575 | 11257989 / 7044393 | 0.111 / 0.145 | `badaaff49fee404db26d3aeace6fcc05` |
| Cancel | 6 | 23.179 / 19.209 | 11257900 / 7044393 | 0.104 / 0.113 | `d263289d309a4023bc2a93da6ae2535b` |
| Cancel | 7 | 24.138 / 16.458 | 11257900 / 7044393 | 0.135 / 0.107 | `91853678e31d46218d4b4373dd0203c0` |
| Steady noise, baseline | 1 | 5128.274 / 5321.257 | 10475083 / 8010555 | - | `07c205691737470f8d4b976a2363581a` |
| Steady noise, baseline | 2 | 5178.849 / 5275.925 | 10475083 / 7991445 | - | `af05d65dd9c34785a33233311aeb3b91` |
| Steady noise, baseline | 3 | 5117.976 / 5272.088 | 10475083 / 8010638 | - | `aa1dcef9c46c44349764eec3da3b202e` |
| Steady noise, baseline | 4 | 5130.243 / 5336.109 | 10551956 / 8010638 | - | `88370101a71240bf9621730aef7b57e7` |
| Steady noise, baseline | 5 | 5169.396 / 5324.842 | 10475083 / 8010606 | - | `473c715be23a4f7d838269e9a89c24e4` |
| Steady noise, baseline | 6 | 5134.380 / 5307.754 | 10475083 / 7991445 | - | `1e7b571fc6d4486e8ce9ee7265b11579` |
| Steady noise, baseline | 7 | 5125.200 / 5337.559 | 10475083 / 8010523 | - | `319d8290e69a4c0d9c298ecbda7995da` |
| Steady noise, repeat | 1 | 5172.221 / 5341.500 | 10551956 / 7991445 | - | `a6361ba516b146cda0d17f01cb5b7612` |
| Steady noise, repeat | 2 | 5187.574 / 5308.516 | 10475083 / 7991445 | - | `b7308db589b54b3d85a33781e0d2ea12` |
| Steady noise, repeat | 3 | 5117.307 / 5303.700 | 10475083 / 7991445 | - | `fee9fbdd9c8c426f8afd84f3ac93739c` |
| Steady noise, repeat | 4 | 5104.558 / 5316.161 | 10475083 / 7991445 | - | `68a2059afe884613b12a2eb7b7b0560a` |
| Steady noise, repeat | 5 | 5127.397 / 5283.971 | 10551956 / 7991445 | - | `523d3653b3a94d52a93425a8f1210080` |
| Steady noise, repeat | 6 | 5125.580 / 5392.927 | 10475083 / 7991445 | - | `9ad14141f3f04a709329d3b15b02d625` |
| Steady noise, repeat | 7 | 5130.129 / 5311.873 | 10475083 / 7991445 | - | `76779dd3ebb64a87838afb09b5ec96ed` |

</details>

## Fixed repository and nested pipeline fixtures

Backup version 3 binds `empty-v1` as a second input alongside the source
recipe. `benches/fixtures/empty-repo-v1.json` contains the config and key
created by one `hodd init` using the benchmark password. Preparation
materializes those bytes and the empty repository directories in each
iteration's scratch space. First backups start with empty indexes, packs and
snapshots. Few-edits runs seed their parent in the clone before timing. Both
start from the same Rabin polynomial across arms and rounds. Snapshot IDs,
pack grouping and encryption randomness may still vary.

Three interleaved large first-backup repeat rounds against the existing
scheduler completed in invocation `98ac4c4c5bd04dd295f87c5af5cf631b`.
All six measured children emitted 862 chunks from 2,147,483,648 source
bytes and wrote 32 packs. Pack payload totaled 1,075,682,400 to
1,075,682,418 bytes. The earlier random-polynomial repeat invocation had
a paired wall spread of -3.58% to +4.85%. With the fixed repository, the
three pairs were -0.46%, +0.62% and +0.50%. Median measured CLI wall was
2,482.285 ms for the baseline label and 2,494.613 ms for the repeat label.
These three rounds show the reproducible chunk counts and the observed
spread on this run.

Pipeline version 3 adds `nested-v1`. It keeps the flat fixture's file
contents, size distribution, polynomial and delay, and puts each file in a
leaf directory under a group of 16 leaves. Fixed 4 KiB tree packs give the
small synthetic trees enough writes to occupy the compressor and writer
during the walk. In baseline run `97e1d281c293404b95b242b78859e861`, it
compressed 1,634 trees and wrote 97 tree packs. Tree compression and tree
writer each reached one running item. The flat recipe stays available for
comparison with the historical measurements.

Brokkr refused `--hotpath` because the project has no Hotpath build
feature. The CPU and context-switch profiles used Perf, and Brokkr
`sidecar --compare` supplied process CPU, peak RSS and page-fault counts.
A separate 199 Hz steady CPU profile attributed about 36% of samples to
Rabin chunking and 22% to SHA-256. The compression scan accounted for
another 19%. In a context-switch profile sampled every 11 switches, about
97% of samples had a futex wait on the kernel stack. Frame recovery was
too shallow to assign those waits to specific pipeline edges. The
profiles establish that the compute work dominates CPU samples and that
most switches involve a blocked thread. They do not assign the historical
wall-time difference to any single edge. In a separate 16-cycle
user-task-clock profile, the two reader threads accounted for 180 samples
and the four compressors for 148, at 10 ms of on-CPU time per sample.
The readers were busier per worker, which motivated moving a slot from
compression to reading and chunking.

Over the seven historical flat steady rounds, median sampled CPU rose
from 1,683 to 1,702 jiffies while average cores in use fell from 3.30 to
3.21. Median minor faults rose from 563,179 to 716,337 and peak RSS fell
from 76,236 to 71,100 KiB. Wall grew more than CPU use, which is consistent
with less overlap along the archive's critical path.

An allocation-counting run interposed glibc `malloc`, `calloc` and
`realloc` over four flat cycles. The pariter run made 11,220 calls
requesting 3,323,332,607 bytes. The initial in-tree run made 11,261 calls
requesting 3,323,334,103 bytes. These counts cover the intercepted C
allocator entry points. Additional payload allocation is unlikely to
explain the regression. A separate full-size Perf sample recorded 76,294
context switches for pariter and 38,423 for the initial in-tree scheduler,
so an increase in total switches also fails to explain it.

The shared completion ring experiment let any available worker take the
next credit instead of pinning credits to workers. It retained the same
flat steady median peak of 7,991,445 bytes, but took 5.471 s versus 5.326 s
for steady and 5.548 s versus 5.378 s for slow-head. The median paired
changes were +2.05% and +3.45% respectively. Nested steady moved by -0.55%
paired and nested slow-head by -0.33%. The five alternating rounds are
invocation `1743abaa60b843bfa427d3a9a1ec276f`.

A reusable readahead slot that could deliver directly to a waiting
consumer left the flat steady median peak at 7,991,445 bytes. It did not
improve paired wall time over three rounds. The paired medians were +1.46%
for flat steady and +0.93% for nested steady in invocation
`dfc5817db6cc4d4896ed6d3d9de1d2ec`.

A shared completion channel with worker-owned credits removed the
per-item order announcement. The flat steady paired median moved by
-0.06% and slow-head by +0.78%. Nested steady and slow-head were +1.92%
and +1.07%, respectively. The five rounds are invocation
`a1450677aa4d4f9aa541cf9f15fa4c43`. None of these transport changes
recovered the flat steady regression.

### Rebalancing the data stages

The paired reference was `1540ad91`, the scheduler from `fffeca9` with
the version 3 fixtures. The 3-reader, 3-compressor experiment `60fda275`
moved one of the six data slots to the busier file stage. Three alternating
rounds with each fixture and scenario ran in invocation
`962de46f2b4747a1b8080998dbc23e54`. Both builds processed 4,630 chunks
and wrote 97 tree packs for each nested run.

| Fixture and scenario | Reference archive (s) | 3 readers / 3 compressors (s) | Median paired change | Reference peak payload (bytes) | Candidate peak payload (bytes) |
|---|---:|---:|---:|---:|---:|
| Flat steady | 5.302 | 4.480 | -15.44% | 7,991,445 | 7,779,447 |
| Flat slow-head | 5.397 | 4.585 | -15.05% | 7,991,445 | 7,779,447 |
| Nested steady | 6.903 | 6.619 | -3.38% | 6,691,879 | 6,691,806 |
| Nested slow-head | 6.857 | 6.630 | -2.98% | 6,692,082 | 6,691,806 |

All single-build figures are medians. The paired flat steady changes
ranged from -15.50% to -15.06%. Brokkr sidecar samples showed steady
CPU use rising from 3.20 to 3.69 cores while total CPU fell from 1,695 to
1,624 jiffies. The flat sampled peak RSS rose from 70,936 to 79,012 KiB
in steady and from 71,252 to 81,372 KiB in slow-head. For nested steady
and slow-head it fell from 72,648 to 70,884 KiB and from 69,840 to
67,468 KiB respectively. RSS includes the chunker buffers, codec scratch
and allocator pages outside retained payload accounting.

The 3-reader, 2-compressor variant `fae90cad` reduced the flat steady
median retained peak to 7,089,534 bytes and sampled RSS to 70,204 KiB
(reference 71,884 KiB). It ran flat steady in 5.217 s and slow-head in
5.308 s, with paired medians of -1.66% in both cases. Nested steady and
slow-head ran in 6.667 s and 6.742 s, with paired medians of -3.17% and
-1.64%. Those rounds are invocation `9b0901d381c347dcbb468292e22ea8ae`.
The 3-reader, 3-compressor split recovered the flat throughput, with
retained payload 25.7% below the historical pariter peak. It is the chosen
default on hosts with four or more logical cores.

### Reading on behind a long file

A file reader used to hold its place until its result was yielded in order, so directory
markers and short files behind a long file kept the other readers idle. Since pipeline
version 5 the readers leave their results in a window of 1,024 items and 16 MiB and go on.
Measured on 2026-12-31, on a host with 24 logical cores that other builds shared: scenario
steady, three iterations in one run for each arm, the two revisions one after the other and
not interleaved. The values are the fastest and slowest child wall. The reference is `9a972ea`.

| Fixture | Reference (s) | Window (s) | Runs |
|---|---:|---:|---|
| `long-nested-v1` | 6.8 to 7.1 | 2.7 to 2.8 | `4883ba01`, `16f8b627` |
| `nested-v1` | 9.0 to 9.1 | 5.3 to 5.3 | `13a736c1`, `26ca8cd0` |
| `pipeline-v1` | 5.8 to 5.8 | 5.2 to 5.3 | `3b568f36`, `d0504545` |

The number of items was reasoned, not measured: no fixture has reused files between the
long ones, which is where it matters.

## The payload budget against measured peaks

Every pipeline run evaluates the equation in `parallelism/budget.rs` for the largest blobs
and the pack target it saw, and fails if the pipeline held more. Measured on 2026-12-31 with
pipeline version 4, one run each, on a host with 24 logical cores that other builds shared.
Peak RSS is counted from the start of the measured archive.

| Fixture and scenario | Payload peak (bytes) | Budget of both packers (bytes) | Retained trees (bytes) | Peak pending index entries | Peak RSS (bytes) | Run |
|---|---:|---:|---:|---:|---:|---|
| `budget-v1` stalled | 412,131,440 | 422,518,822 | 0 | 1,424 | 450,879,488 | `77be5c9d` |
| `nested-v1` slow-sink | 14,372,218 | 39,602,688 | 0 | 783 | 94,109,696 | `f7b7d25c` |
| `nested-v1` slow-head | 6,314,993 | 45,993,974 | 0 | 6,264 | 87,216,128 | `0f9047e7` |
| `nested-v1` unchanged | 1,147,410 | 5,618,232 | 1,147,410 | 0 | 62,562,304 | `cc5c77e9` |

The stalled data packer held five blobs before the compressors, three compressed ones, one
handed on and three packs: 98% of its budget of 420,661,028 bytes. Peak RSS was 38.7 MB above
the payload. The nested runs stay further below because the budget takes every blob to be as
large as the largest one. A stalled first file adds no payload, since file results hold only
chunk IDs.

The set of admitted IDs is outside the payload. With 3.6 million random IDs a `BTreeSet`
took 53 bytes for each at rest and at its peak, a `HashSet` 38 at rest and 57 while it last
grew. Seventy thousand IDs later the hash set doubles its table. By its layout that takes
it to about 75 bytes for each ID at rest and 113 while growing.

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
profiling if needed to explain an observed effect. The encode helper
creates a zstd compressor per call. Measure its setup cost separately from a
scheduler change.
