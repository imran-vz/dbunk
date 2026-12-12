//! RediSearch read subset. The module parses an index and a query, followed
//! by options. PARAMS values are opaque bytes and may themselves spell LIMIT.
use super::RedisSession;
use redis::Value;

#[path = "redis_session_aggregate.rs"]
mod aggregate;

const SYNTAX: &str = "Use FT.SEARCH index query NOCONTENT LIMIT offset count with optional SORTBY, TIMEOUT, PARAMS and DIALECT";
const PAGE: &str = "Use a search offset up to 1000000 and a count up to 200";
const PARAMS: &str = "Use PARAMS with 1 to 64 name/value pairs and DIALECT 2, 3 or 4";
const INVALID: &str = "Unexpected Redis Search reply. Check the index and module version";
const MAX_OFFSET: usize = 1_000_000;
const MAX_COUNT: usize = 200;

pub(super) enum Read {
    Indexes,
    Info,
    Aggregate {
        count: usize,
    },
    Search {
        at: usize,
        offset: usize,
        count: usize,
    },
}

fn number(token: &[u8]) -> Option<usize> {
    if !token.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(token).ok()?.parse().ok()
}

pub(super) fn parse(tokens: &[Vec<u8>]) -> Result<Option<Read>, &'static str> {
    let Some(head) = tokens.first() else {
        return Ok(None);
    };
    if head.eq_ignore_ascii_case(b"FT._LIST") {
        return if tokens.len() == 1 {
            Ok(Some(Read::Indexes))
        } else {
            Err("Use FT._LIST without arguments")
        };
    }
    let info = head.eq_ignore_ascii_case(b"FT.INFO");
    let aggregate = head.eq_ignore_ascii_case(b"FT.AGGREGATE");
    if !info && !aggregate && !head.eq_ignore_ascii_case(b"FT.SEARCH") {
        return Ok(None);
    }
    if !tokens
        .get(1)
        .is_some_and(|s| (1..=4096).contains(&s.len()) && !s.contains(&0))
    {
        return Err("Supply a Redis Search index name of 1 to 4096 bytes");
    }
    if info {
        return if tokens.len() == 2 {
            Ok(Some(Read::Info))
        } else {
            Err("Use FT.INFO index")
        };
    }
    let syntax = if aggregate { aggregate::SYNTAX } else { SYNTAX };
    if tokens.get(2).is_none_or(Vec::is_empty) {
        return Err(syntax);
    }
    let mut no_content = false;
    let mut grouped = false;
    let mut limit = None;
    let mut dialect = None;
    let mut params = false;
    let mut sort = false;
    let mut timeout = false;
    let mut i = 3;
    while let Some(option) = tokens.get(i) {
        i += 1;
        let value = |pos: usize| tokens.get(pos).ok_or(syntax);
        if option.eq_ignore_ascii_case(b"GROUPBY") && aggregate && !grouped && limit.is_none() {
            i = aggregate::pipeline(tokens, i)?;
            grouped = true;
        } else if option.eq_ignore_ascii_case(b"NOCONTENT") && !aggregate && !no_content {
            no_content = true;
        } else if option.eq_ignore_ascii_case(b"LIMIT") && limit.is_none() {
            let page = if aggregate { aggregate::PAGE } else { PAGE };
            let offset = number(value(i)?).ok_or(page)?;
            let count = number(value(i + 1)?).ok_or(page)?;
            limit = Some(if aggregate {
                aggregate::page(offset, count)?
            } else if offset > MAX_OFFSET || count > MAX_COUNT {
                return Err(PAGE);
            } else {
                Read::Search {
                    at: i,
                    offset,
                    count,
                }
            });
            i += 2;
        } else if option.eq_ignore_ascii_case(b"SORTBY") && !aggregate && !sort {
            if value(i)?.is_empty() {
                return Err(SYNTAX);
            }
            i += 1;
            if tokens.get(i).is_some_and(|order| {
                order.eq_ignore_ascii_case(b"ASC") || order.eq_ignore_ascii_case(b"DESC")
            }) {
                i += 1
            }
            sort = true;
        } else if option.eq_ignore_ascii_case(b"PARAMS") && !params {
            let n = number(value(i)?)
                .filter(|n| (2..=128).contains(n) && n.is_multiple_of(2))
                .ok_or(PARAMS)?;
            i += 1;
            let pairs = tokens.get(i..i + n).ok_or(PARAMS)?;
            if pairs
                .as_chunks::<2>()
                .0
                .iter()
                .any(|pair| pair[0].is_empty() || pair[0].contains(&0))
            {
                return Err(PARAMS);
            }
            params = true;
            i += n;
        } else if option.eq_ignore_ascii_case(b"DIALECT") && dialect.is_none() {
            dialect = Some(
                number(value(i)?)
                    .filter(|n| (1..=4).contains(n))
                    .ok_or(syntax)?,
            );
            i += 1;
        } else if option.eq_ignore_ascii_case(b"TIMEOUT") && !timeout {
            number(value(i)?)
                .filter(|n| (1..=5000).contains(n))
                .ok_or("Use a Redis Search timeout between 1 and 5000 ms")?;
            timeout = true;
            i += 1;
        } else {
            return Err(syntax);
        }
    }
    if params && dialect.unwrap_or(1) < 2 {
        return Err(PARAMS);
    }
    if !(no_content || grouped && timeout) {
        return Err(syntax);
    }
    limit.map(Some).ok_or(syntax)
}

