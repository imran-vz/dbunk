//! A small closed grammar for typed VALUES literals. Never splice an input
//! expression into the generated SELECT. Each column must have a single
//! signature, including its precision and timezone, across the entire batch.
use super::{Token, UNSUPPORTED};
use crate::clickhouse::temporal;

const INVALID: &str =
    "Invalid or inexact ClickHouse typed literal. Use an explicit time zone for timestamps";
type Parsed<T> = Result<T, &'static str>;

fn scale(token: &Token, max: usize) -> Parsed<usize> {
    let Token::Number(raw, false) = token else {
        return Err(INVALID);
    };
    raw.parse::<usize>()
        .ok()
        .filter(|n| *n <= max)
        .ok_or(INVALID)
}

fn timestamp(value: &str, precision: Option<usize>, zone: &str) -> Parsed<(String, String)> {
    let zone = zone.parse::<klickhouse::Tz>().map_err(|_| INVALID)?;
    let utc = temporal::utc(value, precision, Some(zone)).ok_or(INVALID)?;
    let (ty, instant) = match precision {
        Some(p) => (
            format!("DateTime64({p},'{zone}')"),
            temporal::datetime64_expr(&utc, p).ok_or(INVALID)?,
        ),
        None => (
            format!("DateTime('{zone}')"),
            format!("toDateTime('{utc}','UTC')"),
        ),
    };
    let expr = if zone == klickhouse::Tz::UTC {
        instant
    } else {
        format!("toTimeZone({instant},'{zone}')")
    };
    Ok((ty, expr))
}

fn decimal(name: &str, value: &str, places: &Token) -> Parsed<(String, String)> {
    let precision = match name {
        "toDecimal32" => 9,
        "toDecimal64" => 18,
        "toDecimal128" => 38,
        "toDecimal256" => 76,
        _ => return Err(UNSUPPORTED),
    };
    let places = scale(places, precision)?;
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty()
        || unsigned.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|c| c.is_ascii_digit())
        || fraction.len() > places
        || whole.trim_start_matches('0').len() > precision - places
    {
        return Err(INVALID);
    }
    Ok((
        format!("{name}({places})"),
        format!("{name}('{value}',{places})"),
    ))
}

pub(super) fn parse(name: &str, tokens: &mut &[Token]) -> Parsed<(String, String)> {
    use Token::{Comma, SingleQuotedString as Text};
    let args = tokens.strip_prefix(&[Token::LParen]).ok_or(UNSUPPORTED)?;
    let end = args
        .iter()
        .take(6)
        .position(|t| *t == Token::RParen)
        .ok_or(UNSUPPORTED)?;
    *tokens = &args[end + 1..];
    let (ty, expr) = match (name, &args[..end]) {
        ("toDate" | "toDate32", [Text(text)]) if temporal::date(text, name == "toDate32") => {
            (name.to_owned(), format!("{name}('{text}')"))
        }
        ("toTime", [Text(text)]) if temporal::clock(text, 0, false) => {
            (name.to_owned(), format!("toTime('{text}')"))
        }
        ("toTime64", [Text(text), Comma, p]) => {
            let p = scale(p, 9)?;
            if !temporal::clock(text, p, false) {
                return Err(INVALID);
            }
            (format!("Time64({p})"), format!("toTime64('{text}',{p})"))
        }
        ("toDateTime", [Text(text), Comma, Text(zone)]) => timestamp(text, None, zone)?,
        ("toDateTime64", [Text(text), Comma, p, Comma, Text(zone)]) => {
            timestamp(text, Some(scale(p, 9)?), zone)?
        }
        ("toDecimal32" | "toDecimal64" | "toDecimal128" | "toDecimal256", [Text(n), Comma, p]) => {
            decimal(name, n, p)?
        }
        ("toUUID", [Text(value)]) => {
            let uuid = uuid::Uuid::parse_str(value).map_err(|_| INVALID)?;
            (name.to_owned(), format!("toUUID('{uuid}')"))
        }
        ("toIPv4" | "toIPv6", [Text(value)]) => {
            let ip = value.parse::<std::net::IpAddr>().map_err(|_| INVALID)?;
            if ip.is_ipv4() != (name == "toIPv4") {
                return Err(INVALID);
            }
            (name.to_owned(), format!("{name}('{ip}')"))
        }
        _ => return Err(UNSUPPORTED),
    };
    Ok((ty, expr))
}
