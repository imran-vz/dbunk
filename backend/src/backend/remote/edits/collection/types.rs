//! Resolve the catalog grammar only. An unknown token never becomes a CQL
//! fragment. Bound expansion as several UDTs can reference the same type.
use super::super::{cell, Rows, Shape, STALE};
use super::{quoted, UNSUPPORTED};
use std::collections::{HashMap, HashSet};

const TOO_COMPLEX: &str = "Cassandra type metadata exceeds the safe editing limit";

#[derive(PartialEq, Eq)]
pub(in super::super) enum Type {
    Scalar(String),
    List(Box<Type>),
    Vector(Box<Type>, usize),
    Set(Box<Type>),
    Map(Box<Type>, Box<Type>),
    Tuple(Vec<Type>),
    Udt {
        fields: Vec<(String, Type)>,
        // Preserve declared names and frozen wrappers too. Two differently
        // named nested types can have identical fields today.
        declarations: String,
    },
}

fn native(name: &str) -> bool {
    matches!(
        name,
        "ascii"
            | "text"
            | "varchar"
            | "boolean"
            | "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "uuid"
            | "timeuuid"
            | "inet"
            | "blob"
            | "date"
            | "time"
            | "timestamp"
            | "decimal"
            | "varint"
            | "float"
            | "double"
            | "duration"
            | "counter"
    )
}

pub(in super::super) fn needs_schema(ty: &str) -> bool {
    ty.split(['<', '>', ',']).map(str::trim).any(|word| {
        !native(word)
            && !matches!(
                word,
                "" | "list" | "set" | "map" | "tuple" | "vector" | "frozen"
            )
            && !word.bytes().all(|b| b.is_ascii_digit())
    })
}

pub(in super::super) fn bind(shape: &mut Shape, rows: &Rows) -> Result<(), String> {
    if rows.truncated || !rows.additional.is_empty() {
        return Err(STALE.into());
    }
    let mut catalog = Catalog::new();
    for row in &rows.rows {
        let name = cell(row, 0)?;
        let fields = (cell(row, 1)?, cell(row, 2)?);
        if name.is_empty() || catalog.fields.insert(name, fields).is_some() {
            return Err(STALE.into());
        }
    }
    for column in shape
        .columns
        .values_mut()
        .filter(|col| needs_schema(&col.ty))
    {
        column.user_type = Some(Box::new(catalog.parse(&column.ty, 0)?));
    }
    Ok(())
}

struct Catalog<'a> {
    fields: HashMap<&'a str, (&'a str, &'a str)>,
    bytes: usize,
    nodes: usize,
}

impl Type {
    pub(super) fn parse(ty: &str) -> Result<Self, String> {
        Catalog::new().parse(ty, 0)
    }

    pub(super) fn editable(&self) -> bool {
        match self {
            Self::Scalar(ty) => ty != "counter",
            Self::Set(item) => item.key_safe(),
            Self::List(item) => item.editable(),
            Self::Map(key, value) => key.key_safe() && value.editable(),
            Self::Vector(item, width) => {
                (1..=4096).contains(width)
                    && matches!(item.as_ref(), Self::Scalar(ty) if matches!(ty.as_str(),"tinyint"|"smallint"|"int"|"bigint"|"float"|"double"))
            }
            Self::Tuple(fields) => fields.iter().all(Self::editable),
            Self::Udt { fields, .. } => fields.iter().all(|(_, field)| field.editable()),
        }
    }

    // Tuple components and fields of a frozen type are serialized as one
    // value. Duration, counters and vectors have no supported key comparator.
    pub(super) fn key_safe(&self) -> bool {
        match self {
            Self::Scalar(ty) => !matches!(ty.as_str(), "duration" | "counter"),
            Self::Vector(..) => false,
            Self::Set(item) | Self::List(item) => item.key_safe(),
            Self::Map(key, value) => key.key_safe() && value.key_safe(),
            Self::Tuple(fields) => fields.iter().all(Self::key_safe),
            Self::Udt { fields, .. } => fields.iter().all(|(_, field)| field.key_safe()),
        }
    }

