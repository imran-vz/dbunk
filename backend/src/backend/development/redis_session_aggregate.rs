//! A single grouping stage with scalar reducers. No server cursors, document
//! loading, list-valued reducers or arbitrary expressions.
use super::{number, Read, Value, INVALID};

pub(super) const SYNTAX: &str = "Use FT.AGGREGATE index query TIMEOUT ms GROUPBY n [@field ...] REDUCE function nargs [@field] AS name LIMIT offset count";
pub(super) const PAGE: &str = "Use an aggregate offset up to 10000 and a count from 1 to 64";
const REDUCERS: &str = "Use up to 8 reducers with AS names. Choose COUNT 0 or SUM, MIN, MAX, AVG, STDDEV or COUNT_DISTINCTISH with 1 @field";
const MAX_FIELDS: usize = 4;
const MAX_REDUCERS: usize = 8;
const MAX_COLUMNS: usize = MAX_FIELDS + MAX_REDUCERS;

pub(super) fn page(offset: usize, count: usize) -> Result<Read, &'static str> {
    // 64 rows of 12 name/value pairs fit the console's 2000-node budget.
    if offset > 10_000 || !(1..=64).contains(&count) {
        return Err(PAGE);
    }
    Ok(Read::Aggregate { count })
}

fn name(bytes: &[u8]) -> bool {
    (1..=128).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
}

fn field(bytes: &[u8]) -> bool {
    bytes.strip_prefix(b"@").is_some_and(name)
}

/// Starts at the GROUPBY count. Consume each argument by its declared
/// position so an alias can never supply a LIMIT or change the pipeline.
pub(super) fn pipeline(tokens: &[Vec<u8>], mut i: usize) -> Result<usize, &'static str> {
    let arg = |at: usize| tokens.get(at).map(Vec::as_slice).ok_or(SYNTAX);
    let groups = number(arg(i)?).filter(|&n| n <= MAX_FIELDS).ok_or(SYNTAX)?;
    i += 1;
    for _ in 0..groups {
        if !field(arg(i)?) {
            return Err(SYNTAX);
        }
        i += 1;
    }
    let mut reducers = 0;
    while arg(i)?.eq_ignore_ascii_case(b"REDUCE") {
        reducers += 1;
        if reducers > MAX_REDUCERS {
            return Err(REDUCERS);
        }
        let function = arg(i + 1)?;
        let arity = number(arg(i + 2)?).ok_or(REDUCERS)?;
        i += 3;
        if function.eq_ignore_ascii_case(b"COUNT") && arity == 0 {
            // COUNT takes no field.
        } else if arity == 1
            && ["SUM", "MIN", "MAX", "AVG", "STDDEV", "COUNT_DISTINCTISH"]
                .iter()
                .any(|f| function.eq_ignore_ascii_case(f.as_bytes()))
            && field(arg(i)?)
        {
            i += 1;
        } else {
            return Err(REDUCERS);
        }
        if !arg(i)?.eq_ignore_ascii_case(b"AS") || !name(arg(i + 1)?) {
            return Err(REDUCERS);
        }
        i += 2;
    }
    if reducers == 0 {
        return Err(REDUCERS);
    }
    if arg(i)?.eq_ignore_ascii_case(b"SORTBY") {
        let n = number(arg(i + 1)?)
            .filter(|n| (2..=8).contains(n) && n.is_multiple_of(2))
            .ok_or(SYNTAX)?;
        i += 2;
        for _ in 0..n / 2 {
            if !field(arg(i)?)
                || !(arg(i + 1)?.eq_ignore_ascii_case(b"ASC")
                    || arg(i + 1)?.eq_ignore_ascii_case(b"DESC"))
            {
                return Err(SYNTAX);
            }
            i += 2;
        }
        if arg(i)?.eq_ignore_ascii_case(b"MAX") {
            number(arg(i + 1)?)
                .filter(|n| (1..=10_000).contains(n))
                .ok_or(SYNTAX)?;
            i += 2;
        }
    }
    Ok(i)
}

// Redis documents the first RESP2 integer as undefined for aggregates.
// Return just the grouped rows in both protocols, never a fabricated total.
pub(super) fn resp2(values: Vec<Value>, count: usize) -> Result<Value, &'static str> {
    let mut rows = values.into_iter();
    if !matches!(rows.next(), Some(Value::Int(_))) || rows.len() > count {
        return Err(INVALID);
    }
    for row in rows.as_slice() {
        let Value::Array(columns) = row else {
            return Err(INVALID);
        };
        if columns.len() > MAX_COLUMNS * 2 || !columns.len().is_multiple_of(2) {
            return Err(INVALID);
        }
    }
    Ok(Value::Array(rows.collect()))
}

pub(super) fn resp3(results: Vec<Value>) -> Result<Value, &'static str> {
    let mut rows = Vec::with_capacity(results.len());
    for hit in results {
        let Value::Map(mut hit) = hit else {
            return Err(INVALID);
        };
        let Some(Value::Map(columns)) = super::pair(&mut hit, "extra_attributes") else {
            return Err(INVALID);
        };
        if columns.len() > MAX_COLUMNS {
            return Err(INVALID);
        }
        rows.push(Value::Map(columns));
    }
    Ok(Value::Array(rows))
}
