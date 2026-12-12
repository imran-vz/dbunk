//! Decode one cell at a time and charge its display size before retaining it.
use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat};
use num_bigint::BigInt;
use scylla::deserialize::{row::ColumnIterator, value::DeserializeValue};
use scylla::serialize::{value::SerializeValue, writers::CellWriter};
use scylla::value::CqlValue;
use std::fmt::{self, Write};

pub(super) fn decode(
    row: ColumnIterator<'_, '_>,
    mut remaining: usize,
) -> Result<Option<Vec<Option<String>>>, String> {
    let mut cells = Vec::with_capacity(row.columns_remaining());
    let mut scratch = Vec::new();
    for column in row {
        let column = column.map_err(|_| "Invalid Cassandra result column")?;
        let Some(slice) = column.slice else {
            cells.push(None);
            continue;
        };
        if slice.as_slice().len() > remaining {
            return Ok(None);
        }
        let value = CqlValue::deserialize(column.spec.typ(), Some(slice))
            .map_err(|_| format!("Could not decode Cassandra column {}", column.index + 1))?;
        // A short tuple/UDT is padded with NULL by the driver. Its wire
        // bytes can hash to a different partition than explicit trailing
        // NULLs. Preserve the raw bytes rather than offering a lossy key.
        let raw = slice.as_slice();
        let exact = match &value {
            CqlValue::Boolean(_) => matches!(raw, [0 | 1]),
            CqlValue::Tuple(_)
            | CqlValue::UserDefinedType { .. }
            | CqlValue::List(_)
            | CqlValue::Set(_)
            | CqlValue::Map(_) => {
                scratch.clear();
                value
                    .serialize(
                        column.spec.typ(),
                        CellWriter::new_without_size(&mut scratch),
                    )
                    .is_ok()
                    && scratch.as_slice() == raw
            }
            _ => true,
        };
        let cell = if exact {
            render(value, remaining)
        } else {
            render_raw(raw, remaining)
        };
        let Some(cell) = cell else {
            return Ok(None);
        };
        remaining -= cell.len();
        cells.push(Some(cell));
    }
    Ok(Some(cells))
}

// Intentionally outside the typed literal grammar.
fn render_raw(raw: &[u8], limit: usize) -> Option<String> {
    let size = raw.len().checked_mul(2)?.checked_add(7)?;
    if size > limit {
        return None;
    }
    let mut text = String::with_capacity(size);
    text.push_str("raw(0x");
    for byte in raw {
        write!(text, "{byte:02x}").ok()?;
    }
    text.push(')');
    Some(text)
}

struct Cell {
    text: String,
    limit: usize,
}

