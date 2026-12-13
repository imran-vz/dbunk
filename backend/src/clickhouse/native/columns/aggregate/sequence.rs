//! Collection states expose the stored values and any sampling metadata.
//! Reservoir quantiles put their metadata before the samples, while sampled
//! arrays put it after them.
use super::*;

const MAX_ITEMS: u64 = 1_000_000;
const INVALID: &str = "Invalid or oversized ClickHouse aggregate collection";

enum Element {
    Scalar(Type),
    Framed { ty: Layout, packed_array: bool },
    Hash128,
    Centroid,
}

#[derive(PartialEq)]
enum Framing {
    Plain,
    Uniq,
    Last,
    Sample,
    Reservoir,
}

pub(super) struct Sequence {
    framing: Framing,
    label: &'static str,
    element: Element,
    limit: u64,
}

pub(super) fn function(name: &str) -> Result<(&str, Option<&str>), Error> {
    match name.split_once('(') {
        None => Ok((name, None)),
        Some((base, args)) => Ok((base, Some(args.strip_suffix(')').ok_or_else(unsupported)?))),
    }
}

fn numeric(ty: &Type) -> bool {
    plain_number(ty)
        || matches!(
            ty,
            Type::Int128
                | Type::UInt128
                | Type::Int256
                | Type::UInt256
                | Type::Date
                | Type::DateTime(_)
        )
}

pub(super) fn quantile_input(ty: &Type) -> bool {
    numeric(ty)
        || matches!(
            ty,
            Type::Decimal32(_)
                | Type::Decimal64(_)
                | Type::Decimal128(_)
                | Type::Decimal256(_)
                | Type::DateTime64(..)
        )
}

pub(super) fn valid_levels(name: &str, levels: Option<&str>) -> bool {
    let many = name.starts_with("quantiles");
    let Some(levels) = levels else {
        return !many;
    };
    let mut count = 0;
    for part in levels.split(',') {
        count += 1;
        if count > 256
            || (!many && count > 1)
            || !part
                .trim()
                .parse::<f64>()
                .is_ok_and(|v| (0.0..=1.0).contains(&v))
        {
            return false;
        }
    }
    true
}

