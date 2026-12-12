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
    Scatter(Read),
    Node,
    Scan,
    Size,
    Lookup,
}

/// Only these commands can be decomposed into independent slot reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Read {
    Mget,
    Exists,
}

impl Read {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Mget => "MGET",
            Self::Exists => "EXISTS",
        }
    }
}

/// Parse only the option prefix. Group names, consumers and stream names
/// may themselves be "STREAMS" or "COUNT", or contain arbitrary bytes.
fn streams(args: &[Vec<u8>], group: bool) -> Result<Target, &'static str> {
    let mut i = 1;
    let mut count = None;
    let mut have_group = false;
    let mut noack = false;
    while let Some(option) = args.get(i) {
        if option.eq_ignore_ascii_case(b"STREAMS") {
            let rest = &args[i + 1..];
            let n = rest.len() / 2;
            if n == 0 || n * 2 != rest.len() || have_group != group {
                return Err(INVALID);
            }
            let target = keys(rest[..n].iter())?;
            // COUNT is per stream. XLEN alone cannot bound a consumer
            // group's pending delivery history after entries were deleted.
            // A plain XREAD without COUNT is measured with XLEN instead.
            if (group || count.is_some())
                && !count.is_some_and(|limit: usize| limit > 0 && limit <= 10_000 / n)
            {
                return Err("Use COUNT to request at most 10000 total stream entries");
            }
            return Ok(target);
        } else if option.eq_ignore_ascii_case(b"COUNT") && count.is_none() {
            count = Some(
                std::str::from_utf8(args.get(i + 1).ok_or(INVALID)?)
                    .ok()
                    .and_then(|n| n.parse().ok())
                    .ok_or(INVALID)?,
            );
            i += 2;
        } else if option.eq_ignore_ascii_case(b"GROUP") && group && !have_group {
            have_group = true;
            i += 3;
        } else if (group && option.eq_ignore_ascii_case(b"CLAIM"))
            || option.eq_ignore_ascii_case(b"MAXCOUNT")
            || option.eq_ignore_ascii_case(b"MAXSIZE")
        {
            i += 2;
        } else if option.eq_ignore_ascii_case(b"NOACK") && group && !noack {
            noack = true;
            i += 1;
        } else {
            return Err(INVALID);
        }
    }
    Err(INVALID)
}

fn radius(args: &[Vec<u8>], member: bool) -> Result<Target, &'static str> {
    let source = args.get(1).ok_or(INVALID)?;
    let mut i = if member { 5 } else { 6 };
    if args.len() < i {
        return Err(INVALID);
    }
    let mut destination = None;
    let mut counted = false;
    while let Some(option) = args.get(i) {
        if option.eq_ignore_ascii_case(b"STORE") || option.eq_ignore_ascii_case(b"STOREDIST") {
            if destination.is_some() {
                return Err(INVALID);
            }
            destination = Some(args.get(i + 1).ok_or(INVALID)?);
            i += 2;
        } else if option.eq_ignore_ascii_case(b"COUNT") && !counted {
            counted = true;
            if args.get(i + 1).is_none() {
                return Err(INVALID);
            }
            i += 2;
        } else if [
            b"WITHCOORD".as_slice(),
            b"WITHDIST",
            b"WITHHASH",
            b"ASC",
            b"DESC",
            b"ANY",
        ]
        .iter()
        .any(|name| option.eq_ignore_ascii_case(name))
        {
            i += 1;
        } else {
            return Err(INVALID);
        }
    }
    keys(std::iter::once(source).chain(destination))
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
        name if crate::redis::console_policy::single_key_module_read(name) => one(1),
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
        "JSON.DEBUG" if sub() == "MEMORY" => one(2),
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
        "MGET" | "EXISTS" => match keys(args.iter().skip(1)) {
            Err(CROSS_SLOT) => Ok(Target::Scatter(if head == "MGET" {
                Read::Mget
            } else {
                Read::Exists
            })),
            result => result,
        },
        "XREAD" | "XREADGROUP" => streams(args, head == "XREADGROUP"),
        "GEORADIUS" | "GEORADIUSBYMEMBER" => radius(args, head == "GEORADIUSBYMEMBER"),
        "DEL" | "TOUCH" | "UNLINK" | "WATCH" | "PFCOUNT" | "PFMERGE" | "SINTER" | "SUNION"
        | "SDIFF" | "SINTERSTORE" | "SUNIONSTORE" | "SDIFFSTORE" => keys(args.iter().skip(1)),
        "MSET" | "MSETNX" if args.len() % 2 == 1 => keys(args.iter().skip(1).step_by(2)),
        "MSET" | "MSETNX" => Err(INVALID),
        "MSETEX" => {
            let count = args
                .get(1)
                .and_then(|n| std::str::from_utf8(n).ok())
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or(INVALID)?;
            if count == 0 || count > args.len().saturating_sub(2) / 2 {
                return Err(INVALID);
            }
            keys(args[2..].iter().step_by(2).take(count))
        }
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
        | "DELEX"
        | "DIGEST"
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
        | "HGETDEL"
        | "HGETEX"
        | "HSETEX"
        | "HEXPIRE"
        | "HPEXPIRE"
        | "HEXPIREAT"
        | "HPEXPIREAT"
        | "HPERSIST"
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
        | "XACKDEL"
        | "XDELEX"
        | "XCLAIM"
        | "XAUTOCLAIM"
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

