//! Binary-safe key selection. Commands with movable keys or module-specific
//! grammars can ask the server's COMMAND GETKEYS parser before execution.
use super::SLOTS;

pub(crate) const CROSS_SLOT: &str =
    "CROSSSLOT Redis Cluster requires all keys in this command or transaction to share a hash slot";
const INVALID: &str = "Invalid Redis Cluster key arguments";

pub(crate) fn slot(key: &[u8]) -> u16 {
    const CRC: crc::Crc<u16> = crc::Crc::<u16>::new(&crc::CRC_16_XMODEM);
    // Only the first pair counts. An empty first tag hashes the whole key.
    let tag = key.iter().position(|&ch| ch == b'{').and_then(|start| {
        let tail = &key[start + 1..];
        let end = tail.iter().position(|&ch| ch == b'}')?;
        (end > 0).then_some(&tail[..end])
    });
    CRC.checksum(tag.unwrap_or(key)) % SLOTS as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Slot(u16),
    Node,
    Scan,
    Size,
    Lookup,
}

pub(crate) fn keys<'a>(
    mut keys: impl Iterator<Item = &'a Vec<u8>>,
) -> Result<Target, &'static str> {
    let first = slot(keys.next().ok_or(INVALID)?);
    if keys.any(|key| slot(key) != first) {
        return Err(CROSS_SLOT);
    }
    Ok(Target::Slot(first))
}

fn counted(args: &[Vec<u8>], count_at: usize, destination: bool) -> Result<Target, &'static str> {
    let n = args
        .get(count_at)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|n| n.parse::<usize>().ok())
        .ok_or(INVALID)?;
    let start = count_at + 1;
    if n == 0 || n > args.len().saturating_sub(start) {
        return Err(INVALID);
    }
    let dest = destination.then(|| &args[1]);
    keys(dest.into_iter().chain(args[start..start + n].iter()))
}

