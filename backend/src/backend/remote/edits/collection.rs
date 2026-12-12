//! A whole-value assignment and its LWT predicate share one typed literal
//! encoder. Never splice a displayed CQL fragment into a statement.
mod numeric;
mod types;
use super::{Column, INVALID, MAX_VALUE, UNSUPPORTED};
pub(super) use numeric::number;
use std::collections::HashSet;
pub(super) use types::{bind, needs_schema, Type};

const SYNTAX: &str = "Use JSON arrays for Cassandra lists, sets and tuples, or objects for maps and UDTs. Supply every tuple position and UDT field";
const EMPTY: &str = "An empty collection cannot safely guard a Cassandra row. Use NULL to clear it";
const TOO_LARGE: &str =
    "Review Cassandra values with at most 4,096 entries and 64 KiB of encoded data";

fn with_type<T>(column: &Column, f: impl FnOnce(&Type) -> Result<T, String>) -> Result<T, String> {
    if column.key.is_some() || !column.writable {
        return Err(UNSUPPORTED.into());
    }
    let parsed;
    let ty = match column.user_type.as_deref() {
        Some(ty) => ty,
        None => {
            parsed = Type::parse(&column.ty)?;
            &parsed
        }
    };
    if matches!(ty, Type::Scalar(_)) || !ty.editable() {
        return Err(UNSUPPORTED.into());
    }
    f(ty)
}

pub(super) fn check_null(column: &Column) -> Result<(), String> {
    if column.ty.contains('<') || column.user_type.is_some() || needs_schema(&column.ty) {
        with_type(column, |_| Ok(()))?;
    }
    Ok(())
}

