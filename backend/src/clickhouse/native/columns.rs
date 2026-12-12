//! Use the server's declared native column layout. Decode the wire values under an
//! explicit budget: readers which allocate directly from nested offsets or
//! expand an entire low-cardinality dictionary can exceed the response cap.
pub(super) mod aggregate;
mod object;
mod prefix;
mod shared;
use super::{
    bytes,
    layout::{Encoding, Layout},
    protocol, text, var, Error, Limits, Reader,
};
use crate::clickhouse::bounded::{ClickHouseColumn, ClickHouseRows, ClickHouseTruncation};
use futures_util::future::BoxFuture;
use klickhouse::Type;
use num_bigint::{BigInt, BigUint};
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::AsyncReadExt;

type Cells = Vec<Option<String>>;

fn charge(remaining: &mut usize, size: usize) -> Result<(), Error> {
    *remaining = remaining.checked_sub(size).ok_or_else(|| {
        protocol("ClickHouse block exceeds the decode budget. Reduce max_block_size")
    })?;
    Ok(())
}

fn render_string(value: Vec<u8>, strict: bool) -> Result<String, Error> {
    match String::from_utf8(value) {
        Ok(s) => Ok(s),
        Err(_) if strict => Err(protocol("Invalid UTF-8 in ClickHouse JSON or shared value")),
        Err(error) => Ok(crate::bytes_to_hex(error.as_bytes())),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Cell,
    Nested,
    Document,
}
impl Style {
    fn nested(self) -> Self {
        if self == Self::Document {
            self
        } else {
            Self::Nested
        }
    }
}

fn decimal(mut digits: String, scale: usize) -> Result<String, Error> {
    if scale > 153 {
        return Err(protocol("Invalid ClickHouse decimal scale"));
    }
    if scale > 0 {
        let sign = usize::from(digits.starts_with('-'));
        let padding = (scale + 1).saturating_sub(digits.len() - sign);
        digits.insert_str(sign, &"0".repeat(padding));
        digits.insert(digits.len() - scale, '.');
    }
    Ok(digits)
}

fn timestamp(raw: i64, scale: usize, zone: &klickhouse::Tz) -> Result<String, Error> {
    if scale > 9 {
        return Err(protocol("Invalid ClickHouse timestamp precision"));
    }
    let units = 10_i64.pow(scale as u32);
    let seconds = raw.div_euclid(units);
    let nanos = (raw.rem_euclid(units) * (1_000_000_000 / units)) as u32;
    use chrono::Offset;
    let instant = chrono::DateTime::from_timestamp(seconds, nanos)
        .ok_or_else(|| protocol("Invalid ClickHouse timestamp"))?;
    let local = instant.with_timezone(zone);
    // RFC 3339 cannot express historical offsets with sub-minute precision.
    // Use UTC for those instants rather than rounding the zone's offset.
    let time = if local.offset().fix().local_minus_utc() % 60 == 0 {
        local.fixed_offset()
    } else {
        instant.fixed_offset()
    };
    let mut text = time.format("%Y-%m-%dT%H:%M:%S").to_string();
    if scale > 0 {
        text.push('.');
        text.push_str(&format!("{:0scale$}", raw.rem_euclid(units)));
    }
    text.push_str(&time.format("%:z").to_string());
    Ok(text)
}

async fn scalar(input: &mut Reader<'_>, ty: &Type, strict: bool) -> Result<String, Error> {
    Ok(match ty {
        Type::Int8 => input.read_i8().await?.to_string(),
        Type::Int16 => input.read_i16_le().await?.to_string(),
        Type::Int32 => input.read_i32_le().await?.to_string(),
        Type::Int64 => input.read_i64_le().await?.to_string(),
        Type::Int128 => input.read_i128_le().await?.to_string(),
        Type::Int256 => BigInt::from_signed_bytes_le(&bytes(input, 32).await?).to_string(),
        Type::UInt8 => input.read_u8().await?.to_string(),
        Type::UInt16 => input.read_u16_le().await?.to_string(),
        Type::UInt32 => input.read_u32_le().await?.to_string(),
        Type::UInt64 => input.read_u64_le().await?.to_string(),
        Type::UInt128 => input.read_u128_le().await?.to_string(),
        Type::UInt256 => BigUint::from_bytes_le(&bytes(input, 32).await?).to_string(),
        Type::Float32 => input.read_f32_le().await?.to_string(),
        Type::Float64 => input.read_f64_le().await?.to_string(),
        Type::BFloat16 => f32::from_bits(u32::from(input.read_u16_le().await?) << 16).to_string(),
        Type::String => {
            let size = var(input).await?;
            render_string(bytes(input, size).await?, strict)?
        }
        Type::FixedString(size) => render_string(bytes(input, *size as u64).await?, strict)?,
        Type::Decimal32(scale) => decimal(input.read_i32_le().await?.to_string(), *scale)?,
        Type::Decimal64(scale) => decimal(input.read_i64_le().await?.to_string(), *scale)?,
        Type::Decimal128(scale) => decimal(input.read_i128_le().await?.to_string(), *scale)?,
        Type::Decimal256(scale) => decimal(
            BigInt::from_signed_bytes_le(&bytes(input, 32).await?).to_string(),
            *scale,
        )?,
        Type::Uuid => {
            uuid::Uuid::from_u64_pair(input.read_u64_le().await?, input.read_u64_le().await?)
                .to_string()
        }
        Type::Ipv4 => Ipv4Addr::from(input.read_u32_le().await?).to_string(),
        Type::Ipv6 => {
            let mut raw = [0; 16];
            input.read_exact(&mut raw).await?;
            Ipv6Addr::from(raw).to_string()
        }
        Type::Date => chrono::NaiveDate::from_epoch_days(i32::from(input.read_u16_le().await?))
            .ok_or_else(|| protocol("Invalid ClickHouse date"))?
            .to_string(),
        Type::DateTime(tz) => timestamp(i64::from(input.read_u32_le().await?), 0, tz)?,
        Type::DateTime64(scale, tz) => timestamp(input.read_i64_le().await?, *scale, tz)?,
        Type::Enum8(options) => {
            let n = input.read_i8().await?;
            options
                .iter()
                .find(|(_, id)| *id == n)
                .map(|(value, _)| value.clone())
                .or_else(|| (!strict).then(|| n.to_string()))
                .ok_or_else(|| protocol("Unknown ClickHouse enum value"))?
        }
        Type::Enum16(options) => {
            let n = input.read_i16_le().await?;
            options
                .iter()
                .find(|(_, id)| *id == n)
                .map(|(value, _)| value.clone())
                .or_else(|| (!strict).then(|| n.to_string()))
                .ok_or_else(|| protocol("Unknown ClickHouse enum value"))?
        }
        _ => {
            return Err(protocol(
                "Unsupported native ClickHouse type. Cast to String or use HTTP",
            ))
        }
    })
}

fn clock(raw: i64, scale: usize) -> String {
    let magnitude = raw.unsigned_abs();
    let units = 10u64.pow(scale as u32);
    // The wire can carry durations wider than the server's HH:MM:SS
    // formatter. Preserve the stored count even outside its display range.
    let seconds = magnitude / units;
    let sign = if raw < 0 { "-" } else { "" };
    let mut out = format!(
        "{sign}{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    );
    if scale > 0 {
        out.push('.');
        out.push_str(&format!("{:0scale$}", magnitude % units));
    }
    out
}

async fn leaf(input: &mut Reader<'_>, ty: &Layout, strict: bool) -> Result<String, Error> {
    Ok(match ty {
        Layout::Scalar(ty) => scalar(input, ty, strict).await?,
        Layout::UInt512 => BigUint::from_bytes_le(&bytes(input, 64).await?).to_string(),
        Layout::Int512 => BigInt::from_signed_bytes_le(&bytes(input, 64).await?).to_string(),
        Layout::Decimal512(scale) => decimal(
            BigInt::from_signed_bytes_le(&bytes(input, 64).await?).to_string(),
            *scale,
        )?,

        Layout::JsonText => {
            let len = var(input).await?;
            // Keep the original numeric spelling, duplicate keys and order.
            let document = render_string(bytes(input, len).await?, true)?;
            if !document.trim_start().starts_with('{')
                || serde_json::from_str::<&serde_json::value::RawValue>(&document).is_err()
            {
                return Err(protocol("Invalid ClickHouse JSON object"));
            }
            document
        }
        Layout::Bool => match input.read_u8().await? {
            0 => "false".into(),
            1 => "true".into(),
            _ => return Err(protocol("Invalid ClickHouse Bool")),
        },
        Layout::Date32 => chrono::NaiveDate::from_epoch_days(input.read_i32_le().await?)
            .ok_or_else(|| protocol("Invalid ClickHouse Date32"))?
            .to_string(),
        Layout::Time(None) => clock(i64::from(input.read_i32_le().await?), 0),
        Layout::Time(Some(scale)) => clock(input.read_i64_le().await?, *scale),
        _ => return Err(protocol("Expected a scalar ClickHouse column")),
    })
}

fn column<'a>(
    input: &'a mut Reader<'_>,
    ty: &'a Layout,
    count: usize,
    remaining: &'a mut usize,
    style: Style,
    zone: Option<klickhouse::Tz>,
) -> BoxFuture<'a, Result<Cells, Error>> {
    Box::pin(async move {
        if count == 0 {
            return Ok(Vec::new());
        }
        if let Layout::Nullable(inner) = ty {
            charge(remaining, count)?;
            let nulls = bytes(input, count as u64).await?;
            if nulls.iter().any(|&flag| flag > 1) {
                return Err(protocol("Invalid ClickHouse NULL marker"));
            }
            let mut cells = column(input, inner, count, remaining, style, zone).await?;
            for (value, flag) in cells.iter_mut().zip(nulls) {
                if flag != 0 {
                    *value = None;
                }
            }
            return Ok(cells);
        }
        charge(
            remaining,
            count.saturating_mul(std::mem::size_of::<Option<String>>()),
        )?;
        if let Layout::Object {
            fields,
            typed,
            shared,
        } = ty
        {
            return object::decode(input, fields, *typed, *shared, count, remaining, zone).await;
        }
        let mut values = Vec::with_capacity(count);
        match ty {
            Layout::Aggregate(state) => {
                for _ in 0..count {
                    values.push(Some(state.read(input, remaining).await?));
                }
            }
            Layout::Nothing => {
                bytes(input, count as u64).await?;
                values.resize(count, None);
            }
            Layout::LowCardinality(inner) => {
                let (dictionary_type, nullable) = match inner.as_ref() {
                    Layout::Nullable(item) => (item.as_ref(), true),
                    ty => (ty, false),
                };
                while values.len() < count {
                    let flags = input.read_u64_le().await?;
                    if flags & 0x100 != 0 || flags & 0x200 == 0 {
                        return Err(protocol("ClickHouse TCP requires a local dictionary"));
                    }
                    let keys = usize::try_from(input.read_u64_le().await?)
                        .map_err(|_| protocol("Oversized ClickHouse dictionary"))?;
                    let dictionary =
                        column(input, dictionary_type, keys, remaining, style, zone).await?;
                    let indices = input.read_u64_le().await?;
                    if indices == 0 || indices > (count - values.len()) as u64 {
                        return Err(protocol("Invalid ClickHouse dictionary size"));
                    }
                    for _ in 0..indices {
                        let index = match flags & 0xff {
                            0 => u64::from(input.read_u8().await?),
                            1 => u64::from(input.read_u16_le().await?),
                            2 => u64::from(input.read_u32_le().await?),
                            3 => input.read_u64_le().await?,
                            _ => return Err(protocol("Invalid ClickHouse dictionary index type")),
                        };
                        if nullable && index == 0 {
                            values.push(None);
                            continue;
                        }
                        let value = usize::try_from(index)
                            .ok()
                            .and_then(|index| dictionary.get(index))
                            .ok_or_else(|| protocol("Invalid ClickHouse dictionary index"))?;
                        charge(remaining, value.as_ref().map_or(0, String::len))?;
                        values.push(value.clone());
                    }
                }
            }
            Layout::Array(inner) | Layout::Map(inner, _) => {
                charge(
                    remaining,
                    count.saturating_mul(std::mem::size_of::<std::ops::Range<usize>>()),
                )?;
                let mut offsets = Vec::with_capacity(count);
                let mut total = 0;
                for _ in 0..count {
                    let end = usize::try_from(input.read_u64_le().await?)
                        .map_err(|_| protocol("Oversized ClickHouse array"))?;
                    if end < total {
                        return Err(protocol("Invalid ClickHouse array offsets"));
                    }
                    offsets.push(total..end);
                    total = end;
                }
                let items = column(input, inner, total, remaining, style.nested(), zone).await?;
                let mapped = if let Layout::Map(_, value) = ty {
                    Some((
                        value.quoted(),
                        column(input, value, total, remaining, style.nested(), zone).await?,
                    ))
                } else {
                    None
                };
                for range in offsets {
                    charge(
                        remaining,
                        2 + range
                            .len()
                            .saturating_mul(if mapped.is_some() { 2 } else { 1 }),
                    )?;
                    let mut text = String::from(if mapped.is_some() { "{" } else { "[" });
                    for (i, index) in range.enumerate() {
                        if i > 0 {
                            text.push(',');
                        }
                        if let Some((quote, fields)) = &mapped {
                            append(&mut text, &items[index], true, remaining)?;
                            text.push(':');
                            append(&mut text, &fields[index], *quote, remaining)?;
                        } else {
                            append(&mut text, &items[index], inner.quoted(), remaining)?;
                        }
                    }
                    text.push(if mapped.is_some() { '}' } else { ']' });
                    values.push(Some(text));
                }
            }
            Layout::Tuple(fields) => {
                if fields.is_empty() {
                    bytes(input, count as u64).await?;
                }
                let named = fields.first().is_some_and(|(name, _)| name.is_some());
                charge(remaining, count.saturating_mul(2 + fields.len()))?;
                let (open, close) = if named {
                    ("{", '}')
                } else if style == Style::Document {
                    ("[", ']')
                } else {
                    ("(", ')')
                };
                values.resize_with(count, || Some(open.to_owned()));
                for (index, (name, field)) in fields.iter().enumerate() {
                    let key = name
                        .as_deref()
                        .map(|name| {
                            serde_json::to_string(name)
                                .map_err(|_| protocol("Invalid ClickHouse tuple key"))
                        })
                        .transpose()?;
                    if let Some(key) = &key {
                        charge(remaining, (key.len() + 1).saturating_mul(count))?;
                    }
                    let cells =
                        column(input, field, count, remaining, style.nested(), zone).await?;
                    for (out, value) in values.iter_mut().flatten().zip(cells) {
                        if index > 0 {
                            out.push(',');
                        }
                        if let Some(key) = &key {
                            out.push_str(key);
                            out.push(':');
                        }
                        append(out, &value, field.quoted(), remaining)?;
                    }
                }
                for tuple in values.iter_mut().flatten() {
                    tuple.push(close);
                }
            }
            Layout::Shared => {
                for _ in 0..count {
                    values.push(Some(shared::value(input, remaining, style, zone).await?));
                }
            }
            Layout::Variant(types, encoding) => {
                charge(remaining, count)?;
                let tags = prefix::tags(input, encoding, types.len(), count).await?;
                let mut sizes = vec![0usize; types.len()];
                for &tag in &tags {
                    if tag != 255 {
                        *sizes.get_mut(usize::from(tag)).ok_or_else(|| {
                            protocol("ClickHouse variant discriminator out of range")
                        })? += 1;
                    }
                }
                // Each alternative is one dense, independently typed stream.
                let mut streams = Vec::with_capacity(types.len());
                for (item, n) in types.iter().zip(sizes) {
                    streams.push(
                        column(input, item, n, remaining, style, zone)
                            .await?
                            .into_iter(),
                    );
                }
                for tag in tags {
                    if tag == 255 {
                        values.push(None);
                        continue;
                    }
                    let index = usize::from(tag);
                    let item = streams[index]
                        .next()
                        .ok_or_else(|| protocol("Incomplete ClickHouse variant data"))?;
                    if style != Style::Cell && types[index].quoted() {
                        let mut quoted = String::new();
                        append(&mut quoted, &item, true, remaining)?;
                        values.push(Some(quoted));
                    } else {
                        values.push(item);
                    }
                }
            }
            _ => {
                for _ in 0..count {
                    let text = leaf(input, ty, style == Style::Document).await?;
                    charge(remaining, text.len())?;
                    values.push(Some(text));
                }
            }
        }
        Ok(values)
    })
}