#[cfg(test)]
mod tests {
    use super::*;

    fn route(text: &str) -> Result<Target, &'static str> {
        let tokens = text
            .split_whitespace()
            .map(|s| s.as_bytes().to_vec())
            .collect::<Vec<_>>();
        target(text.split_whitespace().next().unwrap(), &tokens)
    }

    #[test]
    fn module_inspection_routes_only_the_key_even_when_items_hash_elsewhere() {
        for input in [
            "TS.REVRANGE foo - + COUNT 10",
            "CMS.QUERY foo a b c",
            "BF.MEXISTS foo bar baz",
            "TDIGEST.INFO foo",
            "FT.SUGGET foo other MAX 3 WITHSCORES",
            "FT.SUGLEN foo",
            "JSON.DEBUG MEMORY foo $",
        ] {
            assert_eq!(route(input), Ok(Target::Slot(slot(b"foo"))), "{input}");
        }
        assert_eq!(route("BF.MEXISTS"), Err(INVALID));
        assert_eq!(route("CMS.MERGE foo 2 bar baz"), Ok(Target::Lookup));
    }

    #[test]
    fn only_point_reads_can_span_slots() {
        assert_eq!(route("MGET foo bar"), Ok(Target::Scatter(Read::Mget)));
        assert_eq!(
            route("EXISTS bar foo bar"),
            Ok(Target::Scatter(Read::Exists))
        );
        assert_eq!(route("MGET a{foo} b{foo}"), Ok(Target::Slot(slot(b"foo"))));
        for input in [
            "MSETEX 2 foo 1 bar 2 PX 50",
            "UNLINK foo bar",
            "TOUCH foo bar",
            "JSON.MGET foo bar $",
            "WATCH foo bar",
        ] {
            assert_eq!(route(input), Err(CROSS_SLOT), "{input}");
        }
        assert_eq!(
            route("MSETEX 2 a{foo} bar b{foo} 2 NX PX 50"),
            Ok(Target::Slot(slot(b"foo")))
        );
        assert!(route("MSETEX 10 foo bar").is_err());
    }

    #[test]
    fn stream_routing_excludes_group_names_ids_and_options_and_bounds_the_whole_read() {
        let foo = Ok(Target::Slot(slot(b"foo")));
        assert_eq!(route("XREAD COUNT 1 STREAMS foo 0"), foo);
        assert_eq!(route("XREAD STREAMS foo 0"), foo);
        assert_eq!(
            route("XREADGROUP GROUP STREAMS COUNT COUNT 1 NOACK STREAMS a{foo} b{foo} > >"),
            foo
        );
        assert_eq!(
            route("XREADGROUP GROUP bar g COUNT 2 CLAIM 50 STREAMS foo >"),
            foo
        );
        assert_eq!(route("XREAD COUNT 1 STREAMS foo bar 0 0"), Err(CROSS_SLOT));
        for bad in [
            "XREAD COUNT 1 BLOCK 0 STREAMS foo 0",
            "XREAD COUNT 0 STREAMS foo 0",
            "XREAD COUNT 5001 STREAMS a{foo} b{foo} 0 0",
            "XREAD COUNT 1 STREAMS foo bar 0",
            "XREADGROUP COUNT 2 STREAMS foo >",
        ] {
            assert!(route(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn geo_destinations_are_keys_but_member_names_are_data() {
        assert_eq!(
            route("GEORADIUS foo 2 3 10 km COUNT 5 ANY STORE bar"),
            Err(CROSS_SLOT)
        );
        assert_eq!(
            route("GEORADIUSBYMEMBER foo STORE 10 km STOREDIST bar"),
            Err(CROSS_SLOT)
        );
        assert_eq!(
            route("GEORADIUSBYMEMBER foo bar 10 km STORE d{foo}"),
            Ok(Target::Slot(slot(b"foo")))
        );
        assert!(route("GEORADIUS foo 1 2 10 km STORE").is_err());
    }
}
