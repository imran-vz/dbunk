//! Aggregate states in Native have no length prefix. Only consume a cell
//! when the declared function, version and input type fix its wire format.
//! A state is shown as a JSON object retaining its components. In particular,
//! an average is still a sum and count, never a rounded quotient.
mod arena;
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
    Single(&'static str, Type),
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
    pub(in crate::clickhouse::native) fn parse(
        name: &str,
        mut values: Vec<Layout>,
    ) -> Result<Self, Error> {
        // count(Nullable(T)) uses its own adapter with the same count state.
        if name == "count" && values.len() <= 1 {
            return Ok(Self {
                kind: Kind::Count,
                nullable: false,
            });
        }
        if let Some(sequence) = sequence::Sequence::parse(name, &mut values)? {
            return Ok(Self {
                kind: Kind::Sequence(sequence),
                nullable: false,
            });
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
            "min" | "max" | "any" | "anyLast"
                if !nullable
                    && (plain_number(&ty)
                        || matches!(ty, Type::String | Type::Date | Type::DateTime(_))) =>
            {
                let label = match name {
                    "min" => "min",
                    "max" => "max",
                    "any" => "any",
                    _ => "anyLast",
                };
                Kind::Single(label, ty)
            }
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
                if matches!(ty, Type::String) {
                    // SingleValueDataString uses a signed size including the
                    // trailing NUL. -1 encodes an absent value, 1 an empty one.
                    let len = input.read_i32_le().await?;
                    match len {
                        -1 => out.push_str("null"),
                        1.. => {
                            let raw = bytes(input, (len - 1) as u64).await?;
                            if input.read_u8().await? != 0 {
                                return Err(protocol(
                                    "Invalid ClickHouse aggregate string terminator",
                                ));
                            }
                            append(&mut out, &Some(render_string(raw, true)?), true, remaining)?;
                        }
                        _ => return Err(protocol("Invalid ClickHouse aggregate string length")),
                    }
                } else if flag(input).await? {
                    item(&mut out, input, ty, remaining).await?;
                } else {
                    out.push_str("null");
                }
                out.push('}');
            }
            Kind::Sequence(series) => series.read(input, &mut out, remaining).await?,
        }
        Ok(out)
    }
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