fn quoted(input: &mut &str, quote: char) -> Result<String, String> {
    *input = input.strip_prefix(quote).ok_or(SYNTAX)?;
    let mut text = String::new();
    loop {
        let (chunk, rest) = input.split_once(quote).ok_or(SYNTAX)?;
        text.push_str(chunk);
        if let Some(rest) = rest.strip_prefix(quote) {
            text.push(quote);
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

pub(super) fn encode(column: &Column, value: &str, new: bool) -> Result<String, String> {
    if value.len() > MAX_VALUE {
        return Err(TOO_LARGE.into());
    }
    with_type(column, |ty| {
        // New values can also be an edit of the original CQL display. Choose
        // one syntax for the complete value, never one per nested element.
        let parse = |json| {
            let mut cursor = Cursor {
                input: value,
                column,
                json,
                remaining: 4096,
            };
            let encoded = cursor.value(ty, true)?;
            if !cursor.input.trim().is_empty() {
                return Err(SYNTAX.into());
            }
            if encoded.len() > MAX_VALUE {
                return Err(TOO_LARGE.into());
            }
            Ok(encoded)
        };
        parse(new && serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok())
    })
}

struct Cursor<'a> {
    input: &'a str,
    column: &'a Column,
    json: bool,
    remaining: usize,
}

impl Cursor<'_> {
    fn consume(&mut self, token: char) -> bool {
        self.input = self.input.trim_start();
        if let Some(next) = self.input.strip_prefix(token) {
            self.input = next;
            true
        } else {
            false
        }
    }

    fn require(&mut self, token: char) -> Result<(), String> {
        if !self.consume(token) {
            return Err(SYNTAX.into());
        }
        Ok(())
    }

    fn entry(&mut self) -> Result<(), String> {
        self.remaining = self.remaining.checked_sub(1).ok_or(TOO_LARGE)?;
        Ok(())
    }

    fn value(&mut self, ty: &Type, root: bool) -> Result<String, String> {
        match ty {
            Type::Scalar(ty) => self.scalar(ty, false),
            Type::Tuple(types) => {
                self.require(if self.json { '[' } else { '(' })?;
                let mut items = Vec::with_capacity(types.len());
                for (i, ty) in types.iter().enumerate() {
                    self.entry()?;
                    if i != 0 {
                        self.require(',')?;
                    }
                    items.push(self.nullable(ty)?);
                }
                self.require(if self.json { ']' } else { ')' })?;
                Ok(format!("({})", items.join(",")))
            }
            Type::Udt { fields, .. } => self.udt(fields, root),
            Type::List(_) | Type::Vector(..) | Type::Set(_) | Type::Map(..) => {
                self.collection(ty, root)
            }
        }
    }

    fn nullable(&mut self, ty: &Type) -> Result<String, String> {
        if let Some(rest) = self.input.trim_start().strip_prefix("null") {
            self.input = rest;
            Ok("null".into())
        } else {
            self.value(ty, false)
        }
    }

    fn udt(&mut self, fields: &[(String, Type)], root: bool) -> Result<String, String> {
        self.require('{')?;
        let mut items = vec![None; fields.len()];
        let mut present = false;
        for i in 0..fields.len() {
            self.entry()?;
            if i != 0 {
                self.require(',')?;
            }
            self.input = self.input.trim_start();
            let name = if self.json {
                json_string(&mut self.input)?
            } else {
                quoted(&mut self.input, '"')?
            };
            let index = fields
                .iter()
                .position(|(field, _)| field == &name)
                .ok_or(SYNTAX)?;
            if items[index].is_some() {
                return Err("Duplicate Cassandra UDT field".into());
            }
            self.require(':')?;
            let item = self.nullable(&fields[index].1)?;
            present |= item != "null";
            items[index] = Some(format!("{}:{item}", crate::quote_double(&name)));
        }
        self.require('}')?;
        if root && !present {
            return Err("An all-NULL UDT cannot safely guard a Cassandra row".into());
        }
        Ok(format!(
            "{{{}}}",
            items.into_iter().flatten().collect::<Vec<_>>().join(",")
        ))
    }

    fn collection(&mut self, ty: &Type, root: bool) -> Result<String, String> {
        let list = matches!(ty, Type::List(_) | Type::Vector(..));
        let (open, close) = if list || (self.json && matches!(ty, Type::Set(_))) {
            ('[', ']')
        } else {
            ('{', '}')
        };
        self.require(open)?;
        let mut items = Vec::new();
        let mut distinct = HashSet::new();
        if self.consume(close) {
            if root || matches!(ty, Type::Vector(..)) {
                return Err(EMPTY.into());
            }
            return Ok(if list { "[]" } else { "{}" }.into());
        }
        loop {
            self.entry()?;
            let item = match ty {
                Type::Map(key, ty) => {
                    let Type::Scalar(key) = key.as_ref() else {
                        return Err(UNSUPPORTED.into());
                    };
                    let name = self.scalar(key, true)?;
                    if !distinct.insert(name.clone()) {
                        return Err("Duplicate Cassandra map key".into());
                    }
                    self.require(':')?;
                    format!("{name}:{}", self.value(ty, false)?)
                }
                Type::List(element) | Type::Vector(element, _) | Type::Set(element) => {
                    let item = self.value(element, false)?;
                    if !list && !distinct.insert(item.clone()) {
                        return Err("Duplicate Cassandra set element".into());
                    }
                    item
                }
                _ => return Err(UNSUPPORTED.into()),
            };
            items.push(item);
            if self.consume(close) {
                break;
            }
            self.require(',')?;
        }
        if matches!(ty, Type::Vector(_, width) if *width != items.len()) {
            return Err("The number of elements must match the Cassandra vector dimension".into());
        }
        if list {
            Ok(format!("[{}]", items.join(",")))
        } else {
            items.sort_unstable();
            Ok(format!("{{{}}}", items.join(",")))
        }
    }

    fn scalar(&mut self, ty: &str, key: bool) -> Result<String, String> {
        self.input = self.input.trim_start();
        let integer = matches!(ty, "tinyint" | "smallint" | "int" | "bigint" | "varint");
        let numeric =
            integer || matches!(ty, "decimal" | "float" | "double" | "date" | "timestamp");
        let temporal = matches!(ty, "date" | "time" | "timestamp");
        let token = if self.json
            && (key
                || (!numeric && ty != "boolean")
                || (matches!(
                    ty,
                    "varint" | "decimal" | "double" | "float" | "date" | "timestamp"
                ) && self.input.starts_with('"')))
        {
            json_string(&mut self.input)?
        } else if !self.json
            && (matches!(ty, "text" | "varchar" | "ascii" | "inet")
                || (temporal && self.input.starts_with('\'')))
        {
            quoted(&mut self.input, '\'')?
        } else {
            let end = self
                .input
                .find([',', ':', ']', '}', ')'])
                .unwrap_or(self.input.len());
            let (word, rest) = self.input.split_at(end);
            self.input = rest;
            word.trim_end().to_owned()
        };
        if integer {
            let digits = token.strip_prefix('-').unwrap_or(&token);
            if digits.is_empty()
                || !digits.bytes().all(|c| c.is_ascii_digit())
                || (digits.len() > 1 && digits.starts_with('0'))
                || token == "-0"
            {
                return Err(INVALID.into());
            }
        }
        if ty == "inet"
            && token
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|ip| ip.to_ipv4_mapped().is_some())
        {
            return Err(UNSUPPORTED.into());
        }
        self.column.scalar(false, ty, &token, false)
    }
}
