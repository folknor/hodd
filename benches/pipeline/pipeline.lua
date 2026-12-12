-- Run one production archive with a counting sink and record its edge metrics.
function bench(p)
    -- The delayed writer needs fewer files to sustain backpressure for seconds.
    local cycles = p.cycles or (p.scenario == "slow-sink" and 8 or 0)
    local r = binary_with({measured = true}, p.fixture.file, p.scenario,
        tostring(cycles)):ok()
    record.pipeline = json.decode(r.stdout)
end
