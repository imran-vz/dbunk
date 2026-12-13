//! Keep wire numbers as text. Deserializing a generic JSON value first loses
//! precision for Decimal and UInt256, and changes duplicate Map keys and order.
use serde::{
    de::{Error, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::value::RawValue;
use std::fmt;

pub(super) const MAX_WIDTH: usize = 16_384;
pub(super) struct Fields(pub Vec<Option<String>>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = Fields;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("one ClickHouse compact row")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Fields, A::Error> {
                let mut fields = Vec::new();
                while let Some(cell) = seq.next_element::<&RawValue>()? {
                    // Keep one sentinel beyond the limit so the caller can
                    // distinguish a wide row from an explicit text format.
                    if fields.len() > MAX_WIDTH {
                        continue;
                    }
                    let raw = cell.get();
                    fields.push(match raw {
                        "null" => None,
                        text if text.starts_with('"') => {
                            Some(serde_json::from_str(text).map_err(A::Error::custom)?)
                        }
                        _ => Some(raw.to_owned()),
                    });
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_seq(Row)
    }
}

use super::{ClickHouseColumn, ClickHouseError, ClickHouseErrorKind, Stage};

fn malformed() -> ClickHouseError {
    ClickHouseError::new(
        ClickHouseErrorKind::Protocol,
        "Invalid ClickHouse tab-separated response or nonstandard NULL marker",
    )
}

pub(super) fn transfer(
    raw: &[u8],
    stage: Stage,
    columns: &[ClickHouseColumn],
) -> Result<Vec<Option<String>>, ClickHouseError> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        ClickHouseError::refused(
            "ClickHouse returned binary data. Select hex(column) or use native TCP",
        )
    })?;
    let mut cells = text.split('\t');
    let marker = match stage {
        Stage::Names => "NULL",
        Stage::Types => "Nullable(Nothing)",
        Stage::Rows => r"\N",
        Stage::Text => return Err(malformed()),
    };
    if cells.next() != Some(marker) {
        if text.starts_with("Code:") || text.contains("DB::Exception") {
            return Err(ClickHouseError::new(ClickHouseErrorKind::Server, text));
        }
        return Err(malformed());
    }
    let mut row = Vec::new();
    for (index, cell) in cells.enumerate() {
        if index >= MAX_WIDTH {
            return Err(malformed());
        }
        if stage == Stage::Rows {
            if cell == r"\N" {
                row.push(None);
                continue;
            }
            // Compound values are already serialized in ClickHouse literal
            // syntax. Backslash escapes belong to their nested values.
            let ty = &columns.get(index).ok_or_else(malformed)?.type_name;
            if ["Array(", "Tuple(", "Map(", "Nested(", "JSON", "Object("]
                .iter()
                .any(|prefix| ty.starts_with(prefix))
            {
                row.push(Some(cell.to_owned()));
                continue;
            }
        }
        row.push(Some(unescape(cell)?));
    }
    if row.is_empty() {
        return Err(malformed());
    }
    Ok(row)
}

fn unescape(cell: &str) -> Result<String, ClickHouseError> {
    if !cell.contains('\\') {
        return Ok(cell.to_owned());
    }
    let mut out = String::with_capacity(cell.len());
    let mut chars = cell.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            match chars.next().ok_or_else(malformed)? {
                '0' => '\0',
                'b' => '\x08',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c @ ('\'' | '\\' | '"') => c,
                _ => return Err(malformed()),
            }
        } else {
            c
        });
    }
    Ok(out)
}
