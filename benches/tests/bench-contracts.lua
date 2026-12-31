local config = { outputs = { ["hodd.toml"] = "version = 1\n\n[repository]" } }
local measured = { outputs = { ["worker.json"] = "{}" } }
local summary = { stdout = '{"worker_peak_rss_bytes":8192}' }

test("backup times only the real backup child", function()
    local r = run {
        bench = "backup",
        preflight_calls = {{}},
        params = {"--files", "128"},
        calls = {config, measured, summary},
    }
    assert(r.outcome == "completed", r.reason)
    assert(r.preflight_calls[1].argv[1] == "preflight")
    assert(r.calls[1].argv[1] == "prepare")
    assert(r.calls[1].origins[7] == "input")
    assert(r.calls[2].argv[1] == "backup")
    assert(r.calls[2].measured and not r.calls[1].measured)
    assert(r.calls[2].env.HODD_BENCH_WORKER_REPORT == r.calls[3].argv[3])
    assert(#r.calls[2].reads == 1 and #r.calls[2].writes == 2)
    assert(r.record.backup.worker_peak_rss_bytes == 8192)
end)

test("incremental backup seeds and mutates before timing", function()
    local r = run {
        bench = "backup",
        preflight_calls = {{}},
        params = {"--mode", "few-edits"},
        calls = {config, {}, {}, measured, summary},
    }
    assert(r.outcome == "completed", r.reason)
    assert(r.calls[2].argv[1] == "backup" and not r.calls[2].measured)
    assert(r.calls[3].argv[1] == "mutate" and not r.calls[3].measured)
    assert(r.calls[4].argv[1] == "backup" and r.calls[4].measured)
    assert(r.calls[5].argv[4] == "few-edits")
end)

test("heavy excludes configure the fixture before timing", function()
    local r = run {
        bench = "backup",
        preflight_calls = {{}},
        params = {"--excludes", "heavy"},
        calls = {config, {outputs = {["hodd.toml"] = "version = 1\n\n[exclude]"}}, measured, summary},
    }
    assert(r.outcome == "completed", r.reason)
    assert(r.calls[2].argv[1] == "exclude-heavy" and not r.calls[2].measured)
    assert(r.calls[3].argv[1] == "backup" and r.calls[3].measured)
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
            calls = {{stdout = '{"archive_seconds":0.25}'}},
        }
        assert(r.outcome == "completed", r.reason)
        assert(#r.calls == 1 and r.calls[1].measured)
        assert(r.calls[1].origins[1] == "input")
        assert(r.calls[1].argv[2] == scenario)
        assert(r.calls[1].argv[3] == "1")
        assert(r.record.pipeline.archive_seconds == 0.25)
    end
end)

test("pipeline propagates child failure", function()
    local r = run {bench = "pipeline", calls = {{exit = 1}}}
    assert(r.outcome == "failed")
end)

test("nested slow-sink uses fewer cycles by default", function()
    local r = run {
        bench = "pipeline",
        params = {"--fixture", "nested-v1", "--scenario", "slow-sink"},
        calls = {{stdout = "{}"}},
    }
    assert(r.outcome == "completed", r.reason)
    assert(r.calls[1].origins[1] == "input")
    assert(r.calls[1].argv[3] == "8")
end)