impl Write for Cell {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > self.limit - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

fn render(value: CqlValue, limit: usize) -> Option<String> {
    let mut cell = Cell {
        text: String::new(),
        limit,
    };
    cell.value(&value, 0).ok()?;
    Some(cell.text)
}

// Decimal and varint text cannot retain redundant sign extension.
// The driver's binary display preserves it and stays outside edit syntax.
fn exact_integer(bytes: &[u8]) -> bool {
    match bytes {
        [] => false,
        [0, next, ..] if *next < 0x80 => false,
        [0xff, next, ..] if *next >= 0x80 => false,
        _ => bytes.len() <= 4096,
    }
}

impl Cell {
    // Driver Display falls back to placeholders for out-of-range temporal
    // values and leaves UDT field identifiers unquoted. Descend into every
    // container, retaining the wire value and charging one shared byte limit.
    fn value(&mut self, value: &CqlValue, depth: usize) -> fmt::Result {
        if depth > 32 {
            return Err(fmt::Error);
        }
        match value {
            CqlValue::Text(s) | CqlValue::Ascii(s) if depth == 0 => self.write_str(s),
            CqlValue::Inet(ip) if depth == 0 => write!(self, "{ip}"),
            CqlValue::Varint(n) if exact_integer(n.as_signed_bytes_be_slice()) => {
                write!(
                    self,
                    "{}",
                    BigInt::from_signed_bytes_be(n.as_signed_bytes_be_slice())
                )
            }
            CqlValue::Decimal(d) if exact_integer(d.as_signed_be_bytes_slice_and_exponent().0) => {
                let (bytes, scale) = d.as_signed_be_bytes_slice_and_exponent();
                self.write_str(&decimal(bytes, scale))
            }
            CqlValue::Timestamp(t) => match DateTime::from_timestamp_millis(t.0) {
                Some(time) if (0..=9999).contains(&time.year()) => {
                    let text = time.to_rfc3339_opts(SecondsFormat::Millis, true);
                    if depth == 0 {
                        self.write_str(&text)
                    } else {
                        write!(self, "'{text}'")
                    }
                }
                _ => write!(self, "{}", t.0),
            },
            CqlValue::Date(d) => {
                match NaiveDate::from_epoch_days((i64::from(d.0) - (1 << 31)) as i32) {
                    Some(date) if (0..=9999).contains(&date.year()) => {
                        if depth == 0 {
                            write!(self, "{date}")
                        } else {
                            write!(self, "'{date}'")
                        }
                    }
                    _ => write!(self, "{}", d.0),
                }
            }
            CqlValue::Duration(d) => {
                if d.months < 0 || d.days < 0 || d.nanoseconds < 0 {
                    if d.months > 0 || d.days > 0 || d.nanoseconds > 0 {
                        return Err(fmt::Error);
                    }
                    self.write_char('-')?;
                }
                write!(
                    self,
                    "{}mo{}d{}ns",
                    d.months.unsigned_abs(),
                    d.days.unsigned_abs(),
                    d.nanoseconds.unsigned_abs()
                )
            }
            CqlValue::Tuple(items) => {
                self.sequence('(', ')', items, |cell, item| cell.optional(item, depth + 1))
            }
            CqlValue::UserDefinedType { fields, .. } => {
                self.sequence('{', '}', fields, |cell, (name, item)| {
                    write!(cell, "{}:", crate::quote_double(name))?;
                    cell.optional(item, depth + 1)
                })
            }
            CqlValue::List(items) | CqlValue::Vector(items) => {
                self.sequence('[', ']', items, |cell, item| cell.value(item, depth + 1))
            }
            CqlValue::Set(items) => {
                self.sequence('{', '}', items, |cell, item| cell.value(item, depth + 1))
            }
            CqlValue::Map(items) => self.sequence('{', '}', items, |cell, (key, item)| {
                cell.value(key, depth + 1)?;
                cell.write_char(':')?;
                cell.value(item, depth + 1)
            }),
            // Avoid quadratic base-10 conversions for exceptionally large
            // varints and decimals. Their exact binary display stays read-only.
            other => write!(self, "{other}"),
        }
    }

    fn optional(&mut self, item: &Option<CqlValue>, depth: usize) -> fmt::Result {
        match item {
            Some(value) => self.value(value, depth),
            None => self.write_str("null"),
        }
    }

    fn sequence<T>(
        &mut self,
        open: char,
        close: char,
        items: &[T],
        write: impl Fn(&mut Self, &T) -> fmt::Result,
    ) -> fmt::Result {
        self.write_char(open)?;
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.write_char(',')?;
            }
            write(self, item)?;
        }
        self.write_char(close)
    }
}

