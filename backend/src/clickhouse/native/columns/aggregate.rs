//! Aggregate states in Native have no length prefix. Only consume a cell
//! when the declared function, version and input type fix its wire format.
//! A state is shown as a JSON object retaining its components. In particular,
//! an average is still a sum and count, never a rounded quotient.
mod arena;
mod distinct;
mod distribution;
mod moments;
mod sequence;
mod top_k;
use super::{
    append, bytes, charge, protocol, render_string, scalar, var, Error, Layout, Reader, Type,
};
use tokio::io::AsyncReadExt;

pub(in crate::clickhouse::native) fn unsupported() -> Error {
    protocol("Unsupported ClickHouse aggregate state. Select finalizeAggregation(column) for its result or hex(toString(column)) for the serialized state")
}

enum Kind {
    Count,
    ForEach(Box<State>),
    Distribution(distribution::Distribution),
    Sum(Type),
    Kahan,
    Bitwise(&'static str, Type),
    WeightedAverage(Type),
    Moments(moments::Moments),
    Average(Type),
    Single(&'static str, Layout),
    Arg(&'static str, Layout, Layout),
    Distinct(distinct::Distinct),
    Sequence(sequence::Sequence),
    TopK(top_k::TopK),
}

pub(in crate::clickhouse::native) struct State {
    kind: Kind,
    prefix: Prefix,
}

// ClickHouse's Null combinator either omits the prefix, marks absent
// results or writes an unconditional true byte before the default state.
enum Prefix {
    None,
    Presence,
    AlwaysSet,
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

fn numeric_field(ty: &Type) -> bool {
    plain_number(ty)
        || matches!(
            ty,
            Type::Int128 | Type::Int256 | Type::UInt128 | Type::UInt256
        )
}

fn without_dictionary(ty: Layout) -> Layout {
    match ty {
        Layout::LowCardinality(inner) => *inner,
        other => other,
    }
}

impl State {
    pub(in crate::clickhouse::native) fn parse(
        name: &str,
        values: Vec<Layout>,
    ) -> Result<Self, Error> {
        Self::nested(name, values, 0)
    }

    fn nested(name: &str, mut values: Vec<Layout>, depth: u8) -> Result<Self, Error> {
        if depth > 8 {
            return Err(unsupported());
        }
        let (function, params) = sequence::function(name)?;
        let nested = function.strip_suffix("If");
        let condition_nullable = if nested.is_some() {
            let condition = without_dictionary(values.pop().ok_or_else(unsupported)?);
            let (ty, nullable) = match condition {
                Layout::Nullable(ty) => (*ty, true),
                ty => (ty, false),
            };
            if !matches!(ty, Layout::Scalar(Type::UInt8) | Layout::Bool) {
                return Err(unsupported());
            }
            nullable
        } else {
            false
        };
        let base = nested.unwrap_or(function);
        // Array aggregates serialize the nested state directly. ForEach
        // stores one complete nested state per array position.
        if let Some(inner) = base.strip_suffix("ForEach").or_else(|| {
            base.strip_suffix("Array")
                .filter(|_| !matches!(base, "groupArray" | "groupUniqArray"))
        }) {
            if condition_nullable || values.is_empty() {
                return Err(unsupported());
            }
            let elements = values
                .into_iter()
                .map(|ty| match ty {
                    Layout::Array(element) => Ok(*element),
                    _ => Err(unsupported()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let name = params.map(|p| format!("{inner}({p})"));
            let state = Self::nested(name.as_deref().unwrap_or(inner), elements, depth + 1)?;
            return if base.ends_with("ForEach") {
                Ok(Self {
                    kind: Kind::ForEach(Box::new(state)),
                    prefix: Prefix::None,
                })
            } else {
                Ok(state)
            };
        }
        let inner_name = nested
            .zip(params)
            .map(|(f, params)| format!("{f}({params})"));
        let name = inner_name.as_deref().or(nested).unwrap_or(name);
        let mut nullable = false;
        for arg in &mut values {
            let ty = without_dictionary(std::mem::replace(arg, Layout::Nothing));
            *arg = match ty {
                Layout::Nullable(inner) => {
                    nullable = true;
                    match without_dictionary(*inner) {
                        Layout::Nothing | Layout::Nullable(_) => return Err(unsupported()),
                        ty => ty,
                    }
                }
                ty => ty,
            };
        }
        // The If adapter treats a NULL condition as false. A NULL argument
        // can still make the result nullable. Variadic If with a non-scalar
        // result depends on whether that result type can be nullable.
        if nullable
            && nested.is_some()
            && (base == "simpleLinearRegression"
                || matches!(base, "argMin" | "argMax")
                    && matches!(
                        values.first(),
                        Some(Layout::Tuple(_) | Layout::Array(_) | Layout::Map(..))
                    ))
        {
            return Err(unsupported());
        }
        let kind = Self::kind(name, values)?;
        let prefix = if (!nullable && !condition_nullable) || (base == "count" && nested.is_none())
        {
            // count(Nullable(T)) has a dedicated count adapter.
            Prefix::None
        } else if matches!(base, "count" | "uniq" | "uniqExact" | "uniqHLL12")
            // The variadic Null adapter always marks the weighted state
            // present, including empty groups. The If adapter omits the flag.
            || (nested.is_none() && matches!(base, "topKWeighted" | "approx_top_sum"))
            || base.starts_with("quantiles")
        {
            Prefix::AlwaysSet
        } else if !nullable
            || matches!(kind, Kind::TopK(_))
            || matches!(
                base,
                "histogram"
                    | "groupArray"
                    | "groupUniqArray"
                    | "groupArrayLast"
                    | "groupArraySample"
            )
        {
            Prefix::None
        } else {
            Prefix::Presence
        };
        Ok(Self { kind, prefix })
    }

    fn kind(name: &str, mut values: Vec<Layout>) -> Result<Kind, Error> {
        if name == "count" && values.len() <= 1 {
            return Ok(Kind::Count);
        }
        if let Some(state) = distribution::Distribution::parse(name, &values)? {
            return Ok(Kind::Distribution(state));
        }
        if let Some(state) = moments::Moments::parse(name, &values)? {
            return Ok(Kind::Moments(state));
        }
        match (name, values.as_slice()) {
            ("argMin" | "argMax", [arg, value])
                if arena::supported(arg) && arena::supported(value) =>
            {
                let value = values.pop().ok_or_else(unsupported)?;
                let arg = values.pop().ok_or_else(unsupported)?;
                let label = if name == "argMin" { "argMin" } else { "argMax" };
                return Ok(Kind::Arg(label, arg, value));
            }
            ("min" | "max" | "any" | "anyLast" | "anyHeavy", [ty]) if arena::supported(ty) => {
                let label = match name {
                    "min" => "min",
                    "max" => "max",
                    "any" => "any",
                    "anyHeavy" => "anyHeavy",
                    _ => "anyLast",
                };
                let value = values.pop().ok_or_else(unsupported)?;
                return Ok(Kind::Single(label, value));
            }
            ("avgWeighted", [Layout::Scalar(value), Layout::Scalar(weight)])
                if numeric_field(value) && numeric_field(weight) =>
            {
                // Both 64-bit promoted field widths tie, so MaxFieldType
                // selects the weight's type for the numerator too.
                let ty = match weight {
                    Type::UInt8 | Type::UInt16 | Type::UInt32 | Type::UInt64 => Type::UInt64,
                    Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64 => Type::Int64,
                    _ => Type::Float64,
                };
                return Ok(Kind::WeightedAverage(ty));
            }
            _ => (),
        }
        if let Some(state) = distinct::Distinct::parse(name, &values)? {
            return Ok(Kind::Distinct(state));
        }
        if let Some(state) = top_k::TopK::parse(name, &mut values)? {
            return Ok(Kind::TopK(state));
        }
        if let Some(sequence) = sequence::Sequence::parse(name, &mut values)? {
            return Ok(Kind::Sequence(sequence));
        }
        if values.len() != 1 {
            return Err(unsupported());
        }
        let Layout::Scalar(ty) = values.pop().ok_or_else(unsupported)? else {
            return Err(unsupported());
        };
        let kind = match name {
            "sum" => Kind::Sum(accumulator(&ty).ok_or_else(unsupported)?),
            "avg" => Kind::Average(accumulator(&ty).ok_or_else(unsupported)?),
            "sumWithOverflow" if accumulator(&ty).is_some() => Kind::Sum(ty),
            "sumKahan" if plain_number(&ty) => Kind::Kahan,
            "groupBitOr" | "groupBitAnd" | "groupBitXor"
                if numeric_field(&ty) && !matches!(ty, Type::Float32 | Type::Float64) =>
            {
                let key = match name {
                    "groupBitOr" => "bitOr",
                    "groupBitAnd" => "bitAnd",
                    _ => "bitXor",
                };
                Kind::Bitwise(key, ty)
            }
            _ => return Err(unsupported()),
        };
        Ok(kind)
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        remaining: &mut usize,
    ) -> Result<String, Error> {
        if !matches!(self.prefix, Prefix::None) && !flag(input).await? {
            if matches!(self.prefix, Prefix::AlwaysSet) {
                return Err(protocol("Missing default ClickHouse aggregate state"));
            }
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
            Kind::Bitwise(name, ty) => {
                out.push_str(&format!("{{\"{name}\":"));
                item(&mut out, input, ty, remaining).await?;
                out.push('}');
            }
            Kind::ForEach(nested) => {
                let count = input.read_u64_le().await?;
                if count > 1_000_000 || count > input.limit() {
                    return Err(protocol("Invalid ClickHouse ForEach state length"));
                }
                charge(remaining, count as usize)?;
                out.push_str(r#"{"forEach":["#);
                for i in 0..count {
                    if i > 0 {
                        out.push(',');
                    }
                    let state = Box::pin(nested.read(input, remaining)).await?;
                    out.push_str(&state);
                }
                out.push_str("]}");
            }
            Kind::Distribution(state) => state.read(input, &mut out, remaining).await?,
            Kind::Moments(state) => state.read(input, &mut out, remaining).await?,
            Kind::WeightedAverage(ty) => {
                out.push_str("{\"weightedSum\":");
                item(&mut out, input, ty, remaining).await?;
                out.push_str(",\"weight\":");
                if matches!(ty, Type::UInt64) {
                    out.push_str(&var(input).await?.to_string());
                } else {
                    item(&mut out, input, ty, remaining).await?;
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
                let present = single(&mut out, input, ty, remaining).await?;
                if *name == "anyHeavy" {
                    let count = input.read_u64_le().await?;
                    if !present && count != 0 {
                        return Err(protocol("Invalid ClickHouse anyHeavy counter"));
                    }
                    out.push_str(&format!(",\"counter\":{count}"));
                }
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
            Kind::TopK(state) => state.read(input, &mut out, remaining).await?,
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