impl RedisSession {
    /// Move just the offset. Reuse the exact query, binary parameters and
    /// sort options accepted by the command policy. Never replay other commands.
    pub fn search_page(
        tokens: &[Vec<u8>],
        total: u64,
        returned: usize,
        next: bool,
    ) -> Option<Vec<Vec<u8>>> {
        let Read::Search { at, offset, count } = parse(tokens).ok()?? else {
            return None;
        };
        if count == 0 || returned > count {
            return None;
        }
        let new = if next {
            let new = offset.checked_add(count)?;
            if returned < count || new > MAX_OFFSET || new as u64 >= total {
                return None;
            }
            new
        } else {
            if offset == 0 {
                return None;
            }
            offset.saturating_sub(count)
        };
        let mut result = tokens.to_vec();
        result[at] = new.to_string().into_bytes();
        Some(result)
    }
}

fn field(value: &Value, name: &str) -> bool {
    match value {
        Value::SimpleString(s) => s == name,
        Value::BulkString(bytes) => bytes.as_slice() == name.as_bytes(),
        _ => false,
    }
}

fn pair(map: &mut Vec<(Value, Value)>, name: &str) -> Option<Value> {
    let at = map.iter().position(|(key, _)| field(key, name))?;
    Some(map.swap_remove(at).1)
}

/// RESP2 uses [total, id, ...]. RESP3 wraps each id in a map and can
/// include partial-result warnings. Never present a warned page as complete.
impl Read {
    pub(super) fn normalize(self, reply: Value) -> Result<Value, &'static str> {
        let count = match self {
            Self::Search { count, .. } | Self::Aggregate { count } => count,
            _ => return Ok(reply),
        };
        let values = match reply {
            Value::Array(values) if matches!(self, Self::Aggregate { .. }) => {
                return aggregate::resp2(values, count);
            }
            Value::Array(values) => values,
            Value::Map(mut map) => {
                for name in ["error", "warning", "warnings"] {
                    if pair(&mut map, name).is_some_and(|warning| {
                        !matches!(warning,Value::Array(ref v) if v.is_empty())
                            && !matches!(warning, Value::Nil)
                    }) {
                        return Err("Redis Search reported incomplete results. Narrow the query or check the timeout");
                    }
                }
                let total = pair(&mut map, "total_results").ok_or(INVALID)?;
                let Value::Array(results) = pair(&mut map, "results").ok_or(INVALID)? else {
                    return Err(INVALID);
                };
                if results.len() > count {
                    return Err(INVALID);
                }
                if matches!(self, Self::Aggregate { .. }) {
                    return aggregate::resp3(results);
                }
                let mut values = Vec::with_capacity(results.len() + 1);
                values.push(total);
                for hit in results {
                    values.push(match hit {
                        Value::Map(mut hit) => pair(&mut hit, "id").ok_or(INVALID)?,
                        id => id,
                    });
                }
                values
            }
            _ => return Err(INVALID),
        };
        let [Value::Int(total), keys @ ..] = values.as_slice() else {
            return Err(INVALID);
        };
        if *total < keys.len() as i64
            || keys.len() > count
            || keys
                .iter()
                .any(|k| !matches!(k, Value::BulkString(_) | Value::SimpleString(_)))
        {
            return Err(INVALID);
        }
        Ok(Value::Array(values))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{admit, RedisConsoleOutcome, RedisPolicy};
    use super::*;

