//! ClickHouse SpaceSaving states contain all retained counters (not just the
//! winners), followed by a VarUInt array of filter estimates.
use super::*;

const INVALID: &str = "Invalid or oversized ClickHouse Top-K state";
const MAX_ITEMS: u64 = 1_000_000;

pub(super) struct TopK {
    key: Key,
    capacity: u64,
}

enum Key {
    Direct(Layout),
    Framed { layout: Layout, packed: bool },
}

// For topK the second parameter is a load factor. The approximate
// functions instead accept an absolute number of retained counters.
fn capacity(params: Option<&str>, approximate: bool) -> Result<u64, Error> {
    let Some(params) = params else { return Ok(30) };
    let mut parts = params.split(',').map(str::trim);
    let positive = |v: &str| {
        v.parse::<u64>()
            .ok()
            .filter(|n| (1..=0xff_ffff).contains(n))
            .ok_or_else(unsupported)
    };
    let k = positive(parts.next().ok_or_else(unsupported)?)?;
    let size = parts.next().map(positive).transpose()?;
    if parts.next().is_some_and(|s| s != "'counts'") || parts.next().is_some() {
        return Err(unsupported());
    }
    let reserved = if approximate {
        size.unwrap_or(30)
    } else {
        k * size.unwrap_or(3)
    };
    if reserved > 0xff_ffff {
        return Err(unsupported());
    }
    Ok(reserved.min(MAX_ITEMS))
}

impl TopK {
    pub(super) fn parse(name: &str, types: &mut Vec<Layout>) -> Result<Option<Self>, Error> {
        let (name, params) = sequence::function(name)?;
        let weighted = match name {
            "topK" | "approx_top_k" | "approx_top_count" => false,
            "topKWeighted" | "approx_top_sum" => true,
            _ => return Ok(None),
        };
        if weighted {
            let Some(Layout::Scalar(ty)) = types.pop() else {
                return Err(unsupported());
            };
            if !numeric_field(&ty) || matches!(ty, Type::Float32 | Type::Float64) {
                return Err(unsupported());
            }
        }
        let key = types.pop().ok_or_else(unsupported)?;
        if !types.is_empty() {
            return Err(unsupported());
        }
        let key = match key {
            Layout::Bool => Key::Direct(Layout::Bool),
            Layout::Scalar(ty)
                if numeric_field(&ty)
                    || matches!(
                        ty,
                        Type::BFloat16
                            | Type::String
                            | Type::Date
                            | Type::DateTime(_)
                            | Type::Ipv4
                            | Type::Enum8(_)
                            | Type::Enum16(_)
                    ) =>
            {
                Key::Direct(Layout::Scalar(ty))
            }
            layout @ (Layout::Tuple(_)
            | Layout::Map(..)
            | Layout::Array(_)
            | Layout::Date32
            | Layout::Scalar(
                Type::Decimal32(_)
                | Type::Decimal64(_)
                | Type::Decimal128(_)
                | Type::Decimal256(_)
                | Type::DateTime64(..)
                | Type::FixedString(_)
                | Type::Uuid
                | Type::Ipv6,
            )) if arena::supported(&layout) => {
                // Arrays of fixed-width scalars use the enclosing key frame
                // for their byte length and carry no separate element count.
                let packed = matches!(&layout, Layout::Array(child)
                    if matches!(child.as_ref(), Layout::Bool | Layout::Date32 | Layout::Time(_) | Layout::Scalar(_))
                    && !matches!(child.as_ref(),Layout::Scalar(Type::String)));
                Key::Framed { layout, packed }
            }
            _ => return Err(unsupported()),
        };
        Ok(Some(Self {
            key,
            capacity: capacity(params, name.starts_with("approx_"))?,
        }))
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        out: &mut String,
        remaining: &mut usize,
    ) -> Result<(), Error> {
        let n = var(input).await?;
        if n > self.capacity || n > input.limit() / 3 {
            return Err(protocol(INVALID));
        }
        out.push_str("{\"counters\":[");
        for i in 0..n {
            charge(remaining, 32)?;
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"key\":");
            match &self.key {
                Key::Direct(ty) => arena::row(input, ty, out, remaining).await?,
                Key::Framed { layout, packed } => {
                    arena::read(input, layout, out, remaining, *packed).await?
                }
            }
            let count = var(input).await?;
            let error = var(input).await?;
            if error > count {
                return Err(protocol(INVALID));
            }
            let tail = format!(",\"count\":{count},\"error\":{error}}}");
            charge(remaining, tail.len())?;
            out.push_str(&tail);
        }
        // Keep the array reconstructible without expanding a mostly empty
        // filter to thousands of zeroes in the result grid.
        let size = var(input).await?;
        if size == 0 || size > MAX_ITEMS || size > input.limit() {
            return Err(protocol(INVALID));
        }
        out.push_str(&format!("],\"filterSize\":{size},\"filter\":["));
        let mut first = true;
        for i in 0..size {
            let value = var(input).await?;
            if value != 0 {
                let pair = format!("[{i},{value}]");
                charge(remaining, pair.len() + 1)?;
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&pair);
            }
        }
        out.push_str("]}");
        Ok(())
    }
}
