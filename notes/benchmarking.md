# Benchmarking hodd

Land the benchmark harness and its measurement contract while hodd still uses pariter. Use that commit as the baseline. Compare the replacement at the same worker counts, buffer policy, compression settings and repository configuration before tuning any of them. Use clean whole-command runs to judge the user-visible effect and a controlled pipeline workload to explain it. Report wall time, work completed, throughput, worker peak memory and retained pipeline bytes together.

## Workloads and what they tell us

| Workload | What it exercises | Primary readout |
|---|---|---|
| First local backup, small files | Enumeration, excludes, stat/open, ordering, serial tree assembly, tree packing | Wall, entries/s, files opened, data/tree blobs, worker RSS |
| First local backup, large mixed files | File readers, chunking and hashing, data compression/encryption, ordered delivery and pack writes | Wall, read MiB/s, new stored MiB/s, CPU seconds, pipeline high-water bytes |
| First loopback REST backup, same large files | HTTP request and body costs, retries, pack writer backpressure | Wall, stored MiB/s, requests/bytes/retries, writer waits |
| Same REST case with a fixed low bandwidth and RTT | Link-limited operation and queues under sustained pressure | Wall, goodput, peak retained bytes, blocked time, pack POST latency |
| Incremental with few changes, seeded parent | Repository open and index load, parent lookup, metadata reuse, tree reuse and changed file processing | Wall, entries/s, reused/opened files, actual source bytes read, new data/tree/index bytes |
| Incremental with no changes, seeded parent | Fixed costs and metadata path for a common scheduled run | Wall, entries/s, index/tree GETs, source opens, snapshot disposition |
| Ordered pipeline with a slow head or slow writer | Completed work waiting behind earlier work and memory held under backpressure | Wall, ordered output, in-flight item and byte maxima, head/admission/send waits |
| Cancel at a gated pipeline boundary | Stop latency under backlog, scope joins and unfinished writes | Request-to-observed-stop, request-to-last-join, discarded work, snapshot disposition |

Start with release builds, default repository compression/verification and fixed logging. Use unthrottled fast storage with warm source data for the CPU-oriented large-file case. Check CPU consumption and stage waits before calling it compression-bound. For a controlled link-limited case, use an owned rate-limiting proxy on loopback with recorded bandwidth, RTT and connection policy. For example, try 100 Mbit/s aggregate and 5 ms RTT, then confirm the pack payload approaches the cap and upstream stalls rise. Use high-entropy input as a separate arm if the mixed corpus compresses too well to sustain pressure. Unshaped localhost measures HTTP overhead and local storage. A Windows client to a dedicated NAS is a separate deployment-shaped workload with its own host and network record.

Measure bytes and rates with explicit denominators. Report logical source size for context, actual bytes read for scanner throughput, new unique plaintext bytes offered to compression, and physical packed/repository bytes written. Stored payload bytes per second and on-wire bytes per second answer different questions when retrying. Break stored bytes down by data, trees, indexes and snapshots. Report skipped files and blobs, dedup hits and compression ratio with the rate. Use entries/s and wall for unchanged incrementals. Dividing the logical size by wall in an incremental can hide the amount of I/O avoided.

### Stages and memory

