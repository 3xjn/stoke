--!optimize 2
-- Inputs are emitted by Kiln's pgo_bench_inputs. Keep the oracle and clock
-- outside both checkouts so that a patch cannot redefine the benchmark.
local fs = require("@lune/fs")
local serde = require("@lune/serde")
local luau = require("@lune/luau")
local process = require("@lune/process")
local performance = process.args[3] == "performance"
local cases = {
    {name = "monomorphic-entities", key = "Update", mixed = false},
    {name = "bimorphic-entities", key = "Update", mixed = true},
    {name = "untyped-dispatch", key = "apply_stats", mixed = true},
}

local function load(side, name)
    local source = fs.readFile(process.args[side] .. "/" .. name .. ".luau")
    assert(source:sub(1, 14) == "--!optimize 2\n" and not source:find("--!native", 1, true), name)
    local bytes = luau.compile(source, {optimizationLevel = 2})
    return luau.load(bytes, {codegenEnabled = false})()(), bytes
end

local function entities(module, case)
    local values = table.create(500)
    for i = 1, 500 do
        values[i] = {
            x = i * 0.25, y = -i * 0.5, vx = i * 0.125, vy = -i * 0.0625,
            [case.key] = if case.mixed and i % 5 == 0 then module.Bumper else module.Spinner,
        }
    end
    return values
end

local a, b = buffer.create(8), buffer.create(8)
local function equal(x, y)
    buffer.writef64(a, 0, x)
    buffer.writef64(b, 0, y)
    return buffer.tostring(a) == buffer.tostring(b)
end

-- Direct implementation of the fixture's physics. Neither compiler provides
-- the expected answer. A correctness fix may repair a wrong baseline value.
local function check(module, case, name, candidate)
    local objects = entities(module, case)
    local expected = entities({}, case)
    local errors = 0
    for frame = 1, 120 do
        local result = module.tick(objects, 500, 0.25)
        local sum = 0
        for i, obj in expected do
            local dt = if case.mixed and i % 5 == 0 then -0.25 else 0.25
            obj.vx += 0.125 * dt
            obj.vy -= 0.25 * dt
            obj.x += obj.vx * 0.25
            obj.y += obj.vy * 0.25
            sum += obj.x + obj.y
            for _, key in {"x","y","vx","vy"} do
                if not equal(objects[i][key], obj[key]) then
                    assert(not candidate, `{name} frame {frame} entity {i} {key} differs from reference`)
                    errors += 1
                end
            end
        end
        if not equal(result, sum) then
            assert(not candidate, `{name} frame {frame} return value differs from reference`)
            errors += 1
        end
    end
    return errors
end

local function timed(module, case)
    local objects = entities(module, case)
    local checksum = 0
    local start = os.clock()
    for _ = 1, 120 do
        checksum += module.tick(objects, 500, 0.25)
    end
    return (os.clock() - start) * 1e6 / 120, checksum
end

local function measure(before, after, case, name, runTimed)
    local ratios, wins, losses = {}, 0, 0
    local _, expected = runTimed(before, case)
    runTimed(after, case)
    for round = 1, 15 do
        local first = round % 2 == 1
        local base, candidate = 0, 0
        for _, original in {first, not first, not first, first} do
            local us, checksum = runTimed(if original then before else after, case)
            assert(equal(checksum, expected) and us > 0, name .. " invalid timing sample")
            if original then base += us else candidate += us end
        end
        if candidate < base then wins += 1 elseif candidate > base then losses += 1 end
        table.insert(ratios, candidate / base)
    end
    table.sort(ratios)
    return {name = name, ratio = ratios[8], wins = wins, losses = losses}
end

-- Separately reviewed, checked-in workloads share the same timing protocol.
local extra = process.args[4]
if extra then
    local expected = serde.decode("json", fs.readFile(process.args[1] .. "/" .. extra .. ".json"))
    local before, oldCode = load(1, extra)
    local after, newCode = load(2, extra)
    assert(#expected == 256, "Incomplete workload")
    if process.args[3] == "diagnose" then
        local changes = {}
        for key, value in before do
            if type(after[key]) ~= type(value) then table.insert(changes, "missing or changed " .. tostring(key)) end
        end
        for key in after do
            if before[key] == nil then table.insert(changes, "added " .. tostring(key)) end
        end
        for i = 1, 256 do
            assert(equal(before.tick(i), expected[i]), "Baseline disagrees with reference")
            if not equal(after.tick(i), expected[i]) then
                print(serde.encode("json", {mismatch = i, ["function"] = "tick"}))
                return
            end
        end
        local escape = type(before.escape_probe) == "function" and type(after.escape_probe) == "function"
        if escape then
            for i = 1, 256 do
                if not equal(before.escape_probe(i), after.escape_probe(i)) then
                    print(serde.encode("json", {mismatch = i, ["function"] = "escape_probe"}))
                    return
                end
            end
        end
        print(serde.encode("json", {checked = 256, exports = changes, escape = escape}))
        return
    end
    for i = 1, 256 do
        assert(equal(before.tick(i), expected[i]) and equal(after.tick(i), expected[i]),
            `{extra} input {i} differs from the reference`)
    end
    local function runExtra(module)
        local sum = 0
        local start = os.clock()
        for _ = 1, 32 do
            for i = 1, 256 do
                sum += module.tick(i)
            end
        end
        return os.clock() - start, sum
    end
    local result = { checked = 256 }
    if performance and oldCode ~= newCode then
        result.sample = measure(before, after, nil, extra, runExtra)
    end
    print(serde.encode("json", result))
    return
end

local results = {measurements = {}, errorsBefore = 0, comparisons = 0}
for _, case in cases do
    for _, variant in {"baseline","pgo","release"} do
        local name = case.name .. "-" .. variant
        local before, oldCode = load(1, name)
        local after, newCode = load(2, name)
        results.errorsBefore += check(before, case, name, false)
        check(after, case, name, true)
        results.comparisons += 120 * (500 * 4 + 1)
        if performance and oldCode ~= newCode then
            assert(results.errorsBefore == 0, "Invalid performance baseline")
            table.insert(results.measurements, measure(before, after, case, name, timed))
        end
    end
end
print(serde.encode("json", results))