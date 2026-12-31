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

local function count(value, most)
    return type(value) == "number" and value >= 1 and value <= most and value % 1 == 0
end

-- Refuse a run that did other work than the parameters ask for. This is here and not in the
-- fixture tool so that the contract tests exercise it.
local function check_work(p, keys, r)
    local fixture, seed = r.fixture or {}, (r.fixture or {}).seed
    if fixture.recipe ~= keys.fixture or r.mode ~= p.mode then
        fail("the report is for another fixture or mode")
    end
    if not count(fixture.files, 2 ^ 53) or not count(fixture.file_bytes, 2 ^ 53) then
        fail("the report does not give the fixture's size")
    end
    if (p.files and fixture.files ~= tonumber(p.files))
        or (p.mib and fixture.file_bytes ~= tonumber(p.mib) * 1048576) then
        fail("the fixture does not have the requested size")
    end

    local included = fixture.files
    if p.excludes == "heavy" then
        included = fixture.included_files
        if not count(included, fixture.files) then
            fail("the heavy excludes were not applied to the fixture")
        end
    elseif fixture.included_files ~= nil then
        fail("the fixture has excludes that were not requested")
    end

    local opens, parent = included, json.null
    if p.mode == "few-edits" then
        parent = seed and seed.snapshot_id
        if type(parent) ~= "string" or parent == "" then
            fail("the fixture was not seeded and edited")
        end
        opens = fixture.planned_edit_files
        if not count(opens, fixture.files) then
            fail("the report does not give the number of edited files")
        end
    elseif seed ~= nil then
        fail("a first backup had a seed")
    end
    if r.parent_id ~= parent then
        fail("the backup chose an unexpected parent")
    end

    local summary, source = r.summary or {}, r.source or {}
    if summary.total_files_processed ~= included then
        fail("the backup processed a different number of files than requested")
    end
    if source.file_opens ~= opens then
        fail("the backup opened a different number of files than requested")
    end
    if source.chunk_bytes ~= opens * fixture.file_bytes then
        fail("the backup read a different number of bytes than requested")
    end
end

function bench(p, keys)
    local work = scratch("case")
    local cfg = output("hodd.toml")
    local worker_report = output("worker.json")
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
    binary_with({measured = true, reads = {cfg}, writes = {work, worker_report},
        env = {HODD_BENCH_WORKER_REPORT = worker_report.path}},
        "backup", "--config", cfg):ok()
    local r = binary_with({program = fixture_tool, reads = {work, worker_report}}, "summarize",
        work, worker_report, p.mode):ok()
    local report = json.decode(r.stdout)
    check_work(p, keys, report)
    record.backup = report
end
