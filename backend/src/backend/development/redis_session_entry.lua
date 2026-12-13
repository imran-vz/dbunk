-- The identity, selector, original bytes and replacement all come from the
-- immutable review. No network round trip separates the guards and writes.
local key = KEYS[1]
local kind, selector, old, new, length = unpack(ARGV)
local allowed = redis.acl_check_cmd
if not allowed or not allowed('TYPE',key) then return -1 end
if redis.call('TYPE',key).ok ~= kind then return 0 end
if kind == 'string' then
    if not allowed('STRLEN',key) or not allowed('GET',key) or not allowed('SET',key,new,'XX','KEEPTTL') then return -1 end
    if redis.call('STRLEN',key) ~= #old or redis.call('GET',key) ~= old then return 0 end
    if not redis.call('SET',key,new,'XX','KEEPTTL') then return 0 end
elseif kind == 'hash' then
    if not allowed('HGET',key,selector) or not allowed('HSTRLEN',key,selector) then return -1 end
    if redis.call('HSTRLEN',key,selector) ~= #old or redis.call('HGET',key,selector) ~= old then return 0 end
    -- HSET would remove a field-level TTL on servers with hash expiry.
    if redis.REDIS_VERSION_NUM >= 0x00070400 then
        if not allowed('HPTTL',key,'FIELDS',1,selector) then return -1 end
        local ttl = redis.call('HPTTL',key,'FIELDS',1,selector)[1]
        if ttl == -2 then return 0 end
        if ttl ~= -1 then
            if redis.REDIS_VERSION_NUM < 0x00080000 then return -2 end
            if not allowed('HSETEX',key,'FXX','KEEPTTL','FIELDS',1,selector,new) then return -1 end
            return redis.call('HSETEX',key,'FXX','KEEPTTL','FIELDS',1,selector,new)
        end
    end
    if not allowed('HSET',key,selector,new) then return -1 end
    redis.call('HSET',key,selector,new)
elseif kind == 'list' then
    if not allowed('LLEN',key) or not allowed('LINDEX',key,selector) or not allowed('LSET',key,selector,new) then return -1 end
    if redis.call('LLEN',key) ~= tonumber(length) or redis.call('LINDEX',key,selector) ~= old then return 0 end
    redis.call('LSET',key,selector,new)
elseif kind == 'set' then
    if not allowed('SISMEMBER',key,old) or not allowed('SISMEMBER',key,new) or not allowed('SADD',key,new) or not allowed('SREM',key,old) then return -1 end
    if redis.call('SISMEMBER',key,old) ~= 1 or redis.call('SISMEMBER',key,new) ~= 0 then return 0 end
    -- Adding first keeps the key (and its expiry) alive for singleton sets.
    redis.call('SADD',key,new)
    redis.call('SREM',key,old)
elseif kind == 'zset' then
    if not allowed('ZSCORE',key,selector) or not allowed('ZADD',key,'XX','CH',new,selector) then return -1 end
    local current = redis.call('ZSCORE',key,selector)
    if not current or tonumber(current) ~= tonumber(old) then return 0 end
    return redis.call('ZADD',key,'XX','CH',new,selector)
else
    return -1
end
return 1