impl Sequence {
    pub(super) fn parse(name: &str, args: &mut Vec<Layout>) -> Result<Option<Self>, Error> {
        let (name, params) = function(name)?;
        let mut limit = MAX_ITEMS;
        let framing = match name {
            "uniq" => Framing::Uniq,
            "groupArrayLast" => Framing::Last,
            "groupArraySample" => Framing::Sample,
            "quantile" | "quantiles" | "median" => Framing::Reservoir,
            _ => Framing::Plain,
        };
        let (label, element) = match name {
            "uniq" | "uniqExact" if params.is_none() && !args.is_empty() => {
                if args
                    .iter()
                    .any(|arg| matches!(arg, Layout::Nullable(_) | Layout::Nothing))
                {
                    return Err(unsupported());
                }
                if name == "uniq" {
                    limit = 65_536;
                    ("hashes", Element::Scalar(Type::UInt32))
                } else {
                    // UniqExactSet writes a single-level key sequence even
                    // after a parallel merge. Variadic, IPv6 and string inputs use
                    // SipHash128 keys. Never display them as original values.
                    let element = match args.as_slice() {
                        [Layout::Scalar(t)]
                            if numeric(t) || matches!(t, Type::Uuid | Type::Ipv4) =>
                        {
                            Element::Scalar(t.clone())
                        }
                        [Layout::Scalar(Type::String | Type::FixedString(_) | Type::Ipv6)
                        | Layout::Tuple(_)
                        | Layout::Array(_)
                        | Layout::Map(..)] => Element::Hash128,
                        [_, _, ..] => Element::Hash128,
                        _ => return Err(unsupported()),
                    };
                    let label = if matches!(element, Element::Hash128) {
                        "uniqExactHashes"
                    } else {
                        "uniqExact"
                    };
                    (label, element)
                }
            }
            "groupArray" | "groupUniqArray" | "groupArrayLast" | "groupArraySample"
                if args.len() == 1 =>
            {
                if let Some(n) = params {
                    let n = match n.split_once(',') {
                        None => n,
                        Some((n, seed))
                            if framing == Framing::Sample && seed.trim().parse::<u64>().is_ok() =>
                        {
                            n
                        }
                        _ => return Err(unsupported()),
                    };
                    let size = n
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n != 0)
                        .ok_or_else(unsupported)?;
                    limit = limit.min(size);
                } else if matches!(framing, Framing::Last | Framing::Sample) {
                    return Err(unsupported());
                }
                let label = match name {
                    "groupUniqArray" => "groupUniqArray",
                    "groupArrayLast" => "groupArrayLast",
                    "groupArraySample" => "groupArraySample",
                    _ => "groupArray",
                };
                let element = match args.pop().ok_or_else(unsupported)? {
                    Layout::Scalar(t) if numeric(&t) || matches!(t, Type::String | Type::Ipv4) => {
                        Element::Scalar(t)
                    }
                    nested @ (Layout::Array(_)
                    | Layout::Tuple(_)
                    | Layout::Map(..)
                    | Layout::Date32
                    | Layout::Scalar(
                        Type::Decimal32(_)
                        | Type::Decimal64(_)
                        | Type::Decimal128(_)
                        | Type::Decimal256(_)
                        | Type::DateTime64(..)
                        | Type::FixedString(_)
                        | Type::Ipv6
                        | Type::Uuid,
                    )) if arena::supported(&nested) => {
                        let packed_array =
                            if let ("groupUniqArray", Layout::Array(inner)) = (name, &nested) {
                                match inner.as_ref() {
                                    Layout::Scalar(t)
                                        if numeric(t) || matches!(t, Type::FixedString(_)) =>
                                    {
                                        true
                                    }
                                    Layout::Array(_)
                                    | Layout::Map(..)
                                    | Layout::Tuple(_)
                                    | Layout::Nullable(_)
                                    | Layout::Scalar(Type::String) => false,
                                    _ => return Err(unsupported()),
                                }
                            } else {
                                false
                            };
                        Element::Framed {
                            ty: nested,
                            packed_array,
                        }
                    }
                    _ => return Err(unsupported()),
                };
                (label, element)
            }
            "quantileTDigestWeighted" | "quantilesTDigestWeighted" | "medianTDigestWeighted"
                if valid_levels(name, params) =>
            {
                let [Layout::Scalar(value), Layout::Scalar(weight)] = args.as_slice() else {
                    return Err(unsupported());
                };
                if !numeric(value)
                    || !matches!(
                        weight,
                        Type::UInt8 | Type::UInt16 | Type::UInt32 | Type::UInt64
                    )
                {
                    return Err(unsupported());
                }
                // The weight is already folded into each centroid.
                limit = 65_536;
                ("centroids", Element::Centroid)
            }
            "quantile"
            | "quantiles"
            | "median"
            | "quantileExact"
            | "quantilesExact"
            | "medianExact"
            | "quantileExactLow"
            | "quantilesExactLow"
            | "quantileExactHigh"
            | "quantilesExactHigh"
            | "quantileExactInclusive"
            | "quantilesExactInclusive"
            | "quantileExactExclusive"
            | "quantilesExactExclusive"
            | "medianExactInclusive"
            | "medianExactExclusive"
            | "medianExactHigh"
            | "medianExactLow"
            | "quantileTDigest"
            | "quantilesTDigest"
            | "medianTDigest"
                if args.len() == 1 && valid_levels(name, params) =>
            {
                let [Layout::Scalar(t)] = args.as_slice() else {
                    return Err(unsupported());
                };
                if !quantile_input(t) {
                    return Err(unsupported());
                }
                if name.ends_with("TDigest") {
                    limit = 65_536;
                    ("centroids", Element::Centroid)
                } else {
                    ("samples", Element::Scalar(t.clone()))
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            framing,
            label,
            element,
            limit,
        }))
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        out: &mut String,
        remaining: &mut usize,
    ) -> Result<(), Error> {
        out.push('{');
        if self.framing == Framing::Uniq {
            let degree = input.read_u8().await?;
            if degree > 32 {
                return Err(protocol(INVALID));
            }
            out.push_str(&format!("\"skipDegree\":{degree},"));
        }
        let count = if self.framing == Framing::Reservoir {
            let capacity = input.read_u64_le().await?;
            let total = input.read_u64_le().await?;
            if capacity == 0 || capacity > self.limit {
                return Err(protocol(INVALID));
            }
            out.push_str(&format!("\"capacity\":{capacity},\"totalValues\":{total},"));
            rng(input, out, remaining).await?;
            out.push(',');
            capacity.min(total)
        } else {
            var(input).await?
        };
        if count > self.limit || count > input.limit() {
            return Err(protocol(INVALID));
        }
        charge(remaining, count as usize)?;
        out.push_str(&format!("\"{}\":[", self.label));
        for index in 0..count {
            if index > 0 {
                out.push(',');
            }
            match &self.element {
                Element::Scalar(t) => item(out, input, t, remaining).await?,
                Element::Framed { ty, packed_array } => {
                    arena::read(input, ty, out, remaining, *packed_array).await?
                }
                Element::Hash128 => {
                    let mut raw = [0_u8; 16];
                    input.read_exact(&mut raw).await?;
                    append(out, &Some(crate::bytes_to_hex(&raw)), true, remaining)?;
                }
                Element::Centroid => {
                    // QuantileTDigest stores a pair of Float32 values even
                    // for integer or higher precision source observations.
                    charge(remaining, 3)?;
                    out.push('[');
                    item(out, input, &Type::Float32, remaining).await?;
                    out.push(',');
                    let weight = input.read_f32_le().await?;
                    if !weight.is_finite() || weight <= 0.0 {
                        return Err(protocol(INVALID));
                    }
                    append(out, &Some(weight.to_string()), false, remaining)?;
                    out.push(']');
                }
            }
        }
        out.push(']');
        if matches!(self.framing, Framing::Last | Framing::Sample) {
            let total = input.read_u64_le().await?;
            if total < count {
                return Err(protocol(INVALID));
            }
            out.push_str(&format!(",\"totalValues\":{total}"));
            if self.framing == Framing::Sample {
                out.push(',');
                rng(input, out, remaining).await?;
            }
        }
        out.push('}');
        Ok(())
    }
}

async fn rng(input: &mut Reader<'_>, out: &mut String, remaining: &mut usize) -> Result<(), Error> {
    let size = var(input).await?;
    if !(1..=4096).contains(&size) {
        return Err(protocol(INVALID));
    }
    charge(remaining, 48)?;
    out.push_str("\"rngState\":");
    let state = render_string(bytes(input, size).await?, true)?;
    append(out, &Some(state), true, remaining)
}