- Supervisor and worker startup, repository probe/open, listing/parent selection, index load, source walk, packer drain, index finalize and snapshot publish need coarse spans. Report supervisor launch-to-exit as the command wall. The snapshot's current summary stamps its end before saving the snapshot. Include worker exit/reap, final status and any VSS/hook cleanup in the command wall where enabled.
- During the walk, count source entries before and after excluding, files reused from the parent, file opens and bytes read, chunks cut and unique bytes offered to data packing. Time read/chunk/hash, tree assembly/serialization, compression/encryption/optional write verification, pack assembly and backend writes where they happen. Parallel stage totals are summed worker times and can overlap each other. Use a measured stage span for elapsed time and OS CPU ticks for process CPU time.
- `archiver.rs` uses a scoped ordered file map followed by readahead. `blob/packer.rs` uses ordered compression in each data/tree packer, with readahead on both sides and around the early dedup check. `parallelism.rs` caps file readers at 2, data compressors at 4 and tree compressors at 1, with each map buffer set to its worker count. Metadata reads are capped at 4 per enumeration. Log effective counts and affinity. Include the two pack writers, each with a one-pack queue, when accounting for memory and backpressure.
- Track submitted, running, completed-but-not-yielded and queued items, plus retained bytes at each owner from input through output and the writing pack. Include sender-held items on rendezvous channels, shared `Bytes` backing storage, compressed buffers, codec scratch, pack assembly, queued/in-flight packs, file chunk-ID vectors and tree state where feasible. Count allocation capacity where accessible, name the accounting boundary, and count shared backing storage once in a combined total. Track a simultaneous high water for the combined pipeline. Summing individual peaks gives a different number. Record admission blocking, ordered head wait, downstream send wait and writer service separately. Define whether a timer includes the fast path and keep that definition across engines.
- Take process memory from the actual worker as well as the supervisor. Brokkr samples the PID it launched. An ordinary `hodd backup` sidecar therefore observes the supervisor and misses worker RSS. Have a Linux worker report `VmHWM` near normal exit, or reap it with resource accounting, and record peak worker RSS plus sampled peak anonymous RSS in a diagnostic run. Capture process-tree peak with synchronized sampling or a dedicated cgroup if needed, naming its scope and memory definition. Avoid adding process peaks sampled at different times. Measure rest-server resource usage separately. On Windows record peak working set and private commit for the worker, and use phase timings and process I/O counters. Keep Windows measurements separate from Linux `/proc` data.
- Sidecar samples normally come every 100 ms for the launched PID. Read `rss`, `hwm`, `anon`, CPU ticks, thread count, faults, context switches and syscall/block-layer I/O. Sample maxima can miss a final spike. `VmHWM` and explicit retained-byte counters cover different scopes. Allocation count and cumulative churn from `--alloc` diagnose allocator work. They do not measure retained bytes, RSS or every allocation made outside the tracked allocator.

### Cancellation

Measure repository failure cancellation and supervisor interruption as separate workloads. In a direct repository harness, gate a slow consumer or mock backend at a named pack write after proving that queues have filled, then inject a deterministic backend failure that reaches the real `Cancel` path. Also exercise cancellation while the ordered head is stalled. Use barriers or bounded gates, with the stall length fixed and disclosed where relevant. Timestamp injection, first recorded cause, last new admission, last writer exit/join and repository call return. Record remaining backlog and extra work after the request. Require the expected cause, no new snapshot, released threads and clean follow-up access. Already written packs may remain. The expected error is a successful observation if those conditions hold.

In the CLI case, deliver Ctrl-C or trigger the supervisor's production worker deadline at a worker-ready barrier. Time from delivery/deadline to confirmed worker exit and separately to supervisor exit/status completion. This measures containment and cleanup, including VSS abort on a later Windows run. The supervisor can kill the worker, so this result cannot establish cooperative join latency. Brokkr `stop_at` is useful for a separate phase cut. It stops on observing a process-stream marker and normally kills the group, with a TERM grace for profiled calls. Neither that nor a brokkr deadline measures hodd cancellation. Store cancellation latency distributions from explicit timestamps over single-iteration cells, including median and slowest/p95 with enough observations. Brokkr ranks its selected wall, so it cannot rank an internal cancellation interval automatically.

## Reproducible inputs

Use a versioned, standalone generator or immutable recipe interpreter outside the measured call. Freeze byte generation across versions, including the PRNG algorithm, endian encoding, seed derivation per file/block and traversal of the generation plan. Generate regular dense files with portable names. Record counts by size, directory fanout/depth, logical bytes, content digest, baseline metadata and mutation plan. Set mtimes to fixed representable values with a deliberate, well-separated changed mtime. Preserve unchanged paths, metadata and file identities within a seeded iteration. Reset to a new iteration tree for each sample. Verify the intended parent and actual files read on incrementals. Include a rename/remove/add case later, separate from the initial few-edits case.

