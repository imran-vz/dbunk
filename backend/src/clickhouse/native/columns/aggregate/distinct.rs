//! ClickHouse starts uniqHLL12 and uniqCombined in a small set. Only the
//! latter has an intermediate hash table. Once dense, both serialize a
//! HyperLogLogCounter including two redundant checks on its packed ranks.
use super::*;

const BAD: &str = "Invalid ClickHouse distinct-count state";

pub(super) enum Distinct {
    Hll12 { key: Type, hashed: bool },
    Combined { precision: usize, wide: bool },
}

impl Distinct {
    pub(super) fn parse(name: &str, args: &[Layout]) -> Result<Option<Self>, Error> {
        let (name, params) = sequence::function(name)?;
        if !matches!(name, "uniqHLL12" | "uniqCombined" | "uniqCombined64") {
            return Ok(None);
        }
        if args.is_empty()
            || args
                .iter()
                .any(|arg| matches!(arg, Layout::Nullable(_) | Layout::Nothing))
        {
            return Err(unsupported());
        }
        if name == "uniqHLL12" {
            if params.is_some() {
                return Err(unsupported());
            }
            // Small sets preserve the native key. Strings, UUIDs and
            // variadic input are reduced to UInt64 before insertion.
            let (key, hashed) = match args {
                [Layout::Scalar(t)]
                    if plain_number(t)
                        || matches!(t, Type::Date | Type::DateTime(_) | Type::Ipv4) =>
                {
                    (t.clone(), false)
                }
                [Layout::Date32] => (Type::Int32, false),
                [Layout::Scalar(Type::String | Type::FixedString(_) | Type::Uuid | Type::Ipv6)
                | Layout::Tuple(_)
                | Layout::Map(..)
                | Layout::Array(_)]
                | [_, _, ..] => (Type::UInt64, true),
                _ => return Err(unsupported()),
            };
            return Ok(Some(Self::Hll12 { key, hashed }));
        }
        let precision = params
            .unwrap_or("17")
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|p| (12..=20).contains(p))
            .ok_or_else(unsupported)?;
        // Even in the 32-bit variant a single string or IPv6 uses CityHash64.
        let wide = name == "uniqCombined64"
            || matches!(
                args,
                [Layout::Scalar(
                    Type::String | Type::FixedString(_) | Type::Ipv6
                )]
            );
        Ok(Some(Self::Combined { precision, wide }))
    }

    pub(super) async fn read(
        &self,
        input: &mut Reader<'_>,
        out: &mut String,
        remaining: &mut usize,
    ) -> Result<(), Error> {
        let tag = input.read_u8().await?;
        let (key, hashed, limit) = match self {
            Self::Hll12 { key, hashed } => match tag {
                0 => (key, *hashed, 16),
                1 => return dense(input, out, remaining, 12, false).await,
                _ => return Err(protocol(BAD)),
            },
            Self::Combined { precision, wide } => {
                let limit = match tag {
                    1 => 16,
                    2 => 1_u64 << (*precision - if *wide { 5 } else { 4 }),
                    3 => return dense(input, out, remaining, *precision, *wide).await,
                    _ => return Err(protocol(BAD)),
                };
                let key = if *wide { &Type::UInt64 } else { &Type::UInt32 };
                (key, true, limit)
            }
        };
        let count = var(input).await?;
        if count > limit || count > input.limit() {
            return Err(protocol(BAD));
        }
        charge(remaining, count as usize)?;
        out.push_str(if hashed {
            "{\"hashes\":["
        } else {
            "{\"keys\":["
        });
        for index in 0..count {
            if index > 0 {
                out.push(',');
            }
            item(out, input, key, remaining).await?;
        }
        out.push_str("]}");
        Ok(())
    }
}

async fn dense(
    input: &mut Reader<'_>,
    out: &mut String,
    remaining: &mut usize,
    precision: usize,
    wide: bool,
) -> Result<(), Error> {
    let buckets = 1usize << precision;
    let (width, hash_bits) = if wide { (6, 64) } else { (5, 32) };
    let max_rank = hash_bits - precision + 1;
    // Each decoded rank needs at most two digits and a separator. The
    // precision cap bounds the temporary packed buffer to 768 KiB.
    charge(remaining, buckets * 3)?;
    let packed = bytes(input, (buckets * width / 8) as u64).await?;
    let mut counts = [0_u32; 64];
    out.push_str(&format!("{{\"precision\":{precision},\"ranks\":["));
    for index in 0..buckets {
        let bit = index * width;
        let byte = bit / 8;
        let word = u16::from_le_bytes([packed[byte], packed.get(byte + 1).copied().unwrap_or(0)]);
        let rank = ((word >> (bit % 8)) & ((1 << width) - 1)) as u8;
        if usize::from(rank) > max_rank {
            return Err(protocol(BAD));
        }
        counts[usize::from(rank)] += 1;
        if index > 0 {
            out.push(',');
        }
        if rank >= 10 {
            out.push(char::from(b'0' + rank / 10));
        }
        out.push(char::from(b'0' + rank % 10));
    }
    // DenominatorMode::StableIfBig stores one UInt32 per possible rank,
    // followed by a zero counter sized to hold 2^precision.
    for count in &counts[..=max_rank] {
        if input.read_u32_le().await? != *count {
            return Err(protocol(BAD));
        }
    }
    let zeros = if precision < 16 {
        u32::from(input.read_u16_le().await?)
    } else {
        input.read_u32_le().await?
    };
    if zeros != counts[0] {
        return Err(protocol(BAD));
    }
    out.push_str("]}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clickhouse::native::reader;

    #[tokio::test]
    async fn dense_ranks_cross_byte_boundaries_and_match_both_trailing_counters() {
        for (precision, width, rank_count) in [(12, 5, 22), (16, 6, 50)] {
            let buckets = 1_usize << precision;
            let packed = buckets * width / 8;
            let mut wire = vec![0_u8; packed];
            // The second rank straddles the first two bytes.
            let pair = 1_u16 | (17_u16 << width);
            wire[..2].copy_from_slice(&pair.to_le_bytes());
            let zeros = buckets as u32 - 2;
            for rank in 0..rank_count {
                let count = match rank {
                    0 => zeros,
                    1 | 17 => 1,
                    _ => 0,
                };
                wire.extend(count.to_le_bytes());
            }
            if precision == 12 {
                wire.extend((zeros as u16).to_le_bytes());
            } else {
                wire.extend(zeros.to_le_bytes());
            }
            let mut budget = 3 * buckets;
            let mut result = String::new();
            let mut raw = wire.as_slice();
            dense(
                &mut reader(&mut raw, wire.len() as u64),
                &mut result,
                &mut budget,
                precision,
                width == 6,
            )
            .await
            .unwrap();
            assert!(raw.is_empty());
            let state: serde_json::Value = serde_json::from_str(&result).unwrap();
            let ranks = state["ranks"].as_array().unwrap();
            assert_eq!(ranks.len(), buckets);
            assert_eq!(ranks[0], 1);
            assert_eq!(ranks[1], 17);
            for index in [0, packed, wire.len() - 1] {
                wire[index] ^= 1;
                let mut budget = 3 * buckets;
                let mut raw = wire.as_slice();
                assert!(dense(
                    &mut reader(&mut raw, wire.len() as u64),
                    &mut String::new(),
                    &mut budget,
                    precision,
                    width == 6
                )
                .await
                .is_err());
                wire[index] ^= 1;
            }
        }
    }
}
