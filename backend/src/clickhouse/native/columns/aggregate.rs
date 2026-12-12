//! Aggregate states in Native have no length prefix. Only consume a cell
//! when the declared function, version and input type fix its wire format.
//! A state is shown as a JSON object retaining its components. In particular,
//! an average is still a sum and count, never a rounded quotient.
mod arena;
mod distinct;
mod sequence;
use super::{
    append, bytes, charge, protocol, render_string, scalar, var, Error, Layout, Reader, Type,
};
use tokio::io::AsyncReadExt;

pub(in crate::clickhouse::native) fn unsupported() -> Error {
    protocol("Unsupported ClickHouse aggregate state. Select finalizeAggregation(column) for its result or hex(toString(column)) for the serialized state")
}

enum Kind {
    Count,
    Sum(Type),
    Kahan,
    Average(Type),
    Single(&'static str, Layout),
    Arg(&'static str, Layout, Layout),
    Distinct(distinct::Distinct),
    Sequence(sequence::Sequence),
}

pub(in crate::clickhouse::native) struct State {
    kind: Kind,
    nullable: bool,
}

// AggregateFunctionSum and AggregateFunctionAvg store NearestFieldType.
// Decimal accumulators widen to at least Decimal128 and retain their scale.
fn accumulator(value: &Type) -> Option<Type> {
    use Type::*;
    Some(match value {
        UInt8 | UInt16 | UInt32 | UInt64 => UInt64,
        Int8 | Int16 | Int32 | Int64 => Int64,
        Int128 | Int256 | UInt128 | UInt256 => value.clone(),
        Float32 | Float64 | BFloat16 => Float64,
        Decimal32(scale) | Decimal64(scale) | Decimal128(scale) => Decimal128(*scale),
        Decimal256(scale) => Decimal256(*scale),
        _ => return None,
    })
}

fn plain_number(value: &Type) -> bool {
    use Type::*;
    matches!(
        value,
        UInt8 | UInt16 | UInt32 | UInt64 | Int8 | Int16 | Int32 | Int64 | Float32 | Float64
    )
}

impl State {
    fn plain(kind: Kind) -> Self {
        Self {
            kind,
            nullable: false,
        }
    }

    pub(in crate::clickhouse::native) fn parse(
        name: &str,
        mut values: Vec<Layout>,
    ) -> Result<Self, Error> {
        // count(Nullable(T)) uses its own adapter with the same count state.
        if name == "count" && values.len() <= 1 {
            return Ok(Self::plain(Kind::Count));
        }
        let single = |ty: &Layout| !matches!(ty, Layout::Nullable(_)) && arena::supported(ty);
        match (name, values.as_slice()) {
            ("argMin" | "argMax", [arg, value]) if single(arg) && single(value) => {
                let value = values.pop().ok_or_else(unsupported)?;
                let arg = values.pop().ok_or_else(unsupported)?;
                let label = if name == "argMin" { "argMin" } else { "argMax" };
                return Ok(Self::plain(Kind::Arg(label, arg, value)));
            }
            ("min" | "max" | "any" | "anyLast", [ty]) if single(ty) => {
                let label = match name {
                    "min" => "min",
                    "max" => "max",
                    "any" => "any",
                    _ => "anyLast",
                };
                let value = values.pop().ok_or_else(unsupported)?;
                return Ok(Self::plain(Kind::Single(label, value)));
            }
            _ => (),
        }
        if let Some(state) = distinct::Distinct::parse(name, &values)? {
            return Ok(Self::plain(Kind::Distinct(state)));
        }
        if let Some(sequence) = sequence::Sequence::parse(name, &mut values)? {
            return Ok(Self::plain(Kind::Sequence(sequence)));
        }
        if values.len() != 1 {
            return Err(unsupported());
        }
        let (ty, nullable) = match values.pop().ok_or_else(unsupported)? {
            Layout::Nullable(inner) => (*inner, true),
            other => (other, false),
        };
        let Layout::Scalar(ty) = ty else {
            return Err(unsupported());
        };
        let kind = match name {
            "sum" => Kind::Sum(accumulator(&ty).ok_or_else(unsupported)?),
            "avg" => Kind::Average(accumulator(&ty).ok_or_else(unsupported)?),
            "sumWithOverflow" if accumulator(&ty).is_some() => Kind::Sum(ty),
            "sumKahan" if plain_number(&ty) => Kind::Kahan,
            _ => return Err(unsupported()),
        };
        Ok(Self { kind, nullable })
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        remaining: &mut usize,
    ) -> Result<String, Error> {
        if self.nullable && !flag(input).await? {
            let empty = r#"{"empty":true}"#;
            charge(remaining, empty.len())?;
            return Ok(empty.into());
        }
        let mut out = String::new();
        // Reserve space for the object delimiters, fixed keys and counters.
        charge(remaining, 64)?;
        match &self.kind {
            Kind::Count => out = format!("{{\"count\":{}}}", var(input).await?),
            Kind::Sum(ty) | Kind::Average(ty) => {
                out.push_str("{\"sum\":");
                item(&mut out, input, ty, remaining).await?;
                if matches!(self.kind, Kind::Average(_)) {
                    out.push_str(&format!(",\"count\":{}", var(input).await?));
                }
                out.push('}');
            }
            Kind::Kahan => {
                out.push_str("{\"sum\":");
                item(&mut out, input, &Type::Float64, remaining).await?;
                out.push_str(",\"compensation\":");
                item(&mut out, input, &Type::Float64, remaining).await?;
                out.push('}');
            }
            Kind::Single(name, ty) => {
                out.push_str(&format!("{{\"{name}\":"));
                single(&mut out, input, ty, remaining).await?;
                out.push('}');
            }
            Kind::Arg(name, arg, value) => {
                out.push_str(&format!("{{\"{name}\":"));
                let present = single(&mut out, input, arg, remaining).await?;
                out.push_str(if *name == "argMin" {
                    ",\"min\":"
                } else {
                    ",\"max\":"
                });
                if present != single(&mut out, input, value, remaining).await? {
                    return Err(protocol("Inconsistent ClickHouse argMin/argMax state"));
                }
                out.push('}');
            }
            Kind::Distinct(state) => state.read(input, &mut out, remaining).await?,
            Kind::Sequence(series) => series.read(input, &mut out, remaining).await?,
        }
        Ok(out)
    }
}

// SingleValueDataString writes a signed size including the trailing NUL.
// All other values use a presence flag and the type's binary serialization.
async fn single(
    out: &mut String,
    input: &mut Reader<'_>,
    ty: &Layout,
    remaining: &mut usize,
) -> Result<bool, Error> {
    if matches!(ty, Layout::Scalar(Type::String)) {
        match input.read_i32_le().await? {
            -1 => (),
            len @ 1.. => {
                let raw = bytes(input, (len - 1) as u64).await?;
                if input.read_u8().await? != 0 {
                    return Err(protocol("Invalid ClickHouse aggregate string terminator"));
                }
                append(out, &Some(render_string(raw, true)?), true, remaining)?;
                return Ok(true);
            }
            _ => return Err(protocol("Invalid ClickHouse aggregate string length")),
        }
    } else if flag(input).await? {
        arena::row(input, ty, out, remaining).await?;
        return Ok(true);
    }
    out.push_str("null");
    Ok(false)
}

async fn flag(input: &mut Reader<'_>) -> Result<bool, Error> {
    match input.read_u8().await? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(protocol("Invalid ClickHouse aggregate presence flag")),
    }
}

async fn item(
    out: &mut String,
    input: &mut Reader<'_>,
    ty: &Type,
    remaining: &mut usize,
) -> Result<(), Error> {
    let value = scalar(input, ty, true).await?;
    let quoted = matches!(
        ty,
        Type::String
            | Type::Date
            | Type::DateTime(_)
            | Type::DateTime64(..)
            | Type::Ipv4
            | Type::Ipv6
            | Type::Uuid
    ) || matches!(value.as_str(), "NaN" | "inf" | "-inf");
    append(out, &Some(value), quoted, remaining)
}
