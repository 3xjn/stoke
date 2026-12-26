--!optimize 2
-- Runs a program that a test of Kiln wrote, and compares its results with the expected ones from the same test.
-- Arguments: the folders of the original and of the new program, "check" or "diagnose", and the name of the program.
-- Never measure speed here. Lune is another runtime than Roblox.
local fs = require("@lune/fs")
local serde = require("@lune/serde")
local luau = require("@lune/luau")
local process = require("@lune/process")
local name = process.args[4]

local function load(side)
    local source = fs.readFile(process.args[side] .. "/" .. name .. ".luau")
    assert(source:sub(1, 14) == "--!optimize 2\n" and not source:find("--!native", 1, true), name)
    local bytes = luau.compile(source, {optimizationLevel = 2})
    return luau.load(bytes, {codegenEnabled = false})()()
end

local a, b = buffer.create(8), buffer.create(8)
local function equal(x, y)
    buffer.writef64(a, 0, x)
    buffer.writef64(b, 0, y)
    return buffer.tostring(a) == buffer.tostring(b)
end

local expected = serde.decode("json", fs.readFile(process.args[1] .. "/" .. name .. ".json"))
local before, after = load(1), load(2)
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
    assert(equal(after.tick(i), expected[i]), `{name} input {i} differs from the reference`)
end
print(serde.encode("json", {checked = 256}))
