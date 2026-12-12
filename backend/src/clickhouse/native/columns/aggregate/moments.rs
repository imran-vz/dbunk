//! ClickHouse serializes ordinary statistics as raw power sums, stable
//! statistics as centered moments, and regression with a fixed-width count.
//! Keeping these components avoids inventing a finalized statistic for an
//! empty, single-row or non-finite sample.
use super::*;

enum Count {
    Float32,
    Float64,
    VarUInt,
    UInt64,
}

pub(super) struct Moments {
    count: Count,
    fields: &'static [&'static str],
}

impl Moments {
    pub(super) fn parse(name: &str, args: &[Layout]) -> Result<Option<Self>, Error> {
        use Count::*;
        let raw = || {
            if args
                .iter()
                .all(|arg| matches!(arg, Layout::Scalar(Type::Float32)))
            {
                Float32
            } else {
                Float64
            }
        };
        let (arity, count, fields): (_, _, &'static [&'static str]) = match name {
            "varSamp" | "varPop" | "stddevSamp" | "stddevPop" => (1, raw(), &["sum", "sumSquares"]),
            "skewSamp" | "skewPop" => (1, raw(), &["sum", "sumSquares", "sumCubes"]),
            "kurtSamp" | "kurtPop" => (1, raw(), &["sum", "sumSquares", "sumCubes", "sumFourth"]),
            "covarSamp" | "covarPop" => (2, raw(), &["sumX", "sumY", "sumXY"]),
            "corr" => (2, raw(), &["sumX", "sumY", "sumXY", "sumXX", "sumYY"]),
            "varSampStable" | "varPopStable" | "stddevSampStable" | "stddevPopStable" => {
                (1, VarUInt, &["mean", "m2"])
            }
            "covarSampStable" | "covarPopStable" => (2, VarUInt, &["meanX", "meanY", "coMoment"]),
            "corrStable" => (2, VarUInt, &["meanX", "meanY", "coMoment", "m2X", "m2Y"]),
            "simpleLinearRegression" => (2, UInt64, &["sumX", "sumY", "sumXX", "sumXY"]),
            _ => return Ok(None),
        };
        if args.len() != arity
            || !args.iter().all(|arg| match arg {
                Layout::Scalar(ty) if plain_number(ty) => true,
                Layout::Scalar(ty) if arity == 1 && matches!(count, Float64) => {
                    accumulator(ty).is_some()
                }
                _ => false,
            })
        {
            return Err(unsupported());
        }
        Ok(Some(Self { count, fields }))
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        out: &mut String,
        remaining: &mut usize,
    ) -> Result<(), Error> {
        let count = match self.count {
            Count::VarUInt => var(input).await?.to_string(),
            Count::UInt64 => input.read_u64_le().await?.to_string(),
            Count::Float32 | Count::Float64 => {
                let n = if matches!(self.count, Count::Float32) {
                    f64::from(input.read_f32_le().await?)
                } else {
                    input.read_f64_le().await?
                };
                if !n.is_finite() || n < 0. || n.fract() != 0. {
                    return Err(protocol("Invalid ClickHouse aggregate sample count"));
                }
                n.to_string()
            }
        };
        charge(remaining, count.len())?;
        out.push_str("{\"count\":");
        out.push_str(&count);
        let ty = if matches!(self.count, Count::Float32) {
            Type::Float32
        } else {
            Type::Float64
        };
        for key in self.fields {
            out.push_str(",\"");
            out.push_str(key);
            out.push_str("\":");
            item(out, input, &ty, remaining).await?;
        }
        out.push('}');
        Ok(())
    }
}
