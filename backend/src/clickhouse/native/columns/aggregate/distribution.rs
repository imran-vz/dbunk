//! Keep the server's stored observations, counts and bin boundaries. These
//! are intermediate aggregate states, not recalculated percentile results.
use super::*;

const INVALID: &str = "Invalid or oversized ClickHouse distribution state";

pub(super) enum Distribution {
    Timing,
    Weighted(Type),
    Histogram(u64),
}

impl Distribution {
    pub(super) fn parse(name: &str, args: &[Layout]) -> Result<Option<Self>, Error> {
        let (name, params) = sequence::function(name)?;
        if name == "histogram" {
            let bins = params
                .and_then(|n| n.trim().parse::<u64>().ok())
                .filter(|n| (1..=250).contains(n))
                .ok_or_else(unsupported)?;
            if !matches!(args, [Layout::Scalar(t)] if numeric_field(t)) {
                return Err(unsupported());
            }
            return Ok(Some(Self::Histogram(bins)));
        }
        let Some(family) = name
            .strip_prefix("quantiles")
            .or_else(|| name.strip_prefix("quantile"))
            .or_else(|| name.strip_prefix("median"))
        else {
            return Ok(None);
        };
        let weighted = match family {
            "Timing" | "BFloat16" => false,
            "TimingWeighted"
            | "BFloat16Weighted"
            | "ExactWeighted"
            | "ExactWeightedInterpolated"
            | "InterpolatedWeighted" => true,
            _ => return Ok(None),
        };
        let value = match args {
            [Layout::Scalar(value)] if !weighted => value,
            [Layout::Scalar(value), Layout::Scalar(Type::UInt8 | Type::UInt16 | Type::UInt32 | Type::UInt64)]
                if weighted =>
            {
                value
            }
            _ => return Err(unsupported()),
        };
        if !sequence::quantile_input(value) || !sequence::valid_levels(name, params) {
            return Err(unsupported());
        }
        Ok(Some(match family {
            "Timing" | "TimingWeighted" => Self::Timing,
            "BFloat16" | "BFloat16Weighted" => Self::Weighted(Type::BFloat16),
            _ => Self::Weighted(value.clone()),
        }))
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        out: &mut String,
        remaining: &mut usize,
    ) -> Result<(), Error> {
        let (limit, key, weight) = match self {
            Self::Timing => return timing(input, out, remaining).await,
            Self::Weighted(key) => {
                // QuantileExactWeighted and BFloat16Histogram use a hash
                // map. Weights are UInt64 regardless of input width.
                out.push_str(r#"{"weightedSamples":["#);
                let max = if matches!(key, Type::BFloat16) {
                    65_536
                } else {
                    1_000_000
                };
                (max, key, Type::UInt64)
            }
            Self::Histogram(bins) => {
                out.push_str(r#"{"lower":"#);
                item(out, input, &Type::Float64, remaining).await?;
                out.push_str(r#","upper":"#);
                item(out, input, &Type::Float64, remaining).await?;
                out.push_str(r#","points":["#);
                // Before compression a histogram can hold twice its target
                // number of bins. Each point stores a mean and a weight.
                (bins * 2, &Type::Float64, Type::Float64)
            }
        };
        let count = var(input).await?;
        if count > limit || count > input.limit() / 9 {
            return Err(protocol(INVALID));
        }
        charge(remaining, 4 * count as usize)?;
        for index in 0..count {
            if index > 0 {
                out.push(',');
            }
            out.push('[');
            item(out, input, key, remaining).await?;
            out.push(',');
            item(out, input, &weight, remaining).await?;
            out.push(']');
        }
        out.push_str("]}");
        Ok(())
    }
}

// QuantileTiming.h uses one bin per millisecond up to 1024 and 16 ms bins
// thereafter. Only the total count includes observations at or above 30 s.
const EXACT: u16 = 1024;
const STEP: u16 = 16;
const END: u16 = 30_000;
const BINS: u16 = EXACT + (END - EXACT) / STEP;

async fn timing(
    input: &mut Reader<'_>,
    out: &mut String,
    remaining: &mut usize,
) -> Result<(), Error> {
    let kind = input.read_u8().await?;
    let (size, limit) = match kind {
        1 => (u64::from(input.read_u16_le().await?), 31),
        2 => (input.read_u64_le().await?, 10_000),
        3 => return timing_buckets(input, out, remaining).await,
        _ => return Err(protocol(INVALID)),
    };
    if size > limit || size > input.limit() / 2 {
        return Err(protocol(INVALID));
    }
    out.push_str(r#"{"samples":["#);
    charge(remaining, size as usize)?;
    for index in 0..size {
        let ms = input.read_u16_le().await?;
        if ms > END {
            return Err(protocol(INVALID));
        }
        if index > 0 {
            out.push(',');
        }
        append(out, &Some(ms.to_string()), false, remaining)?;
    }
    out.push_str("]}");
    Ok(())
}

async fn timing_buckets(
    input: &mut Reader<'_>,
    out: &mut String,
    remaining: &mut usize,
) -> Result<(), Error> {
    let count = input.read_u64_le().await?;
    let dense = count.checked_mul(2).ok_or_else(|| protocol(INVALID))? > u64::from(BINS);
    out.push_str(&format!("{{\"count\":{count},\"buckets\":["));
    let mut overflow = count;
    let mut next = 0;
    loop {
        let bin = if dense {
            if next == BINS {
                break;
            }
            next
        } else {
            let bin = input.read_u16_le().await?;
            if bin == END {
                break;
            }
            if bin < next || bin >= BINS {
                return Err(protocol(INVALID));
            }
            bin
        };
        next = bin + 1;
        let weight = input.read_u64_le().await?;
        if weight == 0 {
            if !dense {
                return Err(protocol(INVALID));
            }
            continue;
        }
        let lower = if bin < EXACT {
            bin
        } else {
            EXACT + (bin - EXACT) * STEP
        };
        let entry = format!("[{lower},{weight}]");
        charge(remaining, entry.len() + 1)?;
        if overflow != count {
            out.push(',');
        }
        overflow = overflow
            .checked_sub(weight)
            .ok_or_else(|| protocol(INVALID))?;
        out.push_str(&entry);
    }
    charge(remaining, 20)?;
    out.push_str(&format!("],\"overflow\":{overflow}}}"));
    Ok(())
}
