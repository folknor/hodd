-- Prepare the iteration and seed its parent before timing the supervisor.
local fixture_tool = "benches/fixtures/backup-v1.py"
-- Keep in sync with the backup bench deadline in brokkr.d/benches.toml.
local backup_deadline_seconds = 900
local setup_margin_seconds = 180

function validate(p, keys)
    if p.mode == "few-edits" and keys.fixture ~= "small-v1" then
        fail("few-edits requires small-v1")
    end
    if p.excludes == "heavy" and (keys.fixture ~= "small-v1" or p.mode ~= "first") then
        fail("heavy excludes require a first small-v1 backup")
    end
    if keys.fixture == "large-mixed-v1" and p.files and tonumber(p.files) > 8 then
        fail("large-mixed-v1 has at most eight files")
    end
    if p.mib and keys.fixture ~= "large-mixed-v1" then
        fail("mib requires large-mixed-v1")
    end
end

function preflight()
    binary_with({program = fixture_tool, deadline = 5}, "preflight"):ok()
end

function bench(p)
    local work = scratch("case")
    local cfg = output("hodd.toml")
    local report = output("worker.json")
    local backup_runs = p.mode == "few-edits" and 2 or 1
    local max_runtime_seconds = math.floor(
        (backup_deadline_seconds - setup_margin_seconds) / backup_runs)
    binary_with({program = fixture_tool, writes = {work, cfg}}, "prepare",
        p.fixture.file, work, cfg, tostring(p.files or 0), tostring(p.mib or 0),
        p.repository.file, tostring(max_runtime_seconds)):ok()
    if p.excludes == "heavy" then
        binary_with({program = fixture_tool, writes = {work, cfg}},
            "exclude-heavy", work, cfg):ok()
    end
    if p.mode == "few-edits" then
        binary_with({reads = {cfg}, writes = {work}}, "backup", "--config", cfg):ok()
        binary_with({program = fixture_tool, writes = {work}}, "mutate", work):ok()
    end
    binary_with({measured = true, reads = {cfg}, writes = {work, report},
        env = {HODD_BENCH_WORKER_REPORT = report.path}},
        "backup", "--config", cfg):ok()
    local r = binary_with({program = fixture_tool, reads = {work, report}}, "summarize",
        work, report, p.mode):ok()
    record.backup = json.decode(r.stdout)
end