fn append(
    out: &mut String,
    value: &Option<String>,
    quoted: bool,
    remaining: &mut usize,
) -> Result<(), Error> {
    let Some(value) = value else {
        charge(remaining, 4)?;
        out.push_str("null");
        return Ok(());
    };
    if quoted {
        // Account for JSON expansion before allocation, including controls.
        let len = value.bytes().fold(2usize, |n, b| {
            n + match b {
                b'"' | b'\\' | 8 | 9 | 10 | 12 | 13 => 2,
                0..=31 => 6,
                _ => 1,
            }
        });
        charge(remaining, len)?;
        out.push_str(
            &serde_json::to_string(value).map_err(|_| protocol("Invalid ClickHouse string"))?,
        );
    } else {
        charge(remaining, value.len())?;
        out.push_str(value);
    }
    Ok(())
}

pub(super) async fn read(
    input: &mut Reader<'_>,
    rows: &mut ClickHouseRows,
    limits: Limits,
    remaining: &mut usize,
    zone: Option<klickhouse::Tz>,
) -> Result<(), Error> {
    // BlockInfo is a terminated set of tagged fields at this revision.
    loop {
        match var(input).await? {
            0 => break,
            1 => {
                input.read_u8().await?;
            }
            2 => {
                input.read_i32_le().await?;
            }
            _ => return Err(protocol("Unexpected ClickHouse block field")),
        }
    }
    let width = var(input).await? as usize;
    let count = var(input).await? as usize;
    if width == 0 && count == 0 {
        return Ok(());
    }
    if width == 0 || width > 16384 || count > 1_000_000 {
        return Err(protocol("Invalid or oversized ClickHouse block"));
    }
    let start = rows.rows.len();
    let keep = count.min(limits.max_rows.saturating_sub(start));
    let initial = rows.columns.is_empty();
    if !initial && width != rows.columns.len() {
        return Err(protocol("ClickHouse block changed width"));
    }
    charge(remaining, keep.saturating_mul(std::mem::size_of::<Cells>()))?;
    rows.rows.resize_with(start + keep, Vec::new);
    for index in 0..width {
        let name = text(input).await?;
        let type_name = text(input).await?;
        let mut ty = Layout::parse(&type_name, zone)?;
        let spec = ClickHouseColumn { name, type_name };
        if initial {
            charge(
                remaining,
                spec.name.len() + spec.type_name.len() + std::mem::size_of::<ClickHouseColumn>(),
            )?;
            rows.columns.push(spec);
        } else if rows.columns[index] != spec {
            return Err(protocol("ClickHouse columns changed between blocks"));
        }
        if count == 0 {
            continue;
        }
        prefix::read(input, &mut ty, remaining, zone, 0).await?;
        let cells = column(input, &ty, count, remaining, Style::Cell, zone).await?;
        for (row, value) in rows.rows[start..].iter_mut().zip(cells) {
            row.push(value);
        }
    }
    if keep < count {
        rows.truncated = Some(ClickHouseTruncation::Rows);
    }
    Ok(())
}
