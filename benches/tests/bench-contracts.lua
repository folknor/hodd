-- The children are stubs. A record check here proves that a child's report is stored under its key,
-- not that the numbers are right. Word positions are checked because the word order is the command
-- line of the child: it can only change together with the child.
local config = { outputs = { ["hodd.toml"] = "version = 1\n\n[repository]" } }
local excluded = { outputs = { ["hodd.toml"] = "version = 1\n\n[exclude]" } }
local measured = { outputs = { ["worker.json"] = "{}" } }

local function ends_with(text, suffix)
    return string.sub(text, -#suffix) == suffix
end

-- What the fixture tool reports for each kind of backup.
local function first_report()
    return {
        fixture = {recipe = "small-v1", files = 128, file_bytes = 16384, planned_edit_files = 1},
        mode = "first", parent_id = json.null, worker_peak_rss_bytes = 8192,
        summary = {total_files_processed = 128},
        source = {file_opens = 128, chunk_bytes = 128 * 16384},
    }
end

local function edited_report()
    local r = first_report()
    r.fixture.planned_edit_files = 2
    r.fixture.seed = {snapshot_id = "seed"}
    r.mode, r.parent_id = "few-edits", "seed"
    r.source = {file_opens = 2, chunk_bytes = 2 * 16384}
    return r
end

local function heavy_report()
    local r = first_report()
    r.fixture.included_files = 3
    r.summary.total_files_processed = 3
    r.source = {file_opens = 3, chunk_bytes = 3 * 16384}
    return r
end

local function mixed_report()
    local r = first_report()
    r.fixture = {recipe = "large-mixed-v1", files = 2, file_bytes = 9 * 1048576, planned_edit_files = 0}
    r.summary.total_files_processed = 2
    r.source = {file_opens = 2, chunk_bytes = 18 * 1048576}
    return r
end

local first = {params = {"--files", "128"}, before = {config}, report = first_report}
local edited = {params = {"--mode", "few-edits"}, before = {config, {}, {}}, report = edited_report}
local heavy = {params = {"--excludes", "heavy"}, before = {config, excluded}, report = heavy_report}
local mixed = {
    params = {"--fixture", "large-mixed-v1", "--files", "2", "--mib", "9"},
    before = {config}, report = mixed_report,
}

local function backup(arm, report)
    local calls = {}
    for i, call in ipairs(arm.before) do
        calls[i] = call
    end
    calls[#calls + 1] = measured
    calls[#calls + 1] = {stdout = json.encode(report or arm.report())}
    return run {bench = "backup", preflight_calls = {{}}, params = arm.params, calls = calls}
end

-- Only the last backup is measured, and its report is the one that is summarized.
local function check_measured(r)
    local last = #r.calls
    for i, call in ipairs(r.calls) do
        if i == last - 1 then
            assert(call.measured and call.argv[1] == "backup")
            local report = call.env.HODD_BENCH_WORKER_REPORT
            assert(ends_with(report, "/worker.json") and report == r.calls[last].argv[3])
            assert(#call.reads == 1 and #call.writes == 2)
        else
            assert(not call.measured)
            assert(not (call.env and call.env.HODD_BENCH_WORKER_REPORT))
        end
    end
    assert(r.calls[last].argv[1] == "summarize")
end

test("backup times only the real backup child", function()
    local r = backup(first)
    assert(r.outcome == "completed", r.reason)
    assert(r.preflight_calls[1].argv[1] == "preflight")
    local prepare = r.calls[1]
    assert(prepare.argv[1] == "prepare")
    assert(prepare.origins[2] == "input" and ends_with(prepare.argv[2], "/small-v1.json"))
    assert(prepare.argv[5] == "128" and prepare.argv[6] == "0")
    assert(prepare.origins[7] == "input" and ends_with(prepare.argv[7], "/empty-repo-v1.json"))
    assert(#r.calls == 3)
    check_measured(r)
    assert(r.record.backup.worker_peak_rss_bytes == 8192)
    assert(r.record.backup.source.file_opens == 128)
end)

test("incremental backup seeds and mutates before timing", function()
    local r = backup(edited)
    assert(r.outcome == "completed", r.reason)
    assert(r.calls[2].argv[1] == "backup")
    assert(r.calls[3].argv[1] == "mutate")
    assert(#r.calls == 5)
    check_measured(r)
    assert(r.calls[5].argv[4] == "few-edits")
end)

test("heavy excludes configure the fixture before timing", function()
    local r = backup(heavy)
    assert(r.outcome == "completed", r.reason)
    assert(r.calls[2].argv[1] == "exclude-heavy")
    assert(#r.calls == 4)
    check_measured(r)
end)

test("large files get the requested count and size", function()
    local r = backup(mixed)
    assert(r.outcome == "completed", r.reason)
    assert(ends_with(r.calls[1].argv[2], "/large-mixed-v1.json"))
    assert(r.calls[1].argv[5] == "2" and r.calls[1].argv[6] == "9")
    assert(#r.calls == 3)
    check_measured(r)
end)

test("backup refuses a report of other work than requested", function()
    local cases = {
        {first, "another fixture or mode", function(r) r.fixture.recipe = "large-mixed-v1" end},
        {first, "another fixture or mode", function(r) r.mode = "few-edits" end},
        {first, "another fixture or mode", function(r) r.fixture = nil end},
        {first, "fixture's size", function(r) r.fixture.files = nil end},
        {first, "fixture's size", function(r) r.fixture.file_bytes = nil end},
        {first, "requested size", function(r) r.fixture.files = 127 end},
        {mixed, "requested size", function(r) r.fixture.file_bytes = 8 * 1048576 end},
        {first, "not requested", function(r) r.fixture.included_files = 128 end},
        {first, "had a seed", function(r) r.fixture.seed = {snapshot_id = "seed"} end},
        {first, "unexpected parent", function(r) r.parent_id = "seed" end},
        {first, "unexpected parent", function(r) r.parent_id = nil end},
        {first, "different number of files", function(r) r.summary.total_files_processed = 127 end},
        {first, "different number of files", function(r) r.summary = nil end},
        {first, "opened a different", function(r) r.source.file_opens = 127 end},
        {first, "opened a different", function(r) r.source = nil end},
        {first, "different number of bytes", function(r) r.source.chunk_bytes = 1 end},
        {heavy, "excludes were not applied", function(r) r.fixture.included_files = nil end},
        {heavy, "excludes were not applied", function(r) r.fixture.included_files = 129 end},
        {heavy, "different number of files", function(r) r.summary.total_files_processed = 128 end},
        {heavy, "opened a different", function(r) r.source.file_opens = 128 end},
        {edited, "not seeded", function(r) r.fixture.seed = nil end},
        {edited, "not seeded", function(r) r.fixture.seed.snapshot_id = "" end},
        {edited, "number of edited files", function(r) r.fixture.planned_edit_files = 0 end},
        {edited, "unexpected parent", function(r) r.parent_id = json.null end},
        {edited, "unexpected parent", function(r) r.parent_id = "other" end},
        {edited, "different number of files", function(r) r.summary.total_files_processed = 2 end},
        {edited, "opened a different", function(r) r.source.file_opens = 128 end},
        {edited, "different number of bytes", function(r) r.source.chunk_bytes = 128 * 16384 end},
    }
    for i, case in ipairs(cases) do
        local arm, reason, change = case[1], case[2], case[3]
        local report = arm.report()
        change(report)
        local r = backup(arm, report)
        local what = "case " .. i .. " (" .. reason .. "): " .. tostring(r.reason)
        assert(r.stage == "bench" and r.outcome == "failed", what)
        assert(string.find(r.reason, reason, 1, true), what)
    end
end)

test("few-edits rejects the large fixture at binding", function()
    local r = run {bench = "backup", params = {"--mode", "few-edits", "--fixture", "large-mixed-v1"}}
    assert(r.stage == "validate" and r.outcome == "refused")
end)

test("backup stops after a failed measured child", function()
    local r = run {bench = "backup", preflight_calls = {{}}, calls = {config, {exit = 7}}}
    assert(r.outcome == "failed")
    assert(#r.calls == 2)
end)

test("pipeline measures each scenario and records its report", function()
    for _, scenario in ipairs({"steady", "slow-head", "slow-sink", "cancel", "stalled", "unchanged"}) do
        local r = run {
            bench = "pipeline",
            params = {"--scenario", scenario, "--cycles", "1"},
            calls = {{stdout = '{"archive_seconds":0.25,"source":{"file_opens":3}}'}},
        }
        assert(r.outcome == "completed", r.reason)
        assert(#r.calls == 1 and r.calls[1].measured)
        assert(r.calls[1].origins[1] == "input")
        assert(ends_with(r.calls[1].argv[1], "/pipeline-v1.json"))
        assert(r.calls[1].argv[2] == scenario)
        assert(r.calls[1].argv[3] == "1")
        assert(r.record.pipeline.archive_seconds == 0.25)
        assert(r.record.pipeline.source.file_opens == 3)
    end
end)

test("pipeline propagates child failure", function()
    local r = run {bench = "pipeline", calls = {{exit = 1}}}
    assert(r.outcome == "failed")
end)

test("only slow-sink replaces the fixture's own number of cycles", function()
    for _, fixture in ipairs({"pipeline-v1", "nested-v1"}) do
        for scenario, cycles in pairs({["slow-sink"] = "8", steady = "0"}) do
            local r = run {
                bench = "pipeline",
                params = {"--fixture", fixture, "--scenario", scenario},
                calls = {{stdout = "{}"}},
            }
            assert(r.outcome == "completed", r.reason)
            assert(ends_with(r.calls[1].argv[1], "/" .. fixture .. ".json"))
            assert(r.calls[1].argv[3] == cycles)
        end
    end
end)
