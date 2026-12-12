//! Native console command policy (Plan 031 step 4).
//!
//! The console runs arbitrary commands on a dedicated connection, so this
//! module decides, without a server round trip, which commands are reads,
//! which could write, and which would break the session's request/reply
//! pairing or block it. Unknown commands are treated as writes: a read-only
//! connection fails closed, and a protected one asks for confirmation.

/// Commands that only read data or server state. Container commands
/// (`OBJECT`, `CONFIG`, …) are listed per subcommand in [`READ_SUBCOMMANDS`].
#[rustfmt::skip]
const READ_COMMANDS: &[&str] = &[
    // Keys and strings
    "GET", "MGET", "STRLEN", "GETRANGE", "SUBSTR", "EXISTS", "TYPE", "TTL", "PTTL",
    "EXPIRETIME", "PEXPIRETIME", "KEYS", "SCAN", "RANDOMKEY", "DUMP", "LCS",
    "GETBIT", "BITCOUNT", "BITPOS", "BITFIELD_RO", "SORT_RO",
    // Hashes
    "HGET", "HMGET", "HGETALL", "HKEYS", "HVALS", "HLEN", "HEXISTS", "HSTRLEN", "HSCAN",
    "HRANDFIELD", "HTTL", "HPTTL", "HEXPIRETIME", "HPEXPIRETIME",
    // Lists
    "LRANGE", "LLEN", "LINDEX", "LPOS",
    // Sets
    "SMEMBERS", "SISMEMBER", "SMISMEMBER", "SCARD", "SRANDMEMBER", "SSCAN", "SINTER",
    "SUNION", "SDIFF", "SINTERCARD",
    // Sorted sets
    "ZRANGE", "ZREVRANGE", "ZRANGEBYSCORE", "ZREVRANGEBYSCORE", "ZRANGEBYLEX",
    "ZREVRANGEBYLEX", "ZCARD", "ZCOUNT", "ZLEXCOUNT", "ZSCORE", "ZMSCORE", "ZRANK",
    "ZREVRANK", "ZSCAN", "ZRANDMEMBER", "ZINTER", "ZUNION", "ZDIFF", "ZINTERCARD",
    // Streams (blocking forms are refused separately)
    "XRANGE", "XREVRANGE", "XLEN", "XREAD", "XPENDING",
    // Geo and HyperLogLog
    "GEOPOS", "GEODIST", "GEOHASH", "GEORADIUS_RO", "GEORADIUSBYMEMBER_RO", "GEOSEARCH",
    "PFCOUNT",
    // Server and connection state
    "PING", "ECHO", "DBSIZE", "INFO", "TIME", "LASTSAVE", "ROLE", "SELECT", "COMMAND",
    "LOLWUT", "MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH",
    // RedisJSON reads
    "JSON.GET", "JSON.MGET", "JSON.TYPE", "JSON.STRLEN", "JSON.ARRLEN", "JSON.OBJKEYS",
    "JSON.OBJLEN", "JSON.ARRINDEX", "JSON.RESP",
];

/// Read-only scripting. The server refuses writes inside these, but a script
/// can still loop or scan for as long as the server lets it, so read-only
/// connections refuse them.
const READ_SCRIPTS: &[&str] = &["EVAL_RO", "EVALSHA_RO", "FCALL_RO"];

/// Single-key module reads with fixed-size replies or at most one scalar
/// per argument. The console caps the argument count before classification.
/// Range and suggestion reads require bounded counts below. Deliberately
/// exclude TS.MRANGE, TS.INFO (labels/rules), TOPK.LIST and dump commands.
#[rustfmt::skip]
pub(crate) fn single_key_module_read(head: &str) -> bool {
    matches!(head,
        "TS.GET" | "TS.RANGE" | "TS.REVRANGE" | "FT.SUGLEN" | "FT.SUGGET"
        | "BF.INFO" | "BF.CARD" | "BF.EXISTS" | "BF.MEXISTS"
        | "CF.INFO" | "CF.COUNT" | "CF.EXISTS" | "CF.MEXISTS"
        | "CMS.INFO" | "CMS.QUERY"
        | "TOPK.INFO" | "TOPK.QUERY" | "TOPK.COUNT"
        | "TDIGEST.INFO" | "TDIGEST.MIN" | "TDIGEST.MAX" | "TDIGEST.QUANTILE"
        | "TDIGEST.CDF" | "TDIGEST.RANK" | "TDIGEST.REVRANK" | "TDIGEST.BYRANK"
        | "TDIGEST.BYREVRANK" | "TDIGEST.TRIMMED_MEAN"
    )
}