| Recipe | Proposed initial size and content |
|---|---|
| `small-v1` | 65,536 files at 16 KiB in a two-level tree, 1 GiB total, mixed text/unique bytes and a deterministic set of duplicate files. Include nested and flat variants later. |
| `large-mixed-v1` | 8 files at 256 MiB, 2 GiB total, unique generated mixed-entropy windows. Combine record-like text and per-block random fields; verify the achieved stored/plaintext ratio. |
| `large-entropy-v1` | Same file distribution, per-block deterministic pseudorandom content; models pre-compressed or encrypted payloads. |
| `pipeline-v1` | Fixed chunk-size distribution including a small tail and occasional near-limit allocations. Use a deterministic slow first item plus fast followers, separately a slow pack sink. Scale bytes independently of work-item count. |
| `small-v1` edits | After seeding, rewrite fixed regions in 64 predetermined files, keep lengths, advance their mtimes, and record exact changed and reread bytes. No-change uses the same seed and no edits. |

Calibrate sizes once so measured cells last at least several seconds and each relevant stage reaches steady occupancy. Keep sizing identical across the pair. Add separate duplicate-heavy and all-zero cases only when investigating dedup or the zero-chunk fast path. Repeating the same block in every file can measure dedup while appearing to exercise compression. Add a realistic de-identified size/entropy shape and Windows attributes, long paths, exclusions and ACLs as separate fixtures when those paths matter.

Bind the recipe as a `[data]` regular file (`file` and optional `xxhash`) so brokkr reserves it and hashes it into the comparison key. Record generator version/digest and a generated content/metadata manifest. Prefer an external frozen generator or verify outputs against the same fixture contract on both commits if the harness generates them. Alternatively bind an immutable host dataset with `[HOSTNAME.datasets.NAME]`, `path`, `tree_digest = "v1"` and the real `xxh128` from `brokkr env --hash`. Directory v1 pins cover regular file contents and paths including directories, refuse symlinks, special files and mount crossings, and require Linux `openat2`/procfs. Pins omit timestamps, permissions, ownership and hard-link relationships, so a separate manifest still matters. Large trees can hit brokkr's inspection limits. Copy immutable inputs to iteration-owned storage before mutating them.

Keep three independent cache facts in each result. Record repository state (empty or seeded, number of snapshots/index files), hodd's own cache (empty or seeded), and OS cache policy for source and repository. The first-backup cold cell means an initialized empty repository, empty client cache and deliberately cold source data. The warm CPU cell keeps repository state the same and explicitly warms source data. For a bound, writable regular file, brokkr `cold`/`warm` does preparation before measured child launch and verifies page residency with `mincore`. It cannot do this to a directory or a staged output. For trees, have an untimed helper sync dirty source files, advise their pages out or read them in and verify residency per file close to launch. Record coverage and fail an explicitly cold arm if it fails. This is file-data cache control. Directory metadata and server caches have independent policies. If full tree control is unavailable, label the arm `as-prepared` and record the setup order. Keep the primary incremental cache state fixed and add cold-client-cache and large existing-index arms later.

## Repository and command setup

Use an owned scratch directory per iteration for source, state/cache, password, local repository and logs. Generate TOML with a serializer so absolute paths are quoted correctly. A local repository URL is `local:<absolute-path>`. Initialize it with `hodd init --config <config>`. Use a disposable plain password file and fixed `[repository] host`, `[backup] paths`, `state-dir`, `vss = "off"` and no hooks. The measured invocation is `hodd backup --config <config>`. For incrementals, run one real seed backup with the same config and root paths in an unmeasured child, then apply the mutation before preparing the requested cache state. Use the same seed procedure on both commits and check equivalent repository/index shape and reuse. If a candidate changes the seed layout materially, repeat with a canonical repository fixture generated once and cloned outside timing, or report the experiment as a combined seed-and-incremental layout effect. Keep one client state directory per repository ID.

Use the approach in `crates/hodd/tests/rest_server.rs` for the REST fixture. `scripts/interop-versions.env` pins rest-server 0.15.0 and restic 0.20.0 in this checkout. `scripts/fetch-interop-bins.sh` provisions them when needed. A session driver can start the pinned `interop-bin/rest-server_0.15.0_linux_amd64/rest-server` with `--append-only --no-auth --listen 127.0.0.1:0 --path <owned-dir>`. Parse the logged bound address, check readiness with a bounded wait, and use `rest:http://<address>/<unique-repo>/`. Bind to loopback and use synthetic contents. Keep the server alive outside the brokkr calls across the comparison, with a fresh namespace per sample and owned cleanup after the invocation, including on failures. Brokkr's Lua child calls are synchronous and enforce borrow release. Starting a detached service in an unmeasured setup call would work against that lifecycle. Pin or record the server executable digest, flags, backing device, network profile and initial cache policy explicitly when an external session driver owns it. Each measured call is still the actual hodd CLI. If append-only rejects a fixture wipe over HTTP, remove the owned on-disk session tree after the server has stopped.

