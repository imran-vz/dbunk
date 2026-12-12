//! Decode one cell at a time and charge its display size before retaining it.
use chrono::{DateTime, NaiveDate, SecondsFormat};
use num_bigint::BigInt;
use scylla::deserialize::{row::ColumnIterator, value::DeserializeValue};
use scylla::value::CqlValue;
use std::fmt::{self, Write};

pub(super) fn decode(
    row: ColumnIterator<'_, '_>,
    mut remaining: usize,
) -> Result<Option<Vec<Option<String>>>, String> {
    let mut cells = Vec::with_capacity(row.columns_remaining());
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
        let Some(cell) = render(value, remaining) else {
            return Ok(None);
        };
        remaining -= cell.len();
        cells.push(Some(cell));
    }
    Ok(Some(cells))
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
    // Very large arbitrary-precision values keep the driver's exact binary
    // literal syntax. Base-10 conversion can be quadratic in the input size.
    const MAX_INTEGER_BYTES: usize = 4096;
    let text = match value {
        CqlValue::Text(s) | CqlValue::Ascii(s) => s,
        CqlValue::Inet(ip) => ip.to_string(),
        CqlValue::Varint(ref n) if n.as_signed_bytes_be_slice().len() <= MAX_INTEGER_BYTES => {
            BigInt::from_signed_bytes_be(n.as_signed_bytes_be_slice()).to_string()
        }
        CqlValue::Decimal(ref d)
            if d.as_signed_be_bytes_slice_and_exponent().0.len() <= MAX_INTEGER_BYTES =>
        {
            let (bytes, scale) = d.as_signed_be_bytes_slice_and_exponent();
            decimal(bytes, scale)
        }
        CqlValue::Timestamp(t) => DateTime::from_timestamp_millis(t.0).map_or_else(
            || t.0.to_string(),
            |time| time.to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        CqlValue::Date(d) => NaiveDate::from_epoch_days((i64::from(d.0) - (1 << 31)) as i32)
            .map_or_else(|| d.0.to_string(), |date| date.to_string()),
        // The driver formats lists, maps, sets, tuples, vectors and UDTs
        // with CQL quoting for nested strings and a distinct null marker.
        other => {
            let mut cell = Cell {
                text: String::new(),
                limit,
            };
            write!(&mut cell, "{other}").ok()?;
            cell.text
        }
    };
    (text.len() <= limit).then_some(text)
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
        assert_eq!(render(udt, 64).unwrap(), "{name:'D''Angelo',city:null}");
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
}