/// The dictionary key and prefix can themselves be option names. Do not
/// request arbitrary payloads, or trust an implicit limit or duplicate MAX.
fn bounded_suggestions(tokens: &[String]) -> bool {
    let [_, _, prefix, options @ ..] = tokens else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }
    let mut options = options;
    let (mut fuzzy, mut scores, mut max) = (false, false, false);
    while let Some((option, rest)) = options.split_first() {
        options = rest;
        if option.eq_ignore_ascii_case("FUZZY") && !fuzzy {
            fuzzy = true;
        } else if option.eq_ignore_ascii_case("WITHSCORES") && !scores {
            scores = true;
        } else if option.eq_ignore_ascii_case("MAX") && !max {
            let Some((count, rest)) = options.split_first() else {
                return false;
            };
            if !count.bytes().all(|b| b.is_ascii_digit())
                || !matches!(count.parse::<u8>(), Ok(1..=10))
            {
                return false;
            }
            max = true;
            options = rest;
        } else {
            return false;
        }
    }
    max
}

/// Skip the key and timestamps. A COUNT following AGGREGATION is a
/// reducer name, not a sample limit. Never trust duplicate limits.
fn bounded_samples(tokens: &[String]) -> bool {
    // Older module versions scan the key for COUNT too, and can mistake
    // the starting timestamp for the sample limit. REDUCE belongs to
    // multi-series queries and can consume COUNT as a reducer name.
    if tokens.len() < 6
        || (tokens[1].eq_ignore_ascii_case("COUNT") && tokens[2] != "-")
        || tokens[2..].iter().any(|arg| {
            !arg.bytes().all(|b| b.is_ascii_graphic()) || arg.eq_ignore_ascii_case("REDUCE")
        })
    {
        return false;
    }
    let mut bounded = false;
    for (index, arg) in tokens.iter().enumerate().skip(4) {
        if !arg.eq_ignore_ascii_case("COUNT")
            || (index > 4 && tokens[index - 1].eq_ignore_ascii_case("AGGREGATION"))
        {
            continue;
        }
        if bounded
            || !tokens.get(index + 1).is_some_and(|limit| {
                limit.bytes().all(|b| b.is_ascii_digit())
                    && matches!(limit.parse::<u32>(), Ok(1..=10_000))
            })
        {
            return false;
        }
        bounded = true;
    }
    bounded
}

/// Read-only subcommands of container commands, as `"CONTAINER SUB"`.
#[rustfmt::skip]
const READ_SUBCOMMANDS: &[&str] = &[
    "OBJECT ENCODING", "OBJECT FREQ", "OBJECT IDLETIME", "OBJECT REFCOUNT", "OBJECT HELP",
    "MEMORY USAGE", "MEMORY STATS", "MEMORY DOCTOR", "MEMORY HELP",
    "CONFIG GET", "CONFIG HELP",
    "CLIENT LIST", "CLIENT INFO", "CLIENT GETNAME", "CLIENT ID", "CLIENT HELP",
    "SLOWLOG GET", "SLOWLOG LEN", "SLOWLOG HELP",
    "LATENCY LATEST", "LATENCY HISTORY", "LATENCY DOCTOR", "LATENCY HELP",
    "XINFO STREAM", "XINFO GROUPS", "XINFO CONSUMERS", "XINFO HELP",
    "PUBSUB CHANNELS", "PUBSUB NUMSUB", "PUBSUB NUMPAT", "PUBSUB SHARDCHANNELS",
    "PUBSUB SHARDNUMSUB",
    "SCRIPT EXISTS", "FUNCTION LIST", "FUNCTION STATS", "FUNCTION DUMP",
    "MODULE LIST", "ACL WHOAMI", "ACL CAT", "CLUSTER INFO", "CLUSTER NODES",
    "CLUSTER SLOTS", "CLUSTER SHARDS", "CLUSTER MYID",
];

