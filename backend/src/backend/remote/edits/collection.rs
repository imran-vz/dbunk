//! A whole-value assignment and its LWT predicate share one typed literal
//! encoder. Never splice a displayed CQL fragment into a statement.
mod numeric;
mod types;
use super::{Column, INVALID, MAX_VALUE, UNSUPPORTED};
use numeric::decimal_identity;
pub(super) use numeric::number;
use std::collections::HashSet;
pub(super) use types::{bind, needs_schema, Type};

const SYNTAX: &str = "Use arrays for lists, sets and tuples, objects for maps and UDTs, or [key, value] pairs for compound map keys. Supply every tuple position and UDT field";
const EMPTY: &str = "An empty collection cannot safely guard a Cassandra row. Use NULL to clear it";
const TOO_LARGE: &str =
    "Review Cassandra values with at most 4,096 entries and 64 KiB of encoded data";

fn with_type<T>(column: &Column, f: impl FnOnce(&Type) -> Result<T, String>) -> Result<T, String> {
    if column.key.is_none() && !column.writable {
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
    if column.key.is_some() {
        // Tuples are implicitly frozen. Collections and UDTs must be
        // explicitly frozen at the outermost level to make a single key.
        let frozen = column
            .ty
            .trim_start()
            .strip_prefix("frozen")
            .is_some_and(|rest| rest.trim_start().starts_with('<'));
        if (!frozen && !matches!(ty, Type::Tuple(_))) || !ty.key_safe() {
            return Err(UNSUPPORTED.into());
        }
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
    encode_as(column, value, new, false)
}

pub(super) fn clustering_identity(
    column: &Column,
    value: &str,
    new: bool,
    literal: &str,
) -> Result<String, String> {
    if column.ty == "decimal" {
        return decimal_identity(value);
    }
    if (column.ty.contains('<') || column.user_type.is_some())
        && with_type(column, |ty| Ok(ty.has_decimal()))?
    {
        return encode_as(column, value, new, true);
    }
    Ok(literal.to_owned())
}

fn encode_as(column: &Column, value: &str, new: bool, comparator: bool) -> Result<String, String> {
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
                comparator,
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
    comparator: bool,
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

    // Keep scale in the literal, but compare map keys and set members as
    // Cassandra does. Reparse only decimal-bearing members with the same
    // bounded cursor. The comparator pass never recurses into another pass.
    fn distinct_item(
        &mut self,
        ty: &Type,
        object_key: bool,
        seen: &mut HashSet<String>,
    ) -> Result<String, String> {
        let parse = |cursor: &mut Self| match ty {
            Type::Scalar(s) => cursor.scalar(s, object_key),
            _ => cursor.value(ty, false),
        };
        let mut compare = Self {
            comparator: true,
            ..*self
        };
        let item = parse(self)?;
        let identity = if !self.comparator && ty.has_decimal() {
            parse(&mut compare)?
        } else {
            item.clone()
        };
        if !seen.insert(identity) {
            return Err("Duplicate Cassandra map key or set element".into());
        }
        Ok(item)
    }

    fn collection(&mut self, ty: &Type, root: bool) -> Result<String, String> {
        let list = matches!(ty, Type::List(_) | Type::Vector(..));
        // JSON object names can only be strings. For compound keys use
        // an array of [key, value] pairs without stringifying the key.
        let pairs = self.json
            && matches!(ty, Type::Map(key, _) if !matches!(key.as_ref(), Type::Scalar(_)));
        let (open, close) = if list || pairs || (self.json && matches!(ty, Type::Set(_))) {
            ('[', ']')
        } else {
            ('{', '}')
        };
        self.require(open)?;
        let mut items = Vec::new();
        let mut distinct = HashSet::new();
        if self.consume(close) {
            if (root && self.column.key.is_none()) || matches!(ty, Type::Vector(..)) {
                return Err(EMPTY.into());
            }
            return Ok(if list { "[]" } else { "{}" }.into());
        }
        loop {
            self.entry()?;
            let item = match ty {
                Type::Map(key, ty) => {
                    if pairs {
                        self.require('[')?;
                    }
                    let name = self.distinct_item(key, !pairs, &mut distinct)?;
                    self.require(if pairs { ',' } else { ':' })?;
                    let value = self.value(ty, false)?;
                    if pairs {
                        self.require(']')?;
                    }
                    format!("{name}:{value}")
                }
                Type::Set(element) => self.distinct_item(element, false, &mut distinct)?,
                Type::List(element) | Type::Vector(element, _) => self.value(element, false)?,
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
        let numeric = integer
            || matches!(
                ty,
                "decimal" | "float" | "double" | "date" | "timestamp" | "time"
            );
        let temporal = matches!(ty, "date" | "time" | "timestamp");
        let token = if self.json
            && (key
                || (!numeric && ty != "boolean")
                || (matches!(
                    ty,
                    "varint" | "decimal" | "double" | "float" | "date" | "timestamp" | "time"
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
        if self.comparator && ty == "decimal" {
            return decimal_identity(&token);
        }
        self.column.scalar(false, ty, &token, false)
    }
}
