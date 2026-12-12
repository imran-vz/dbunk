//! A whole collection assignment and its LWT predicate use the same typed
//! literal encoder. Never splice a displayed CQL fragment into a statement.
use super::{Column, INVALID, MAX_VALUE, UNSUPPORTED};
use std::collections::HashSet;

const SYNTAX: &str = "Enter a JSON array for a Cassandra list or set, or a JSON object for a map. Use only non-null scalar elements";
const EMPTY: &str =
    "An empty collection cannot safely guard a Cassandra row. Use NULL to clear a collection";
const TOO_LARGE: &str = "Review collections with at most 4,096 entries and 64 KiB of encoded data";

#[derive(Clone, Copy)]
enum Collection<'a> {
    List(&'a str),
    Set(&'a str),
    Map(&'a str, &'a str),
}

fn scalar(ty: &str) -> Result<&str, String> {
    match ty.trim() {
        // Only types whose nested Display form in scylla-cql is reversible.
        ty @ ("ascii" | "text" | "varchar" | "boolean" | "tinyint" | "smallint" | "int"
        | "bigint" | "uuid" | "timeuuid" | "inet" | "blob") => Ok(ty),
        _ => Err(UNSUPPORTED.into()),
    }
}

fn collection(column: &Column) -> Result<Collection<'_>, String> {
    // Do not infer a partition/clustering key from a rendered collection.
    if column.key.is_some() || !column.writable {
        return Err(UNSUPPORTED.into());
    }
    let ty = column.ty.trim();
    let ty = match ty.strip_prefix("frozen<") {
        Some(inner) => inner.strip_suffix('>').ok_or(UNSUPPORTED)?.trim(),
        None => ty,
    };
    let (kind, args) = ty
        .strip_suffix('>')
        .and_then(|s| s.split_once('<'))
        .ok_or(UNSUPPORTED)?;
    match kind {
        "list" => Ok(Collection::List(scalar(args)?)),
        "set" => Ok(Collection::Set(scalar(args)?)),
        "map" => {
            let (key, value) = args.split_once(',').ok_or(UNSUPPORTED)?;
            Ok(Collection::Map(scalar(key)?, scalar(value)?))
        }
        _ => Err(UNSUPPORTED.into()),
    }
}

pub(super) fn check_null(column: &Column) -> Result<(), String> {
    if column.ty.contains('<') {
        collection(column)?;
    }
    Ok(())
}

// In the driver's CQL display, two adjacent apostrophes encode one
// apostrophe. Backslashes, commas, braces and colons in strings are data.
fn quoted(input: &mut &str) -> Result<String, String> {
    *input = input.strip_prefix('\'').ok_or(SYNTAX)?;
    let mut text = String::new();
    loop {
        let (chunk, rest) = input.split_once('\'').ok_or(SYNTAX)?;
        text.push_str(chunk);
        if let Some(rest) = rest.strip_prefix('\'') {
            text.push('\'');
            *input = rest;
        } else {
            *input = rest;
            return Ok(text);
        }
    }
}

fn json_string(input: &mut &str) -> Result<String, String> {
    let source = *input;
    let mut stream = serde_json::Deserializer::from_str(source).into_iter::<String>();
    let text = stream.next().ok_or(SYNTAX)?.map_err(|_| SYNTAX)?;
    *input = &source[stream.byte_offset()..];
    Ok(text)
}

fn element(
    column: &Column,
    ty: &str,
    input: &mut &str,
    json: bool,
    key: bool,
) -> Result<String, String> {
    *input = input.trim_start();
    let integer = matches!(ty, "tinyint" | "smallint" | "int" | "bigint");
    let token = if json && (key || (!integer && ty != "boolean")) {
        json_string(input)?
    } else if !json && matches!(ty, "text" | "varchar" | "ascii" | "inet") {
        quoted(input)?
    } else {
        let end = input.find([',', ':']).unwrap_or(input.len());
        let (word, rest) = input.split_at(end);
        *input = rest;
        word.trim_end().to_string()
    };
    // No floating point intermediary for JSON numbers, even above 2^53.
    if integer && !token.parse::<i64>().is_ok_and(|v| v.to_string() == token) {
        return Err(INVALID.into());
    }
    if ty == "inet"
        && token
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.to_ipv4_mapped().is_some())
    {
        return Err(UNSUPPORTED.into());
    }
    column.scalar(false, ty, &token, false)
}

pub(super) fn encode(column: &Column, value: &str, new: bool) -> Result<String, String> {
    if value.len() > MAX_VALUE {
        return Err(TOO_LARGE.into());
    }
    let kind = collection(column)?;
    let value = value.trim();
    // Editing the original CQL display directly is allowed too. Never mix
    // quoting rules within a collection or accept CQL functions/expressions.
    let array = value.starts_with('[');
    let (open, close) = match kind {
        Collection::List(_) => ('[', ']'),
        Collection::Set(_) if new && array => ('[', ']'),
        _ => ('{', '}'),
    };
    let mut input = value
        .strip_prefix(open)
        .and_then(|s| s.strip_suffix(close))
        .ok_or(SYNTAX)?
        .trim();
    // Cassandra can treat an empty multi-cell value as absent for IF =.
    // Empty cells cannot serve as evidence that the clustering row exists.
    if input.is_empty() {
        return Err(EMPTY.into());
    }
    let json = new
        && match kind {
            Collection::Set(_) => array,
            _ => input.starts_with('"'),
        };
    let mut entries = Vec::new();
    let mut distinct = HashSet::new();
    loop {
        if entries.len() == 4096 {
            return Err(TOO_LARGE.into());
        }
        let item = match kind {
            Collection::Map(key, ty) => {
                let name = element(column, key, &mut input, json, true)?;
                if !distinct.insert(name.clone()) {
                    return Err("Duplicate Cassandra map key".into());
                }
                input = input.trim_start().strip_prefix(':').ok_or(SYNTAX)?;
                let value = element(column, ty, &mut input, json, false)?;
                format!("{name}:{value}")
            }
            Collection::List(ty) | Collection::Set(ty) => {
                let item = element(column, ty, &mut input, json, false)?;
                if matches!(kind, Collection::Set(_)) && !distinct.insert(item.clone()) {
                    return Err("Duplicate Cassandra set element".into());
                }
                item
            }
        };
        entries.push(item);
        input = input.trim_start();
        if input.is_empty() {
            break;
        }
        input = input.strip_prefix(',').ok_or(SYNTAX)?;
    }
    // A map or set reordered by the user is still the same value. Avoid a
    // needless overwrite (which would reset any element-level TTLs).
    let result = match kind {
        Collection::List(_) => format!("[{}]", entries.join(",")),
        _ => {
            entries.sort_unstable();
            format!("{{{}}}", entries.join(","))
        }
    };
    if result.len() > MAX_VALUE {
        return Err(TOO_LARGE.into());
    }
    Ok(result)
}