    pub(super) fn has_decimal(&self) -> bool {
        match self {
            Self::Scalar(ty) => ty == "decimal",
            Self::Vector(..) => false,
            Self::Set(item) | Self::List(item) => item.has_decimal(),
            Self::Map(key, value) => key.has_decimal() || value.has_decimal(),
            Self::Tuple(fields) => fields.iter().any(Self::has_decimal),
            Self::Udt { fields, .. } => fields.iter().any(|(_, field)| field.has_decimal()),
        }
    }
}

impl Catalog<'_> {
    fn new() -> Self {
        Self {
            fields: HashMap::new(),
            bytes: 2 * 1024 * 1024,
            nodes: 8192,
        }
    }

    fn parse(&mut self, mut input: &str, depth: usize) -> Result<Type, String> {
        let ty = self.read(&mut input, depth)?;
        if !input.trim().is_empty() {
            return Err(UNSUPPORTED.into());
        }
        Ok(ty)
    }

    fn read(&mut self, input: &mut &str, depth: usize) -> Result<Type, String> {
        if depth > 16 || self.nodes == 0 {
            return Err(TOO_COMPLEX.into());
        }
        self.nodes -= 1;
        *input = input.trim_start();
        if input.starts_with('"') {
            return self.udt(&quoted(input, '"')?, depth);
        }
        let end = input
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(input.len());
        if end == 0 {
            return Err(UNSUPPORTED.into());
        }
        let (name, rest) = input.split_at(end);
        *input = rest.trim_start();
        if native(name) {
            return Ok(Type::Scalar(name.into()));
        }
        if !input.starts_with('<') {
            return self.udt(name, depth);
        }
        take(input, '<')?;
        let first = self.read(input, depth + 1)?;
        let ty = match name {
            "frozen" => first,
            "list" => Type::List(Box::new(first)),
            "set" => Type::Set(Box::new(first)),
            "map" => {
                take(input, ',')?;
                Type::Map(Box::new(first), Box::new(self.read(input, depth + 1)?))
            }
            "vector" => {
                take(input, ',')?;
                *input = input.trim_start();
                let end = input
                    .find(|c: char| !c.is_ascii_digit())
                    .ok_or(UNSUPPORTED)?;
                let width = input[..end].parse().map_err(|_| UNSUPPORTED)?;
                *input = &input[end..];
                Type::Vector(Box::new(first), width)
            }
            "tuple" => {
                let mut fields = vec![first];
                while input.trim_start().starts_with(',') {
                    if fields.len() >= 256 {
                        return Err(TOO_COMPLEX.into());
                    }
                    take(input, ',')?;
                    fields.push(self.read(input, depth + 1)?);
                }
                Type::Tuple(fields)
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        take(input, '>')?;
        Ok(ty)
    }

    fn udt(&mut self, name: &str, depth: usize) -> Result<Type, String> {
        let &(names, types) = self.fields.get(name).ok_or(UNSUPPORTED)?;
        self.bytes = self
            .bytes
            .checked_sub(names.len() + types.len())
            .ok_or(TOO_COMPLEX)?;
        let declarations = types.to_owned();
        let names = strings(names)?;
        let types = strings(types)?;
        if names.len() != types.len() {
            return Err(STALE.into());
        }
        let mut seen = HashSet::new();
        let mut fields = Vec::with_capacity(names.len());
        for (field, ty) in names.into_iter().zip(types) {
            if field.is_empty()
                || field.len() > 256
                || field.chars().any(char::is_control)
                || !seen.insert(field.clone())
            {
                return Err(STALE.into());
            }
            fields.push((field, self.parse(&ty, depth + 1)?));
        }
        Ok(Type::Udt {
            fields,
            declarations,
        })
    }
}

fn take(input: &mut &str, token: char) -> Result<(), String> {
    *input = input.trim_start().strip_prefix(token).ok_or(UNSUPPORTED)?;
    Ok(())
}

// system_schema.types returns both metadata columns as list<text>. Respect
// escaped apostrophes and commas in field names and in nested type arguments.
fn strings(list: &str) -> Result<Vec<String>, String> {
    let mut input = list
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or(STALE)?;
    let mut values = Vec::new();
    loop {
        if values.len() >= 256 {
            return Err(TOO_COMPLEX.into());
        }
        input = input.trim_start();
        values.push(quoted(&mut input, '\'')?);
        if input.trim().is_empty() {
            return Ok(values);
        }
        take(&mut input, ',')?;
    }
}
