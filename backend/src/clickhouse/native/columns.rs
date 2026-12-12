//! Use klickhouse's native type grammar. Decode the wire values under an
//! explicit budget: readers which allocate directly from nested offsets or
//! expand an entire low-cardinality dictionary can exceed the response cap.
use super::{bytes, protocol, text, var, Error, Limits, Reader};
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

fn render_string(value: Vec<u8>) -> String {
    String::from_utf8(value).unwrap_or_else(|err| crate::bytes_to_hex(err.as_bytes()))
}

fn decimal(mut digits: String, scale: usize) -> Result<String, Error> {
    if scale > 76 {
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
    chrono::DateTime::from_timestamp(seconds, nanos)
        .map(|time| time.with_timezone(zone).to_rfc3339())
        .ok_or_else(|| protocol("Invalid ClickHouse timestamp"))
}

async fn scalar(input: &mut Reader<'_>, ty: &Type) -> Result<String, Error> {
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
            render_string(bytes(input, size).await?)
        }
        Type::FixedString(size) => render_string(bytes(input, *size as u64).await?),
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
                .map_or_else(|| n.to_string(), |(value, _)| value.clone())
        }
        Type::Enum16(options) => {
            let n = input.read_i16_le().await?;
            options
                .iter()
                .find(|(_, id)| *id == n)
                .map_or_else(|| n.to_string(), |(value, _)| value.clone())
        }
        _ => {
            return Err(protocol(
                "Unsupported native ClickHouse type. Cast to String or use HTTP",
            ))
        }
    })
}

fn prefixes(ty: &Type) -> usize {
    match ty {
        Type::LowCardinality(_) => 1,
        Type::Nullable(inner) | Type::Array(inner) => prefixes(inner),
        Type::Map(key, value) => prefixes(key) + prefixes(value),
        Type::Tuple(types) => types.iter().map(prefixes).sum(),
        _ => 0,
    }
}

fn column<'a>(
    input: &'a mut Reader<'_>,
    ty: &'a Type,
    count: usize,
    remaining: &'a mut usize,
) -> BoxFuture<'a, Result<Cells, Error>> {
    Box::pin(async move {
        charge(
            remaining,
            count.saturating_mul(std::mem::size_of::<Option<String>>()),
        )?;
        let mut values = Vec::with_capacity(count);
        if count == 0 {
            return Ok(values);
        }
        match ty {
            Type::Nullable(inner) => {
                let nulls = bytes(input, count as u64).await?;
                let mut cells = column(input, inner, count, remaining).await?;
                for (value, flag) in cells.iter_mut().zip(nulls) {
                    if flag != 0 {
                        *value = None;
                    }
                }
                return Ok(cells);
            }
            Type::LowCardinality(inner) => {
                while values.len() < count {
                    let flags = input.read_u64_le().await?;
                    if flags & 0x100 != 0 || flags & 0x200 == 0 {
                        return Err(protocol("ClickHouse TCP requires a local dictionary"));
                    }
                    let keys = input.read_u64_le().await?;
                    let dictionary =
                        column(input, inner.strip_null(), keys as usize, remaining).await?;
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
                        if inner.is_nullable() && index == 0 {
                            values.push(None);
                            continue;
                        }
                        let value = dictionary
                            .get(index as usize)
                            .ok_or_else(|| protocol("Invalid ClickHouse dictionary index"))?;
                        charge(remaining, value.as_ref().map_or(0, String::len))?;
                        values.push(value.clone());
                    }
                }
            }
            Type::Array(inner) | Type::Map(inner, _) => {
                let mut offsets = Vec::with_capacity(count);
                let mut total = 0;
                for _ in 0..count {
                    let end = input.read_u64_le().await? as usize;
                    if end < total {
                        return Err(protocol("Invalid ClickHouse array offsets"));
                    }
                    offsets.push(total..end);
                    total = end;
                }
                let items = column(input, inner, total, remaining).await?;
                let mapped = if let Type::Map(_, value) = ty {
                    Some(column(input, value, total, remaining).await?)
                } else {
                    None
                };
                for range in offsets {
                    let mut text = String::from(if mapped.is_some() { "{" } else { "[" });
                    for (i, index) in range.enumerate() {
                        if i > 0 {
                            text.push(',');
                        }
                        if let Some(mapped) = &mapped {
                            append(&mut text, &items[index], &Type::String)?;
                            text.push(':');
                            append(&mut text, &mapped[index], ty.unwrap_map().1)?;
                        } else {
                            append(&mut text, &items[index], inner)?;
                        }
                    }
                    text.push(if mapped.is_some() { '}' } else { ']' });
                    charge(remaining, text.len())?;
                    values.push(Some(text));
                }
            }
            Type::Tuple(types) => {
                let mut tuples = vec!["(".to_owned(); count];
                for (index, ty) in types.iter().enumerate() {
                    let fields = column(input, ty, count, remaining).await?;
                    for (tuple, field) in tuples.iter_mut().zip(fields) {
                        if index > 0 {
                            tuple.push(',');
                        }
                        append(tuple, &field, ty)?;
                    }
                }
                for mut tuple in tuples {
                    tuple.push(')');
                    charge(remaining, tuple.len())?;
                    values.push(Some(tuple));
                }
            }
            _ => {
                for _ in 0..count {
                    let value = scalar(input, ty).await?;
                    charge(remaining, value.len())?;
                    values.push(Some(value));
                }
            }
        }
        Ok(values)
    })
}

fn append(output: &mut String, value: &Option<String>, ty: &Type) -> Result<(), Error> {
    let Some(value) = value else {
        output.push_str("null");
        return Ok(());
    };
    match ty.strip_low_cardinality().strip_null() {
        Type::String
        | Type::FixedString(_)
        | Type::Enum8(_)
        | Type::Enum16(_)
        | Type::Date
        | Type::DateTime(_)
        | Type::DateTime64(_, _)
        | Type::Uuid
        | Type::Ipv4
        | Type::Ipv6 => output.push_str(
            &serde_json::to_string(value).map_err(|_| protocol("Invalid ClickHouse string"))?,
        ),
        _ => output.push_str(value),
    }
    Ok(())
}

pub(super) async fn read(
    input: &mut Reader<'_>,
    rows: &mut ClickHouseRows,
    limits: Limits,
    remaining: &mut usize,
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
        if type_name.len() > 4096 || type_name.matches('(').count() > 64 {
            return Err(protocol("Oversized ClickHouse type description"));
        }
        let date32 = type_name == "Date32";
        let ty = if date32 {
            Type::Int32
        } else {
            std::panic::catch_unwind(|| type_name.parse::<Type>())
                .map_err(|_| protocol("Invalid ClickHouse type description"))?
                .map_err(|_| protocol("Unsupported ClickHouse type. Cast to String or use HTTP"))?
        };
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
        for _ in 0..prefixes(&ty) {
            if input.read_u64_le().await? != 1 {
                return Err(protocol("Invalid dictionary version"));
            }
        }
        let cells = column(input, &ty, count, remaining).await?;
        for (row, mut value) in rows.rows[start..].iter_mut().zip(cells) {
            if date32 {
                value = Some(
                    value
                        .as_deref()
                        .and_then(|n| n.parse().ok())
                        .and_then(chrono::NaiveDate::from_epoch_days)
                        .ok_or_else(|| protocol("Invalid ClickHouse date"))?
                        .to_string(),
                );
            }
            row.push(value);
        }
    }
    if keep < count {
        rows.truncated = Some(ClickHouseTruncation::Rows);
    }
    Ok(())
}