Use hodd init for the CLI suite with one pinned format and option set, or provision through stock restic consistently if the goal is to hold initialization independent of the hodd revision. Keep repository startup, init, dataset generation, seed, mutation, readiness and verification outside measured wall. Keep repository open, index load, writes and snapshot commit inside it. Local and loopback results describe the chosen disk and its page cache. Record source/repo device placement, dirty/writeback, server sync behavior and any contention. Only add a separately defined durability timing if the run measures the required persistence boundary.

Reject runs with unexpected errors, warnings, snapshot/parent disposition, source work counts or retries inconsistent with the workload. Separate full correctness certification from timing. For each commit and fixture family, use stock restic `check` and restore a representative snapshot, and compare file contents and relevant metadata against the manifest. Compare logical output and repository work counts across commits. Encrypted repository bytes, run tags and snapshot IDs can vary. A gain caused by backing up less data is a different result. Keep verification from warming the next sample's source or using the sampler's disk during a measured child.

## Brokkr implementation sketches

The configuration and code below are proposed interfaces. Paths, helpers, features and output fields need implementation before running them. The main suite uses Lua script benches and one measured child per iteration. It can start with local/as-prepared cells before the cache and REST helpers land.

```toml
# brokkr.toml, paths relative to this file
bench_scripts = "benches"
bench_lib = "benches/lib"
bench_tests = "benches/tests"

[data.backup_fixtures.small-v1]
file = "benches/fixtures/small-v1.json"

[data.backup_fixtures.large-mixed-v1]
file = "benches/fixtures/large-mixed-v1.json"

[data.pipeline_fixtures.pipeline-v1]
file = "benches/fixtures/pipeline-v1.json"

[bench.backup]
script_file = "benches/backup.lua"
target = "hodd"
profile = "release"
version = 1
iterations = 1
deadline = 900
params.fixture = { from = "data.backup_fixtures", required = true }
params.mode = { choices = ["first", "few-edits", "unchanged"], default = "first" }
params.backend = { choices = ["local", "rest", "rest-shaped"], default = "local" }
params.cache = { choices = ["as-prepared", "warm", "cold"], default = "as-prepared" }

[bench.pipeline]
script_file = "benches/pipeline.lua"
target = "hodd-bench"
profile = "release"
version = 1
iterations = 1
deadline = 120
features = ["bench-harness"]
# Add these two package features when the profiling integration lands.
hotpath_features = ["hotpath"]
alloc_features = ["hotpath-alloc"]
params.fixture = { from = "data.pipeline_fixtures", default = "pipeline-v1" }
params.scenario = { choices = ["steady", "slow-head", "slow-sink", "cancel"], default = "steady" }
```

```lua
-- benches/backup.lua
local fixture_tool = "benches/bin/hodd-fixture" -- proposed frozen executable helper

function bench(p)
    local work = scratch("case")
    local cfg = output("hodd.toml")
    binary_with({program = fixture_tool}, "prepare", p.fixture.file,
        work, cfg, p.backend):ok()
    binary_with({writes = {work}, reads = {cfg}}, "init", "--config", cfg):ok()
    if p.mode ~= "first" then
        binary_with({writes = {work}, reads = {cfg}}, "backup", "--config", cfg):ok()
        binary_with({program = fixture_tool}, "mutate", p.fixture.file, work, p.mode):ok()
    end
    binary_with({program = fixture_tool}, "cache", work, p.cache):ok()
    binary_with({measured = true, reads = {cfg}, writes = {work}},
        "backup", "--config", cfg):ok()
    local metrics = binary_with({program = fixture_tool, reads = {work}},
        "summarize", work, p.mode):ok()
    record.backup = json.decode(read(metrics.stdout_file))
    -- The helper checks expected status, work counts, and parent/snapshot disposition.
end
```

