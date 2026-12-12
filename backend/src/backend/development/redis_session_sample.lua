-- One existing point only. KEYS and ARGV are always separate RESP bulk strings.
-- Redis freezes key expiration and prevents concurrent mutations during EVAL.
local key, ts, before, after = KEYS[1], ARGV[1], ARGV[2], ARGV[3]
local allowed = redis.acl_check_cmd
if not allowed
    or not allowed('PEXPIRETIME', key)
    or not allowed('TS.INFO', key)
    or not allowed('TS.RANGE', key, ts, ts, 'COUNT', 1)
    or not allowed('TS.ADD', key, ts, after, 'ON_DUPLICATE', 'LAST') then
    return -1
end

-- EVAL uses RESP2 internally even for RESP3 clients. Simple strings are
-- tables with an ok field. Keep the full millisecond timestamp as text.
local function scalar(v)
    if type(v) == 'table' then return v.ok end
    return v
end
local function point()
    local rows = redis.pcall('TS.RANGE', key, ts, ts, 'COUNT', 1)
    if rows.err or #rows ~= 1 or type(rows[1]) ~= 'table' then return nil end
    return tonumber(scalar(rows[1][2]))
end

local expiry = redis.pcall('PEXPIRETIME', key)
if type(expiry) ~= 'number' then return -1 end
if expiry == -2 or point() ~= tonumber(before) then return 0 end

-- Project the guard fields here, never forward labels or key references.
local info = redis.pcall('TS.INFO', key)
if info.err or #info > 64 or #info % 2 ~= 0 then return -1 end
local fields = {}
for i = 1, #info, 2 do
    fields[scalar(info[i])] = info[i+1]
end
if fields.sourceKey ~= false or type(fields.rules) ~= 'table' or next(fields.rules) then
    return -2
end
-- For a replacement at the latest timestamp the time delta is zero.
-- RedisTimeSeries ignores the sample only within the value threshold too.
if fields.lastTimestamp == tonumber(ts) and fields.ignoreMaxValDiff ~= nil then
    local maxDiff = tonumber(scalar(fields.ignoreMaxValDiff))
    if not maxDiff or not (maxDiff >= 0) then return -1 end
    if math.abs(tonumber(after) - tonumber(before)) <= maxDiff then return -3 end
end

-- No retry beyond this point. TS.ADD can acknowledge an ignored value, so
-- only an independent reread of the same exact timestamp confirms success.
local result = redis.pcall('TS.ADD', key, ts, after, 'ON_DUPLICATE', 'LAST')
if type(result) ~= 'number' or result ~= tonumber(ts)
    or point() ~= tonumber(after) or redis.pcall('PEXPIRETIME', key) ~= expiry then
    return -4
end
return 1
