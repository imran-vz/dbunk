//! Non-scalar groups store a length-prefixed, row-major arena value. Inside
//! that frame, strings and arrays have fixed-width sizes (unlike RowBinary)
//! and strings include a trailing zero. Never read across a frame boundary.
use super::super::{leaf, BoxFuture};
use super::*;

const BAD: &str = "Invalid ClickHouse aggregate element frame";

pub(super) fn supported(ty: &Layout) -> bool {
    match ty {
        Layout::Scalar(Type::FixedString(0)) => false,
        Layout::Scalar(_) | Layout::Bool | Layout::Date32 | Layout::Time(_) => true,
        Layout::Nullable(inner) | Layout::Array(inner) => supported(inner),
        Layout::Map(key, value) => supported(key) && supported(value),
        Layout::Tuple(fields) => !fields.is_empty() && fields.iter().all(|(_, ty)| supported(ty)),
        _ => false,
    }
}

pub(super) async fn read(
    input: &mut Reader<'_>,
    ty: &Layout,
    out: &mut String,
    remaining: &mut usize,
    packed_array: bool,
) -> Result<(), Error> {
    let size = var(input).await?;
    if size > input.limit() {
        return Err(protocol(BAD));
    }
    let rest = input.limit() - size;
    input.set_limit(size);
    let mut nodes = 1_000_000;
    if packed_array {
        // groupUniqArray uses ColumnArray::getDataAt for arrays of
        // fixed-size numbers. The enclosing frame supplies the only length.
        let Layout::Array(child) = ty else {
            return Err(unsupported());
        };
        charge(remaining, 2)?;
        out.push('[');
        while input.limit() > 0 {
            if input.limit() < size {
                charge(remaining, 1)?;
                out.push(',');
            }
            render(input, child, out, remaining, &mut nodes).await?;
        }
        out.push(']');
    } else {
        render(input, ty, out, remaining, &mut nodes).await?;
    }
    if input.limit() != 0 {
        return Err(protocol(BAD));
    }
    input.set_limit(rest);
    Ok(())
}

fn render<'a>(
    input: &'a mut Reader<'_>,
    ty: &'a Layout,
    out: &'a mut String,
    remaining: &'a mut usize,
    nodes: &'a mut u64,
) -> BoxFuture<'a, Result<(), Error>> {
    Box::pin(async move {
        *nodes = nodes.checked_sub(1).ok_or_else(|| protocol(BAD))?;
        match ty {
            Layout::Scalar(Type::String) => {
                let len = input.read_u64_le().await?;
                if len == 0 || len > input.limit() {
                    return Err(protocol(BAD));
                }
                let raw = bytes(input, len - 1).await?;
                if input.read_u8().await? != 0 {
                    return Err(protocol(BAD));
                }
                append(out, &Some(render_string(raw, true)?), true, remaining)?;
            }
            Layout::Nullable(child) => {
                if flag(input).await? {
                    append(out, &None, false, remaining)?;
                } else {
                    render(input, child, out, remaining, nodes).await?;
                }
            }
            Layout::Array(child) | Layout::Map(child, _) => {
                let count = input.read_u64_le().await?;
                if count > input.limit() || count > *nodes {
                    return Err(protocol(BAD));
                }
                // A Map is an ordered array of key/value pairs. Preserve
                // duplicate keys and distinguish numeric keys from strings.
                let map = matches!(ty, Layout::Map(..));
                charge(remaining, 2 + count as usize * if map { 4 } else { 1 })?;
                out.push('[');
                for index in 0..count {
                    if index > 0 {
                        out.push(',');
                    }
                    if map {
                        out.push('[');
                    }
                    render(input, child, out, remaining, nodes).await?;
                    if let Layout::Map(_, value) = ty {
                        out.push(',');
                        render(input, value, out, remaining, nodes).await?;
                        out.push(']');
                    }
                }
                out.push(']');
            }
            Layout::Tuple(fields) => {
                let named = fields.first().is_some_and(|(n, _)| n.is_some());
                charge(remaining, 2 + fields.len() * 2)?;
                out.push(if named { '{' } else { '[' });
                for (i, (name, child)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if named {
                        append(out, name, true, remaining)?;
                        out.push(':');
                    }
                    render(input, child, out, remaining, nodes).await?;
                }
                out.push(if named { '}' } else { ']' });
            }
            _ => {
                let value = leaf(input, ty, true).await?;
                let quoted = ty.quoted() || matches!(value.as_str(), "NaN" | "inf" | "-inf");
                append(out, &Some(value), quoted, remaining)?;
            }
        }
        Ok(())
    })
}