The fixture helper owns stage layout and chooses a fresh remote namespace through the session configuration for REST arms. The summary helper returns a compact versioned JSON object with status, source and repository counters, worker RSS and fixture provenance. Use synthetic credentials and keep key material out of records and argv. Pass explicit `reads`/`writes` when a config hides the real path or an output handle is read. Brokkr sees the iteration directory ownership and the declared input reservations. The session driver owns remote namespace isolation. Validate cross-param rules in `validate(params, keys)` and check for the external helper and REST session in `preflight`, which runs before building. Recheck readiness and prepare state inside `bench()`. Contract-test argv/reservations, selection of seed/setup calls, result records, failure paths and cancellation verdicts with brokkr's Lua fixtures.

```lua
-- benches/pipeline.lua
function bench(p)
    local report = output("pipeline.json")
    binary_with({measured = true, hotpath = "pipeline"},
        "pipeline", "--fixture", p.fixture.file,
        "--scenario", p.scenario, "--report", report):ok()
    record.pipeline = json.decode(read(report))
end
```

```rust
// Sketch of the proposed hodd-bench entry point; names below are interfaces to add.
fn pipeline(args: PipelineArgs) -> Result<()> {
    let fixture = PipelineFixture::load(&args.fixture)?;
    let mut run = fixture.prepare(args.scenario)?;
    let start = Instant::now();
    let outcome = run.drive_production_pipeline();
    let elapsed = start.elapsed();
    let metrics = run.finish_and_check(outcome, elapsed)?;
    metrics.write_json(&args.report)
}
```

Expose a feature-gated seam in `hodd-repo` for a `ReadSource`/backend driver, or a thin bin in the package calling the real archive/packer machinery through that seam. Drive the production file map and data/tree packer using fixed input and a counting/gated backend with bounded storage. A counting sink must drop accepted payloads so it does not accidentally dominate memory. A gated run needs a deterministic release and a watchdog. Use the real chunker, dedup and compression path for representative measurements, and a second tiny synthetic input/transform for scheduler attribution if needed. The same driver and checks must work with either engine. `finish_and_check` checks ordering at the consumer, expected work/disposition, and that all relevant threads exited. Internal timing starts after fixture setup and ends after the production call returns with scoped threads joined. Store that duration alongside the ranked launch-to-reap wall. Put genuinely expensive fixture setup in an earlier child or supply cheap pre-generated input to avoid burying the change.

Add a small run-scoped instrumentation sink shared by old and new paths. Use per-thread totals where possible, with a defined ownership-transfer point for retained bytes and explicit end-of-run JSON. Keep event-frequency accounting behind an opt-in counter mode if it perturbs the fast path. Run that mode on both commits and bind it as a param or give it a separate bench. For the baseline, instrument observable boundaries around pariter; if exact hidden queue states require modifying the dependency, report the measured ownership bounds and scope the comparison accordingly. Avoid comparing a precise queue counter on the replacement with a proxy on the baseline.

For sidecar timelines write sparse `PHASE_START`/`PHASE_END` and cumulative `@name_wait_ns=VALUE` records to `BROKKR_MARKER_FIFO`. Use `CLOCK_BOOTTIME` microseconds from the launched process start, with the procfs age approach used by pbfhogg. Use a bounded single-write emitter and track dropped records. If a worker forwards markers, explicitly translate them to the supervisor's time origin or record its own phase durations separately. Keep stdout worker protocol intact. Emit authoritative totals in the JSON result because FIFO capture is best effort. Add coarse hotpath annotations to scheduling, codec, tree serialization and write operations. Wire `hotpath` and `hotpath-alloc` as features of the built package and install the allocation-counting global allocator in the binary that does the work in alloc builds. Have the instrumented process flush its report before exit to the path brokkr supplies through `HOTPATH_OUTPUT_PATH`. For CLI worker profiling, designate one report producer or profile the direct harness to avoid supervisor/worker contention over one report path. Check overhead against a clean run. Allocation-heavy or tiny functions can pay disproportionate instrumentation cost.

### Registry conventions to copy from pbfhogg

The sketch above omits parts of pbfhogg's registry discipline (`brokkr.d/benches.toml`) that we should adopt from the first bench:

