-- Run one production archive with a counting sink and record its edge metrics.
function bench(p)
    local r = binary_with({measured = true}, p.fixture.file, p.scenario,
        tostring(p.cycles or 0)):ok()
    record.pipeline = json.decode(r.stdout)
end