pub(crate) fn target(head: &str, args: &[Vec<u8>]) -> Result<Target, &'static str> {
    let one = |i: usize| {
        args.get(i)
            .map(|key| Target::Slot(slot(key)))
            .ok_or(INVALID)
    };
    let sub = || {
        args.get(1)
            .map(|s| String::from_utf8_lossy(s).to_ascii_uppercase())
            .unwrap_or_default()
    };
    match head {
        "DBSIZE" if args.len() == 1 => Ok(Target::Size),
        "SCAN" => Ok(Target::Scan),
        "KEYS" => Err("Use SCAN to page through all Redis Cluster primaries"),
        "SELECT" if args.len() == 2 && args[1].as_slice() == b"0" => Ok(Target::Node),
        "SELECT" => Err("Redis Cluster only supports database 0"),
        "MULTI" | "EXEC" | "DISCARD" | "UNWATCH" if args.len() != 1 => Err(INVALID),
        "PING" | "ECHO" | "TIME" | "ROLE" | "INFO" | "LASTSAVE" | "COMMAND" | "LOLWUT"
        | "MULTI" | "EXEC" | "DISCARD" | "UNWATCH" => Ok(Target::Node),
        "OBJECT" if sub() != "HELP" => one(2),
        "MEMORY" if sub() == "USAGE" => one(2),
        "XINFO" | "XGROUP" if sub() != "HELP" => one(2),
        // Never turn a cluster-wide administrative write into a successful
        // partial operation on a single primary.
        "FLUSHALL" | "FLUSHDB" | "SWAPDB" | "SHUTDOWN" | "AUTH" | "READONLY" | "READWRITE"
        | "ASKING" | "MIGRATE" | "REPLICAOF" | "SLAVEOF" | "RANDOMKEY" => {
            Err("Use a direct node connection for this Redis command")
        }
        "CONFIG" | "CLIENT" | "CLUSTER" | "FUNCTION" | "SCRIPT" | "MODULE" | "ACL" | "SLOWLOG"
        | "LATENCY" | "MEMORY" | "PUBSUB" | "OBJECT" | "XINFO" => {
            let words = args
                .iter()
                .take(2)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>();
            if crate::redis::console_policy::classify(&words)
                == crate::redis::console_policy::ConsoleCommand::Read
            {
                Ok(Target::Node)
            } else {
                Err("Use a direct node connection for this Redis command")
            }
        }
        "MGET" | "DEL" | "EXISTS" | "TOUCH" | "UNLINK" | "WATCH" | "PFCOUNT" | "PFMERGE"
        | "SINTER" | "SUNION" | "SDIFF" | "SINTERSTORE" | "SUNIONSTORE" | "SDIFFSTORE" => {
            keys(args.iter().skip(1))
        }
        "MSET" | "MSETNX" if args.len() % 2 == 1 => keys(args.iter().skip(1).step_by(2)),
        "MSET" | "MSETNX" => Err(INVALID),
        "JSON.MGET" if args.len() > 2 => keys(args[1..args.len() - 1].iter()),
        "JSON.MSET" => keys(args.iter().skip(1).step_by(3)),
        "RENAME" | "RENAMENX" | "COPY" | "LCS" | "RPOPLPUSH" | "LMOVE" | "SMOVE"
        | "ZRANGESTORE" | "GEOSEARCHSTORE" => keys(args.iter().skip(1).take(2)),
        "BITOP" => keys(args.iter().skip(2)),
        "ZINTER" | "ZUNION" | "ZDIFF" | "ZINTERCARD" | "SINTERCARD" | "LMPOP" | "ZMPOP" => {
            counted(args, 1, false)
        }
        "ZUNIONSTORE" | "ZINTERSTORE" | "ZDIFFSTORE" => counted(args, 2, true),
        "EVAL" | "EVALSHA" | "FCALL" | "EVAL_RO" | "EVALSHA_RO" | "FCALL_RO" => {
            counted(args, 2, false)
        }
        "GET"
        | "SET"
        | "GETDEL"
        | "GETEX"
        | "GETSET"
        | "SETNX"
        | "SETEX"
        | "PSETEX"
        | "APPEND"
        | "INCR"
        | "DECR"
        | "INCRBY"
        | "DECRBY"
        | "INCRBYFLOAT"
        | "STRLEN"
        | "GETRANGE"
        | "SETRANGE"
        | "SUBSTR"
        | "TYPE"
        | "TTL"
        | "PTTL"
        | "EXPIRE"
        | "PEXPIRE"
        | "EXPIREAT"
        | "PEXPIREAT"
        | "EXPIRETIME"
        | "PEXPIRETIME"
        | "PERSIST"
        | "DUMP"
        | "RESTORE"
        | "GETBIT"
        | "SETBIT"
        | "BITCOUNT"
        | "BITPOS"
        | "BITFIELD"
        | "BITFIELD_RO"
        | "HGET"
        | "HSET"
        | "HMGET"
        | "HMSET"
        | "HGETALL"
        | "HKEYS"
        | "HVALS"
        | "HLEN"
        | "HEXISTS"
        | "HSTRLEN"
        | "HSCAN"
        | "HRANDFIELD"
        | "HDEL"
        | "HSETNX"
        | "HINCRBY"
        | "HINCRBYFLOAT"
        | "HTTL"
        | "HPTTL"
        | "HEXPIRETIME"
        | "HPEXPIRETIME"
        | "LPUSH"
        | "RPUSH"
        | "LPOP"
        | "RPOP"
        | "LRANGE"
        | "LLEN"
        | "LINDEX"
        | "LPOS"
        | "LSET"
        | "LREM"
        | "LTRIM"
        | "LINSERT"
        | "LPUSHX"
        | "RPUSHX"
        | "SMEMBERS"
        | "SISMEMBER"
        | "SMISMEMBER"
        | "SCARD"
        | "SRANDMEMBER"
        | "SSCAN"
        | "SADD"
        | "SREM"
        | "SPOP"
        | "ZRANGE"
        | "ZREVRANGE"
        | "ZRANGEBYSCORE"
        | "ZREVRANGEBYSCORE"
        | "ZRANGEBYLEX"
        | "ZREVRANGEBYLEX"
        | "ZCARD"
        | "ZCOUNT"
        | "ZLEXCOUNT"
        | "ZSCORE"
        | "ZMSCORE"
        | "ZRANK"
        | "ZREVRANK"
        | "ZSCAN"
        | "ZRANDMEMBER"
        | "ZADD"
        | "ZREM"
        | "ZINCRBY"
        | "ZPOPMIN"
        | "ZPOPMAX"
        | "XRANGE"
        | "XREVRANGE"
        | "XLEN"
        | "XPENDING"
        | "XADD"
        | "XACK"
        | "XTRIM"
        | "XDEL"
        | "GEOPOS"
        | "GEODIST"
        | "GEOHASH"
        | "GEOADD"
        | "GEORADIUS_RO"
        | "GEORADIUSBYMEMBER_RO"
        | "GEOSEARCH"
        | "PFADD"
        | "SPUBLISH"
        | "JSON.GET"
        | "JSON.SET"
        | "JSON.TYPE"
        | "JSON.DEL"
        | "JSON.STRLEN"
        | "JSON.ARRLEN"
        | "JSON.OBJKEYS"
        | "JSON.OBJLEN"
        | "JSON.ARRINDEX"
        | "JSON.RESP" => one(1),
        _ => Ok(Target::Lookup),
    }
}