- Every bench carries `description` (one line: what it measures), `version`, `date` and a `changelog` array. `version` goes up only when a change makes runs stop comparing with earlier ones; a workload-neutral change gets a dated changelog entry without a bump.
- Scripts live in `benches/FAMILY/NAME.lua`, never inline, with `FAMILY` the hodd command driven (`backup`, later `pipeline`, `init`) and `NAME` unique across families. Shared Lua goes in `bench_lib`; `bench_tests` holds contract tests that `brokkr check` runs, and `bench_scripts` makes check refuse unregistered `.lua` files.
- Declare parameter domains in the registry (`choices`, `integer` with `min`/`max`, `from` the dataset registry) rather than parsing them in Lua.
- A bench only measures. It may refuse what would make the measurement not this workload (a child that did not complete, an input taking another code path, a mismatched work count); judging output correctness belongs to the interop test and a separate verify program, not to the bench.
- `capture_env = ["HODD*", "MALLOC*"]` so environment knobs that change behaviour are stored with each run.
- Consider pbfhogg's split of the config into `brokkr.d/` includes (checks, lints, benches, one file per host with its datasets) once the bench registry grows.
- pbfhogg's `stop` param pattern (stop at a named marker, `FOO_END`, `-FOO` and so on) gives phase-isolated timing for free once hodd emits phase markers; plan the marker names (walk, chunk, compress, pack, index, snapshot) with that in mind.

## Running and reading the eventual comparisons

Use runner flags before the bench name, workload params after. Example invocations once the harness exists:

```sh
brokkr bench backup --help
brokkr bench --dry-run backup --fixture small-v1
brokkr bench --rounds 7 --commit BASE --commit REPLACEMENT backup --fixture small-v1 --mode first --backend local --cache warm
brokkr bench --rounds 7 --commit BASE --commit REPLACEMENT pipeline --scenario slow-head
brokkr bench --hotpath --commit BASE pipeline --scenario steady
brokkr bench --alloc --commit BASE pipeline --scenario slow-sink
brokkr results --invocation INVOCATION_ID
brokkr results --compare BASE_SHA REPLACEMENT_SHA --command backup --param fixture=small-v1
brokkr results RUN_UUID
brokkr sidecar RUN_UUID --child N --samples
brokkr sidecar RUN_UUID --child N --durations --human
brokkr sidecar RUN_UUID --child N --stalls --human
brokkr sidecar --compare UUID_A/ITER/CHILD UUID_B/ITER/CHILD --human
```

`BASE` and `REPLACEMENT` are committed refs; use the built commits' hashes for result queries. Brokkr builds the selected revisions in retained worktrees while using the live registry/scripts for both sides. Commit the harness before taking the baseline. `before` recipes and Lua `since()` can bridge older build/CLI shapes when the workload is equivalent. Bare `brokkr bench` lists the registry. `--dry-run` checks bindings, refs and pins without building, and `brokkr bench --test` checks Lua contracts. `--versus PARAM` with `--rounds` is appropriate for runtime knobs such as backend or a tuning setting. A timing run normally chooses the fastest iteration (default three absent an override). Use interleaved rounds with one iteration per cell, inspect median and paired signs through `results --invocation`, and take the same cells' other metrics for analysis. Prefer at least seven rounds for ordinary cells and more for tight deltas or cancellation tails. Calibrate with baseline-vs-baseline repeats and agree on a practical regression threshold based on noise before claiming an improvement. Use explicit margins for memory and stop latency as well as wall. Record range/spread and failed cells.

Brokkr stores attempted script runs and children in the per-user SQLite `bench.db` under the brokkr data home, or on the configured results server. Iteration files are removed; put compact evidence in `record`, the sidecar or the stored hotpath capture. Capture relevant environment with `capture_env` if needed. Record host, toolchain/profile, effective workers, dataset revision, backend executable, cache/shaping and any exceptional conditions. Inspect host writeback/scratch-device evidence and inter-cell gaps, especially with fast buffered storage. Match same host, affinity/governor, drive layout and load; reserve disk space and keep background work quiet. Consider symmetric resting or trimming only when storage measurements show a need. Brokkr can run `fstrim()` outside wall with an installed host helper, and records trim policy in pairing. Avoid treating host-volume counters as per-process bytes.

History `--compare` takes the newest completed clean run per compatible key. Pairing uses the bench, bound param keys and file digests, and measurement class. Clean timing, hotpath, allocation and incidental reports form separate classes. Measured-child wall and block wall also separate. Host/config differences can still pair and be reported. Bind semantics-changing dimensions explicitly. For an incompatible contract change, change the bench or bind a protocol revision as a param in addition to updating version/date/changelog. An annotation alone does not split historical pairs. Use UUIDs to pin particular cells and an invocation ID for the paired verdict. Summarize accepted numbers, exact scope and ID links or lookup commands in a future `reference/performance.md`.