fn decimal(bytes: &[u8], scale: i32) -> String {
    let mut value = BigInt::from_signed_bytes_be(bytes).to_string();
    // An arbitrary i32 scale can imply gigabytes of leading/trailing zeros.
    if !(0..=64).contains(&scale) {
        return format!("{value}e{}", -i64::from(scale));
    }
    if scale != 0 {
        let sign = usize::from(value.starts_with('-'));
        let padding = (scale as usize + 1).saturating_sub(value.len() - sign);
        value.insert_str(sign, &"0".repeat(padding));
        value.insert(value.len() - scale as usize, '.');
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::value::{CqlDate, CqlTimestamp, CqlVarint};

    #[test]
    fn wire_null_empty_and_literal_null_are_distinct() {
        use scylla::deserialize::FrameSlice;
        use scylla::frame::response::result::{ColumnSpec, ColumnType, NativeType, TableSpec};
        let table = TableSpec::borrowed("ks", "t");
        let specs = ["a", "b", "c"].map(|name| {
            ColumnSpec::borrowed(name, ColumnType::Native(NativeType::Text), table.clone())
        });
        let bytes = b"\xff\xff\xff\xff\0\0\0\0\0\0\0\x04null";
        let row = ColumnIterator::new(&specs, FrameSlice::new_borrowed(bytes));
        assert_eq!(
            decode(row.clone(), 4).unwrap().unwrap(),
            vec![None, Some(String::new()), Some("null".into())]
        );
        assert!(decode(row, 3).unwrap().is_none());
        let short = ColumnIterator::new(&specs, FrameSlice::new_borrowed(&bytes[..15]));
        assert!(decode(short, 4).is_err());
    }

    #[test]
    fn short_tuples_and_noncanonical_scalars_are_never_retargeted() {
        use scylla::deserialize::FrameSlice;
        use scylla::frame::response::result::{ColumnSpec, ColumnType, NativeType, TableSpec};
        let table = TableSpec::borrowed("ks", "t");
        let tuple = ColumnType::Tuple(vec![
            ColumnType::Native(NativeType::Int),
            ColumnType::Native(NativeType::Text),
        ]);
        let specs = [
            ColumnSpec::borrowed("short", tuple.clone(), table.clone()),
            ColumnSpec::borrowed("full", tuple, table.clone()),
            ColumnSpec::borrowed("flag", ColumnType::Native(NativeType::Boolean), table),
        ];
        let mut bytes = Vec::new();
        for n in [8i32, 4, 7, 12, 4, 7, -1, 1] {
            bytes.extend_from_slice(&n.to_be_bytes());
        }
        bytes.push(2);
        let row = ColumnIterator::new(&specs, FrameSlice::new_borrowed(&bytes));
        assert_eq!(
            decode(row, 256).unwrap().unwrap(),
            vec![
                Some("raw(0x0000000400000007)".into()),
                Some("(7,null)".into()),
                Some("raw(0x02)".into()),
            ]
        );
        let n = CqlVarint::from_signed_bytes_be(vec![0, 7]);
        assert_eq!(
            render(CqlValue::Varint(n), 64).unwrap(),
            "blobAsVarint(0x0007)"
        );
        assert!(exact_integer(&[0, 0x80]));
        assert!(!exact_integer(&[0xff, 0xff]));
    }

    #[test]
    fn signed_numbers_and_extreme_scales_remain_exact() {
        assert_eq!(decimal(&[0xff], 3), "-0.001");
        assert_eq!(decimal(&[1, 44], 2), "3.00");
        assert_eq!(decimal(&[7], i32::MIN), "7e2147483648");
        assert_eq!(decimal(&[7], i32::MAX), "7e-2147483647");
        let n = CqlVarint::from_signed_bytes_be(vec![1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            render(CqlValue::Varint(n), 20).unwrap(),
            "18446744073709551616"
        );
    }

    #[test]
    fn nested_nulls_and_quotes_survive_and_expansion_is_bounded() {
        let udt = CqlValue::UserDefinedType {
            keyspace: "ks".into(),
            name: "person".into(),
            fields: vec![
                ("name".into(), Some(CqlValue::Text("D'Angelo".into()))),
                ("city".into(), None),
            ],
        };
        assert_eq!(
            render(udt, 64).unwrap(),
            r#"{"name":'D''Angelo',"city":null}"#
        );
        assert_eq!(render(CqlValue::Text("null".into()), 4).unwrap(), "null");
        assert!(render(CqlValue::Blob(vec![0xff; 8]), 17).is_none());
        assert_eq!(render(CqlValue::Blob(vec![0, 15]), 6).unwrap(), "0x000f");
    }

    #[test]
    fn dates_use_the_cql_epoch_and_extreme_timestamps_are_lossless() {
        assert_eq!(
            render(CqlValue::Date(CqlDate(1 << 31)), 10).unwrap(),
            "1970-01-01"
        );
        assert_eq!(
            render(CqlValue::Timestamp(CqlTimestamp::MAX), 32).unwrap(),
            i64::MAX.to_string()
        );
    }

    #[test]
    fn nested_temporal_and_precise_values_never_become_placeholders() {
        use scylla::value::{CqlDecimal, CqlDuration, CqlTime};
        let value = CqlValue::List(vec![CqlValue::Tuple(vec![
            Some(CqlValue::Date(CqlDate(0))),
            Some(CqlValue::Timestamp(CqlTimestamp(i64::MIN))),
            Some(CqlValue::Timestamp(CqlTimestamp(1))),
            Some(CqlValue::Time(CqlTime(123))),
            Some(CqlValue::Decimal(
                CqlDecimal::from_signed_be_bytes_and_exponent(vec![1, 44], 2),
            )),
            Some(CqlValue::Varint(CqlVarint::from_signed_bytes_be(vec![
                0xff,
            ]))),
            Some(CqlValue::Duration(CqlDuration {
                months: -1,
                days: -2,
                nanoseconds: -3,
            })),
            Some(CqlValue::Text("null".into())),
            None,
        ])]);
        let expected="[(0,-9223372036854775808,'1970-01-01T00:00:00.001Z','00:00:00.000000123',3.00,-1,-1mo2d3ns,'null',null)]";
        assert!(render(value.clone(), expected.len() - 1).is_none());
        assert_eq!(render(value, expected.len()).unwrap(), expected);
    }
}
