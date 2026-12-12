//! ClickHouse emits composite type names with optional field names and
//! quoted literals. Retain names for rendering while normalizing aliases
//! to their actual native column streams. Keep the original metadata intact.
use super::{columns::aggregate, protocol, Error};
use klickhouse::{Type, Tz};
use std::collections::HashSet;

// Geometry has a fixed discriminator order. MultiPoint is the newest
// alternative and consumes no bytes on servers that never emit its tag.
const GEOMETRY: &str =
    "Variant(LineString, MultiLineString, MultiPolygon, Point, Polygon, Ring, MultiPoint)";

pub(super) enum Encoding {
    Basic,
    Compact,
    Flattened,
}

pub(super) enum Layout {
    Scalar(Type),
    Aggregate(Box<aggregate::State>),
    UInt512,
    Int512,
    Decimal512(usize),
    Date32,
    Bool,
    Time(Option<usize>),
    Nothing,
    Json(Vec<String>),
    JsonText,
    Object {
        fields: Vec<(String, Self)>,
        typed: usize,
        shared: bool,
    },
    Dynamic,
    Shared,
    Nullable(Box<Self>),
    LowCardinality(Box<Self>),
    Array(Box<Self>),
    Map(Box<Self>, Box<Self>),
    Tuple(Vec<(Option<String>, Self)>),
    Variant(Vec<Self>, Encoding),
}

fn is_interval(name: &str) -> bool {
    matches!(
        name.strip_prefix("Interval"),
        Some(
            "Nanosecond"
                | "Microsecond"
                | "Millisecond"
                | "Second"
                | "Minute"
                | "Hour"
                | "Day"
                | "Week"
                | "Month"
                | "Quarter"
                | "Year"
        )
    )
}

fn invalid() -> Error {
    protocol("Invalid or unsupported ClickHouse type. Cast the value to String or use HTTP")
}

