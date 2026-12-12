-- EVAL_RO previews and EVAL applies. XINFO STREAM without FULL reads the
-- endpoints and counters, never the full stream or consumer group history.
local key, prior, length = KEYS[1], ARGV[1], tonumber(ARGV[2])
local first, last = string.match(ARGV[#ARGV], '^([^/]*)/([^/]*)$')
local write = {'XADD',key,'NOMKSTREAM','*',unpack(ARGV,6,#ARGV-1)}
local allowed = redis.acl_check_cmd
if not allowed or not allowed('TYPE',key) or not allowed('PEXPIRETIME',key)
    or not allowed('XINFO','STREAM',key) or not allowed(unpack(write)) then return -1 end
if redis.pcall('TYPE',key).ok ~= 'stream' then return 0 end
local expiry = redis.pcall('PEXPIRETIME',key)
if type(expiry) ~= 'number' or expiry > 9007199254740991 then return -1 end
if expiry == -2 then return 0 end
local info = redis.pcall('XINFO','STREAM',key)
if info.err or #info > 128 or #info % 2 ~= 0 then return -1 end
local fields = {}
for i=1,#info,2 do fields[info[i]] = info[i+1] end
if fields.length ~= length then return 0 end
local total, generated = fields['entries-added'], fields['last-generated-id']
if type(total) ~= 'number' or total < length or total >= 9007199254740991
    or type(generated) ~= 'string' or type(fields['max-deleted-entry-id']) ~= 'string'
    or generated == '18446744073709551615-18446744073709551615' then return -11 end
local head, tail = fields['first-entry'], fields['last-entry']
if length > 0 then
    if not head or not tail or first ~= head[1] or (last ~= '' and last ~= tail[1]) then return 0 end
elseif head or tail then return 0 end
-- Hash the endpoint tuples as bytes. They may be binary and may contain
-- duplicate field names. Bound work and never return their payloads.
local function digest(entry)
    if not entry then return '' end
    local pairs = entry[2]
    if type(pairs) ~= 'table' or #pairs > 512 then return nil end
    local bytes = 0
    for _,part in ipairs(pairs) do
        bytes = bytes + #part
        if bytes > 65536 then return nil end
    end
    return redis.sha1hex(cmsgpack.pack(entry))
end
local a,b = digest(head),digest(tail)
if not a or not b then return -11 end
local token = redis.sha1hex(table.concat({a,b,generated,fields['max-deleted-entry-id'],
    string.format('%.0f/%.0f/%.0f',length,total,expiry)},'/'))
if prior == '' then return {token,-1} end
if prior ~= token then return 0 end
-- A generated ID is the commit receipt. Never retry an ambiguous result.
local id = redis.pcall(unpack(write))
if type(id) ~= 'string' or redis.pcall('PEXPIRETIME',key) ~= expiry then return -9 end
return id