/// Commands that wait server-side for data or replicas. The console has one
/// bounded request at a time, so these would only end in a timeout.
#[rustfmt::skip]
const BLOCKING_COMMANDS: &[&str] = &[
    "BLPOP", "BRPOP", "BLMOVE", "BRPOPLPUSH", "BLMPOP", "BZPOPMIN", "BZPOPMAX", "BZMPOP",
    "WAIT", "WAITAOF",
];

/// Commands that change the connection's protocol or reply stream.
#[rustfmt::skip]
const SESSION_BREAKING: &[&str] = &[
    "HELLO", "RESET", "QUIT", "SYNC", "PSYNC", "SSUBSCRIBE", "SUNSUBSCRIBE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleCommand {
    /// Reads only; runs under every policy.
    Read,
    /// A read-only script: cannot write, but runs unbounded server-side.
    /// Refused on read-only connections, runs without confirmation elsewhere.
    ReadScript,
    /// May write (or is unknown). Blocked on read-only connections and
    /// confirmed first on protected ones.
    Write,
    /// Never runs from the console.
    Refused(String),
}

/// Classifies one tokenized command. Pub/Sub and the destructive list are
/// checked by [`super::cli::guard`]; this adds what an owned console needs.
pub fn classify(tokens: &[String]) -> ConsoleCommand {
    let Some(first) = tokens.first() else {
        return ConsoleCommand::Refused("Empty command".into());
    };
    let head = first.to_uppercase();
    if BLOCKING_COMMANDS.contains(&head.as_str())
        || (matches!(head.as_str(), "XREAD" | "XREADGROUP")
            && tokens
                .iter()
                .skip(1)
                .any(|token| token.eq_ignore_ascii_case("BLOCK")))
    {
        return ConsoleCommand::Refused(format!(
            "{head} blocks the connection and is not available in the console"
        ));
    }
    let sub = tokens.get(1).map(|token| token.to_uppercase());
    if SESSION_BREAKING.contains(&head.as_str())
        || (head == "CLIENT" && sub.as_deref() == Some("REPLY"))
    {
        return ConsoleCommand::Refused(format!(
            "{head} would change this console's connection and is not available"
        ));
    }
    if READ_COMMANDS.contains(&head.as_str()) {
        return ConsoleCommand::Read;
    }
    if first.eq_ignore_ascii_case("JSON.DEBUG")
        && tokens
            .get(1)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("MEMORY"))
    {
        return if tokens.len() == 3
            || (tokens.len() == 4 && matches!(tokens[3].as_str(), "." | "$"))
        {
            ConsoleCommand::Read
        } else {
            ConsoleCommand::Refused("Use JSON.DEBUG MEMORY key for the whole document".into())
        };
    }
    if first.is_ascii() && single_key_module_read(&head) {
        if head == "FT.SUGGET" && !bounded_suggestions(tokens) {
            return ConsoleCommand::Refused(
                "Use FT.SUGGET key prefix MAX 1 to 10 with optional FUZZY and WITHSCORES".into(),
            );
        }
        if matches!(head.as_str(), "TS.RANGE" | "TS.REVRANGE") && !bounded_samples(tokens) {
            return ConsoleCommand::Refused(format!(
                "{head} needs one COUNT from 1 to 10000 to limit the sample reply"
            ));
        }
        return ConsoleCommand::Read;
    }
    if READ_SCRIPTS.contains(&head.as_str()) {
        return ConsoleCommand::ReadScript;
    }
    if let Some(sub) = sub {
        let pair = format!("{head} {sub}");
        if READ_SUBCOMMANDS.contains(&pair.as_str()) {
            return ConsoleCommand::Read;
        }
    }
    ConsoleCommand::Write
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn reads_are_case_insensitive_and_subcommand_aware() {
        assert_eq!(classify(&tokens("get user:1")), ConsoleCommand::Read);
        assert_eq!(classify(&tokens("hScan h 0")), ConsoleCommand::Read);
        assert_eq!(classify(&tokens("object encoding k")), ConsoleCommand::Read);
        assert_eq!(
            classify(&tokens("CONFIG GET maxmemory")),
            ConsoleCommand::Read
        );
        assert_eq!(
            classify(&tokens("XREAD COUNT 5 STREAMS s 0")),
            ConsoleCommand::Read
        );
    }

    #[test]
    fn writes_and_unknown_commands_fail_closed() {
        assert_eq!(classify(&tokens("SET k v")), ConsoleCommand::Write);
        assert_eq!(
            classify(&tokens("CONFIG SET maxmemory 1")),
            ConsoleCommand::Write
        );
        assert_eq!(classify(&tokens("OBJECT")), ConsoleCommand::Write);
        assert_eq!(classify(&tokens("EVAL return 1 0")), ConsoleCommand::Write);
        assert_eq!(classify(&tokens("FUTURECMD x")), ConsoleCommand::Write);
    }

    #[test]
    fn module_reads_do_not_grant_writes_or_unbounded_key_searches() {
        for text in [
            "bf.mexists f a b",
            "CF.COUNT filter a",
            "CMS.QUERY counts a b",
            "TOPK.INFO top",
            "TDIGEST.QUANTILE latencies 0.5 0.99",
            "TS.GET metrics LATEST",
            "JSON.DEBUG MEMORY profile",
            "json.debug memory key $",
            "FT.SUGLEN completions",
            "ft.sugget max MAX FUZZY MAX 10 WITHSCORES",
            "TS.REVRANGE count - + count 1",
            "TS.RANGE k - + FILTER_BY_VALUE 1 2 COUNT 100 AGGREGATION COUNT 1000",
        ] {
            assert_eq!(classify(&tokens(text)), ConsoleCommand::Read, "{text}");
        }
        for text in [
            "TS.ADD k * 42",
            "TS.MRANGE - + COUNT 1 FILTER a=b",
            "TS.INFO k DEBUG",
            "JSON.DEBUG OTHER key",
            "FT.SUGADD names Sample 1",
            "FT.SUGDEL names Sample",
            "BF.ADD f a",
            "CF.DEL f a",
            "CMS.INCRBY c a 1",
            "TOPK.LIST t",
            "TDIGEST.RESET d",
            "BF.SCANDUMP f 0",
            "BF.EXIſTS f a",
        ] {
            assert_eq!(classify(&tokens(text)), ConsoleCommand::Write, "{text}");
        }
        for text in [
            "TS.REVRANGE COUNT 1 +",
            "JSON.DEBUG MEMORY profile $..*",
            "FT.SUGGET key MAX",
            "FT.SUGGET key p MAX 0",
            "FT.SUGGET key p MAX 11",
            "FT.SUGGET key p MAX 1 MAX 2",
            "FT.SUGGET key p WITHPAYLOADS MAX 1",
            "TS.RANGE COUNT 1000000 + COUNT 1",
            "TS.RANGE k - + REDUCE COUNT 1",
            "TS.RANGE k - + COUNT\0 1000000 COUNT 1",
            "TS.RANGE k - + AGGREGATION COUNT 20",
            "TS.RANGE k - + COUNT 1 COUNT 99999",
            "TS.RANGE k - + COUNT 0",
            "TS.RANGE k - + COUNT -1",
            "TS.REVRANGE k - + COUNT 10001",
        ] {
            assert!(
                matches!(classify(&tokens(text)), ConsoleCommand::Refused(_)),
                "{text}"
            );
        }
    }

    #[test]
    fn read_only_scripts_are_their_own_class() {
        for text in ["EVAL_RO return 1 0", "evalsha_ro abc 0", "FCALL_RO f 0"] {
            assert_eq!(
                classify(&tokens(text)),
                ConsoleCommand::ReadScript,
                "{text}"
            );
        }
    }

    #[test]
    fn blocking_and_session_breaking_commands_are_refused() {
        for text in [
            "BLPOP q 0",
            "xread block 0 streams s $",
            "XREADGROUP GROUP g c BLOCK 10 STREAMS s >",
            "WAIT 1 0",
            "HELLO 3",
            "QUIT",
            "client reply off",
        ] {
            assert!(
                matches!(classify(&tokens(text)), ConsoleCommand::Refused(_)),
                "{text}"
            );
        }
        assert!(matches!(classify(&[]), ConsoleCommand::Refused(_)));
    }
}