fn arguments(raw: &str) -> Result<Vec<&str>, Error> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    let mut bytes = raw.bytes().enumerate().peekable();
    while let Some((i, b)) = bytes.next() {
        if let Some(delim) = quote {
            if b == b'\\' {
                bytes.next().ok_or_else(invalid)?;
            } else if b == delim {
                if bytes.peek().is_some_and(|(_, next)| *next == delim) {
                    bytes.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match b {
            b'\'' | b'"' | b'\x60' => quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1).ok_or_else(invalid)?,
            b',' if depth == 0 => {
                result.push(raw[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    result.push(raw[start..].trim());
    if depth != 0 || quote.is_some() || result.iter().any(|s| s.is_empty()) {
        return Err(invalid());
    }
    Ok(result)
}

pub(super) fn field(raw: &str) -> Result<(Option<String>, &str), Error> {
    if let Some(delim @ ('"' | '\x60')) = raw.chars().next() {
        let mut name = String::new();
        let mut chars = raw[1..].char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                let (_, escaped) = chars.next().ok_or_else(invalid)?;
                if !matches!(escaped, '\\' | '"' | '\x60') {
                    return Err(invalid());
                }
                name.push(escaped);
            } else if c == delim {
                if chars.peek().is_some_and(|(_, next)| *next == delim) {
                    chars.next();
                    name.push(delim);
                } else {
                    let tail = &raw[i + 2..];
                    if name.is_empty() || !tail.starts_with(char::is_whitespace) {
                        return Err(invalid());
                    }
                    return Ok((Some(name), tail.trim_start()));
                }
            } else {
                name.push(c);
            }
        }
        return Err(invalid());
    }
    if let Some((name, rest)) = raw.split_once(char::is_whitespace) {
        if !name.contains('(') && !rest.trim_start().starts_with('(') {
            if !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(invalid());
            }
            return Ok((Some(name.to_owned()), rest.trim_start()));
        }
    }
    Ok((None, raw))
}

impl Layout {
    pub(super) fn parse(raw: &str, zone: Option<Tz>) -> Result<Self, Error> {
        if raw.len() > 4096 || raw.matches('(').count() > 64 {
            return Err(protocol("Oversized ClickHouse type description"));
        }
        Self::decode(raw, zone, 0)
    }

    fn decode(raw: &str, zone: Option<Tz>, depth: usize) -> Result<Self, Error> {
        if depth > 32 || raw.is_empty() {
            return Err(invalid());
        }
        let (name, args) = if let Some((name, tail)) = raw.split_once('(') {
            (
                name.trim_end(),
                Some(arguments(tail.strip_suffix(')').ok_or_else(invalid)?)?),
            )
        } else {
            (raw, None)
        };
        let child = |s: &str| Self::decode(s, zone, depth + 1);
        let boxed = |s: &str| child(s).map(Box::new);
        let ty = match (name, args.as_deref()) {
            ("UInt512", None) => Self::UInt512,
            ("Int512", None) => Self::Int512,
            ("Decimal512", Some([scale])) => {
                let scale = scale
                    .parse::<usize>()
                    .ok()
                    .filter(|s| *s <= 153)
                    .ok_or_else(invalid)?;
                Self::Decimal512(scale)
            }
            ("Date32", None) => Self::Date32,
            ("Enum8", Some(entries)) => Self::Scalar(Type::Enum8(super::labels::parse(entries)?)),
            ("Enum16", Some(entries)) => Self::Scalar(Type::Enum16(super::labels::parse(entries)?)),
            ("Decimal", Some([precision, scale])) => {
                let precision = precision.parse::<usize>().map_err(|_| invalid())?;
                let scale = scale.parse::<usize>().map_err(|_| invalid())?;
                if scale > precision {
                    return Err(invalid());
                }
                Self::Scalar(match precision {
                    1..=9 => Type::Decimal32(scale),
                    10..=18 => Type::Decimal64(scale),
                    19..=38 => Type::Decimal128(scale),
                    39..=76 => Type::Decimal256(scale),
                    77..=153 => return Ok(Self::Decimal512(scale)),
                    _ => return Err(invalid()),
                })
            }
            ("Bool", None) => Self::Bool,
            ("Time", None) => Self::Time(None),
            ("Time64", Some([scale])) => {
                let scale = scale
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= 9)
                    .ok_or_else(invalid)?;
                Self::Time(Some(scale))
            }
            ("Nothing", None) => Self::Nothing,
            // The per-block prefix determines the physical representation.
            // Defer typed paths since string encoding needs no nested decoder.
            ("JSON", args) => Self::Json(
                args.unwrap_or_default()
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
            ("Dynamic", None) => Self::Dynamic,
            ("Dynamic", Some([arg]))
                if arg
                    .strip_prefix("max_types=")
                    .and_then(|n| n.parse::<u8>().ok())
                    .is_some_and(|n| n <= 254) =>
            {
                Self::Dynamic
            }
            (name, None) if is_interval(name) => Self::Scalar(Type::Int64),
            ("Point", None) => child("Tuple(Float64, Float64)")?,
            ("Ring" | "LineString" | "MultiPoint", None) => Self::Array(boxed("Point")?),
            ("Polygon" | "MultiLineString", None) => Self::Array(boxed("Ring")?),
            ("MultiPolygon", None) => Self::Array(boxed("Polygon")?),
            ("Geometry", None) => child(GEOMETRY)?,

            ("Nullable", Some([arg])) => Self::Nullable(boxed(arg)?),
            ("LowCardinality", Some([arg])) => Self::LowCardinality(boxed(arg)?),
            ("Array", Some([arg])) => Self::Array(boxed(arg)?),
            ("Map", Some([key, value])) => Self::Map(boxed(key)?, boxed(value)?),
            ("SimpleAggregateFunction", Some([_, value])) => child(value)?,
            ("AggregateFunction", Some(args)) => {
                let args = args.strip_prefix(&["0"]).unwrap_or(args);
                let (name, types) = args.split_first().ok_or_else(aggregate::unsupported)?;
                if types.len() > 64 {
                    return Err(aggregate::unsupported());
                }
                let decoded = types
                    .iter()
                    .map(|ty| child(ty).map_err(|_| aggregate::unsupported()))
                    .collect::<Result<Vec<_>, _>>()?;
                Self::Aggregate(Box::new(aggregate::State::parse(name, decoded)?))
            }
            ("Tuple" | "Nested", Some(fields)) => {
                let mut names = HashSet::new();
                let mut members = Vec::with_capacity(fields.len());
                for field_type in fields {
                    let (key, ty) = field(field_type)?;
                    if let Some(label) = &key {
                        if !names.insert(label.clone()) {
                            return Err(invalid());
                        }
                    }
                    members.push((key, child(ty)?));
                }
                if !names.is_empty() && names.len() != fields.len() {
                    return Err(invalid());
                }
                if name == "Nested" {
                    if names.is_empty() {
                        return Err(invalid());
                    }
                    Self::Array(Box::new(Self::Tuple(members)))
                } else {
                    Self::Tuple(members)
                }
            }
            ("Variant", Some(types)) if !types.is_empty() && types.len() <= 255 => {
                let mut seen = HashSet::new();
                let mut layouts = Vec::with_capacity(types.len());
                for ty in types {
                    let variant = child(ty)?;
                    if !seen.insert(ty) || matches!(variant, Self::Nullable(_) | Self::Nothing) {
                        return Err(invalid());
                    }
                    layouts.push(variant);
                }
                Self::Variant(layouts, Encoding::Basic)
            }
            // A type with no explicit zone uses the timezone announced in
            // Hello (or the per-query session_timezone setting).
            ("DateTime", None) => Self::Scalar(Type::DateTime(zone.ok_or_else(invalid)?)),
            ("DateTime64", Some([scale])) => {
                let scale = scale
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= 9)
                    .ok_or_else(invalid)?;
                Self::Scalar(Type::DateTime64(scale, zone.ok_or_else(invalid)?))
            }
            _ => {
                let scalar = std::panic::catch_unwind(|| raw.parse::<Type>())
                    .map_err(|_| invalid())?
                    .map_err(|_| invalid())?;
                if matches!(
                    scalar,
                    Type::Decimal32(10..)
                        | Type::Decimal64(19..)
                        | Type::Decimal128(39..)
                        | Type::Decimal256(77..)
                        | Type::DateTime64(10.., _)
                        | Type::Array(_)
                        | Type::Map(..)
                        | Type::Tuple(_)
                        | Type::Nullable(_)
                        | Type::LowCardinality(_)
                ) {
                    return Err(invalid());
                }
                Self::Scalar(scalar)
            }
        };
        Ok(ty)
    }

    pub(super) fn quoted(&self) -> bool {
        match self {
            Self::Nullable(inner) | Self::LowCardinality(inner) => inner.quoted(),
            Self::Date32
            | Self::Time(_)
            | Self::Scalar(
                Type::String
                | Type::FixedString(_)
                | Type::Enum8(_)
                | Type::Enum16(_)
                | Type::Date
                | Type::DateTime(_)
                | Type::DateTime64(..)
                | Type::Uuid
                | Type::Ipv4
                | Type::Ipv6,
            ) => true,
            _ => false,
        }
    }
}