For short later component work, use Criterion only where repeated in-process sampling has a clear benefit. Register e.g. `[[bench]] name = "codec"` and `harness = false` in the owning `Cargo.toml`, with a Criterion dev dependency, then `brokkr crit hodd-repo/codec --commit BASE` and its equivalent for the candidate. `brokkr crit hodd-repo/codec --compare BASE_SHA REPLACEMENT_SHA` compares stored samples without resampling, though it still builds/launches a harness. Criterion baselines are separate from script history in `.brokkr/bench/labels/`, with environment stamps and commit names by default. Compare across compatible stamps and inspect lockfile changes. Use distinct IDs by corpus, size and codec level, and verify that the filter matched. Good candidates are zstd context creation vs reuse with chunk size/entropy sweeps, and compiled exclude matching with fixed pattern lists and hit rates. Keep cold-compile and warm-match exclude costs distinct; retain a real small-file tree arm to see pruning effects. Use script benches for child peak memory and long-running pressure cases.

## First landing and findings from the inspection

1. Land fixture recipes/generator, iteration preparation and the real CLI local `backup` bench. Establish first/small, first/large-mixed and few-edits/small baselines. Start with a documented cache policy and then add explicitly cold and warm source arms. Add worker peak RSS and work counters before judging memory or throughput.
2. Land the production pipeline harness with `steady`, `slow-head`, `slow-sink` and gated `cancel`. Implement ownership and join accounting for both revisions. Pin the pariter baseline here with worker/window defaults and a one-core sensitivity case if scheduler overhead is in question.
3. Add the loopback session driver and one unthrottled plus one shaped first/large REST cell before calling the replacement better for the NAS workload. Keep a real Windows/VSS run for validating scheduling, snapshot setup, worker cleanup and filesystem behavior when a test box is available. The Linux suite can establish pipeline improvements while that host work is pending.

The worked example is pbfhogg's `brokkr.d/benches.toml` and `benches/repack/reencode-pbf.lua`. The registry declares datasets, build features and versions; Lua sets up an iteration-owned output, marks profiling calls and records output bytes. Its README gives the dataset, host, commit and comparison method, and `reference/performance/README.md` tracks changes in counter semantics and the per-command history. One pertinent example is wait moving from a result send to an admission gate when queue sizing changed. Both locations must be measured to interpret a faster handoff. Follow its separation of measurement and independent output verification.

`research/sy/Cargo.toml` registers three Criterion targets. `sync_bench.rs` batches fresh setup outside timing for file count, nesting depth, large files and excludes, and has a pre-seeded no-op case. `delta_bench.rs` uses deterministic edit shapes and a weak-collision stress case with byte throughput and separate verification. `compress_bench.rs` stratifies corpus and sizes, including mixed and high-entropy inputs, and reports codec performance with ratios. Its large-file sync case repeats a single byte. That is a useful extreme and would be misleading as hodd's default large-file input because repeated chunks deduplicate. Hodd's incremental should exercise parent and content-defined chunk reuse, with edits chosen independently of sy's rolling-delta algorithm.

Two details in the current hodd paths deserve explicit measurement. Pariter 0.6.0's default readahead channel is a rendezvous, yet each producer can hold one item, and its scoped loop keeps pulling after a failed downstream send until its input ends. That is a plausible source of excess drain work; confirm it with the cancellation harness before calling it a regression. Also, `backend/decrypt.rs` creates an `mzstd::Compressor` in the encode helper on each call. Measure setup churn before optimizing it, and keep the compressor change out of the first scheduler comparison. The snapshot-summary timer excludes publication by design, so a significant REST snapshot POST can be absent from that timer while visible in command wall.

This report was prepared from the current checkout, local `brokkr man` topics (`bench-config`, `bench`, `results`, `measure`, `output-channels`, `datasets`, `crit`, `pbfhogg`), the sibling examples and the installed pariter source. The proposed sizes and rate settings are starting points. The sketches and bottleneck hypotheses have had no build or runtime verification.
