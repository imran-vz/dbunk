//! Overflow values in Dynamic and JSON have a different, row-wise encoding.
//! Accept binary type IDs only where the scalar layout is unambiguous. Never
//! guess a type based on payload length or consume bytes from the next value.
use super::{append, charge, leaf, protocol, var, Error, Layout, Reader, Type};
use tokio::io::AsyncReadExt;

const UNSUPPORTED: &str = "Unsupported ClickHouse shared value. Try output_format_native_write_json_as_string = 1 for JSON, cast Dynamic to String, or use HTTP";

async fn primitive(code: u8, input: &mut Reader<'_>) -> Result<Layout, Error> {
    Ok(Layout::Scalar(match code {
        0x01 => Type::UInt8,
        0x02 => Type::UInt16,
        0x03 => Type::UInt32,
        0x04 => Type::UInt64,
        0x05 => Type::UInt128,
        0x06 => Type::UInt256,
        0x07 => Type::Int8,
        0x08 => Type::Int16,
        0x09 => Type::Int32,
        0x0a => Type::Int64,
        0x0b => Type::Int128,
        0x0c => Type::Int256,
        0x0d => Type::Float32,
        0x0e => Type::Float64,
        0x0f => Type::Date,
        0x10 => return Ok(Layout::Date32),
        0x15 => Type::String,
        0x19..=0x1c => {
            let precision = input.read_u8().await?;
            let scale = input.read_u8().await?;
            if scale > precision {
                return Err(protocol(UNSUPPORTED));
            }
            let scale = usize::from(scale);
            match (code, precision) {
                (0x19, 1..=9) => Type::Decimal32(scale),
                (0x1a, 10..=18) => Type::Decimal64(scale),
                (0x1b, 19..=38) => Type::Decimal128(scale),
                (0x1c, 39..=76) => Type::Decimal256(scale),
                _ => return Err(protocol(UNSUPPORTED)),
            }
        }
        0x1d => Type::Uuid,
        0x28 => Type::Ipv4,
        0x29 => Type::Ipv6,
        0x2d => return Ok(Layout::Bool),
        0x31 => Type::BFloat16,
        _ => return Err(protocol(UNSUPPORTED)),
    }))
}

pub(super) async fn value(
    input: &mut Reader<'_>,
    remaining: &mut usize,
    nested: bool,
) -> Result<String, Error> {
    let size = var(input).await?;
    if size < 2 || size > input.limit() {
        return Err(protocol("Invalid ClickHouse shared value length"));
    }
    let rest = input.limit() - size;
    input.set_limit(size);
    let code = input.read_u8().await?;
    let array = code == 0x1e;
    let item = if array { input.read_u8().await? } else { code };
    let ty = primitive(item, input).await?;
    let quoted = ty.quoted() && (array || nested);
    let mut out = String::new();
    let n = if array {
        let n = var(input).await?;
        if n > input.limit() || n > 1_000_000 {
            return Err(protocol("Invalid ClickHouse shared array size"));
        }
        charge(remaining, n as usize + 2)?;
        out.push('[');
        n
    } else {
        1
    };
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        let raw = leaf(input, &ty, true).await?;
        append(&mut out, &Some(raw), quoted, remaining)?;
    }
    if array {
        out.push(']');
    }
    if input.limit() != 0 {
        return Err(protocol(
            "Invalid trailing bytes in ClickHouse shared value",
        ));
    }
    input.set_limit(rest);
    Ok(out)
}