    fn words(text: &str) -> Vec<Vec<u8>> {
        text.split_whitespace()
            .map(|word| word.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn only_bounded_search_reads_bypass_write_confirmation() {
        let readonly = RedisPolicy {
            read_only: true,
            confirm_writes: true,
        };
        for command in [
            "ft._list",
            "FT.INFO pets",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 0",
            "FT.SEARCH pets @name:$n NOCONTENT SORTBY age ASC TIMEOUT 2000 LIMIT 1 200 PARAMS 2 n Spot DIALECT 2",
            "FT.AGGREGATE pets @name:$n TIMEOUT 2000 GROUPBY 0 REDUCE COUNT 0 AS n REDUCE SUM 1 @age AS years LIMIT 0 1 PARAMS 2 n WITHCURSOR DIALECT 2",
            "ft.aggregate pets * timeout 1 groupby 1 @color reduce avg 1 @age as mean sortby 2 @mean DESC MAX 100 LIMIT 0 64",
        ] {
            assert_eq!(admit(&words(command),false,readonly,false), None, "{command}");
            assert!(matches!(admit(&words(command),false,readonly,true), Some(RedisConsoleOutcome::Refused { .. })));
        }
        for command in [
            "FT.CREATE pets SCHEMA name TEXT",
            "FT._LIST EXTRA",
            "FT.INFO",
            "FT.INFO pets OTHER",
            "FT.SEARCH pets * LIMIT 0 1",
            "FT.SEARCH pets * NOCONTENT",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 201",
            "FT.SEARCH pets * NOCONTENT LIMIT 1000001 1",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 1 LIMIT 0 1",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 1 TIMEOUT 0",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 1 PARAMS 2 x y",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 1 PARAMS 3 x y z DIALECT 2",
            "FT.SEARCH pets * NOCONTENT LIMIT 0 1 RETURN 1 secret",
            "FT.AGGREGATE pets * GROUPBY 0 REDUCE COUNT 0 AS n LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS n LIMIT 0 65",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS n LIMIT 0 1 WITHCURSOR",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS n LIMIT 0 1 LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE TOLIST 1 @name AS n LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE SUM 2 @age LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS n SORTBY 2 @n LIMIT 0 1",
            "FT.AGGREGATE pets * TIMEOUT 20 GROUPBY 0 REDUCE COUNT 0 AS n PARAMS 2 key LIMIT DIALECT 2",
            "FT.AGGREGATE pets * TIMEOUT 20 LIMIT 0 1 GROUPBY 0 REDUCE COUNT 0 AS n",
            "FT.AGGREGATE pets * TIMEOUT 20 NOCONTENT LIMIT 0 1",
        ] {
            assert!(
                matches!(
                    admit(&words(command), true, readonly, false),
                    Some(RedisConsoleOutcome::Refused { .. })
                ),
                "{command}"
            );
        }
    }

    #[test]
    fn aggregate_rows_exclude_undefined_totals_and_reject_partial_results() {
        let read = || Read::Aggregate { count: 1 };
        let name = Value::BulkString(b"n".to_vec());
        let count = Value::BulkString(b"5".to_vec());
        let row = Value::Array(vec![name.clone(), count.clone()]);
        let resp2 = Value::Array(vec![Value::Int(0), row.clone()]);
        assert_eq!(
            read().normalize(resp2).unwrap(),
            Value::Array(vec![row.clone()])
        );
        assert!(read()
            .normalize(Value::Array(vec![Value::Int(1), row.clone(), row]))
            .is_err());
        let attrs = Value::Map(vec![(name, count)]);
        let resp3 = |warnings| {
            Value::Map(vec![
                (Value::SimpleString("total_results".into()), Value::Int(1)),
                (
                    Value::SimpleString("results".into()),
                    Value::Array(vec![Value::Map(vec![(
                        Value::SimpleString("extra_attributes".into()),
                        attrs.clone(),
                    )])]),
                ),
                (
                    Value::SimpleString("warning".into()),
                    Value::Array(warnings),
                ),
            ])
        };
        assert_eq!(
            read().normalize(resp3(vec![])).unwrap(),
            Value::Array(vec![attrs.clone()])
        );
        assert!(read()
            .normalize(resp3(vec![Value::SimpleString("timeout".into())]))
            .is_err());
    }

    #[test]
    fn paging_moves_only_the_offset_and_preserves_opaque_parameters() {
        let mut tokens =
            words("FT.SEARCH idx @name:$n NOCONTENT PARAMS 4 n LIMIT vec data LIMIT 0 2 DIALECT 2");
        tokens[9] = vec![255, 0, 32];
        let next = RedisSession::search_page(&tokens, 3, 2, true).unwrap();
        assert_eq!(next[11], b"2");
        assert_eq!(
            RedisSession::search_page(&next, 3, 1, false).unwrap(),
            tokens
        );
        assert!(RedisSession::search_page(&tokens, 3, 1, true).is_none());
        assert!(RedisSession::search_page(&next, 4, 2, true).is_none());
        assert!(RedisSession::search_page(&words("DEL k"), 3, 1, true).is_none());
    }

    #[test]
    fn resp3_documents_are_normalized_and_partial_pages_are_rejected() {
        let read = || {
            parse(&words("FT.SEARCH idx * NOCONTENT LIMIT 0 1"))
                .unwrap()
                .unwrap()
        };
        let id = Value::BulkString(vec![255, 0]);
        let expected = Value::Array(vec![Value::Int(2), id.clone()]);
        assert_eq!(read().normalize(expected.clone()).unwrap(), expected);
        let page = |warnings| {
            Value::Map(vec![
                (Value::SimpleString("total_results".into()), Value::Int(2)),
                (
                    Value::BulkString(b"results".to_vec()),
                    Value::Array(vec![Value::Map(vec![(
                        Value::SimpleString("id".into()),
                        id.clone(),
                    )])]),
                ),
                (
                    Value::SimpleString("warning".into()),
                    Value::Array(warnings),
                ),
            ])
        };
        assert_eq!(read().normalize(page(vec![])).unwrap(), expected);
        assert!(read()
            .normalize(page(vec![Value::SimpleString("timeout".into())]))
            .is_err());
        assert!(read()
            .normalize(Value::Array(vec![Value::Int(2), id.clone(), id]))
            .is_err());
    }
}
