//! Produce canonical literals from validated digits, never through JSON
//! floating point. Decimal scale is part of the CQL partition-key bytes.
use super::INVALID;

// Even an all-nines value must fit the decoder's 4,096 signed bytes.
const MAX_DIGITS: usize = 9863;

struct Decimal {
    negative: bool,
    digits: String,
    scale: i32,
}

impl Decimal {
    fn parse(text: &str) -> Result<Self, String> {
        let unsigned = text.strip_prefix('-').unwrap_or(text);
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((base, exp)) => (base, exp.parse::<i32>().map_err(|_| INVALID)?),
            None => (unsigned, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.is_empty()
            || mantissa.ends_with('.')
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(INVALID.into());
        }
        let scale = (fraction.len() as i32)
            .checked_sub(exponent)
            .ok_or(INVALID)?;
        if scale.unsigned_abs() > MAX_DIGITS as u32 {
            return Err(INVALID.into());
        }
        let digits = format!("{whole}{fraction}");
        let digits = digits.trim_start_matches('0');
        Ok(Self {
            negative: text.starts_with('-'),
            digits: if digits.is_empty() {
                "0".into()
            } else {
                digits.into()
            },
            scale,
        })
    }

    fn literal(self) -> String {
        let mut digits = self.digits;
        let sign = if self.negative && digits != "0" {
            "-"
        } else {
            ""
        };
        if !(0..=64).contains(&self.scale) {
            return format!("{sign}{digits}e{}", -self.scale);
        }
        if self.scale != 0 {
            let scale = self.scale as usize;
            let padding = (scale + 1).saturating_sub(digits.len());
            digits.insert_str(0, &"0".repeat(padding));
            digits.insert(digits.len() - scale, '.');
        }
        format!("{sign}{digits}")
    }

    fn normalized(&self) -> (bool, &str, i32) {
        let digits = self.digits.trim_end_matches('0');
        let scale = if digits.is_empty() {
            0
        } else {
            self.scale - (self.digits.len() - digits.len()) as i32
        };
        (self.negative, digits, scale)
    }
}

// Equality in Cassandra's decimal comparator ignores scale. This is a
// comparison key only, never a replacement for the submitted CQL literal.
pub(super) fn decimal_identity(value: &str) -> Result<String, String> {
    if value.len() > MAX_DIGITS {
        return Err(INVALID.into());
    }
    let number = Decimal::parse(value)?;
    let (negative, digits, scale) = number.normalized();
    if digits.is_empty() {
        return Ok("0".into());
    }
    let sign = if negative { "-" } else { "" };
    Ok(format!("{sign}{digits}e{}", -scale))
}

pub(in super::super) fn number(ty: &str, value: &str) -> Result<String, String> {
    if value.len() > MAX_DIGITS {
        return Err(INVALID.into());
    }
    if ty == "varint" {
        let digits = value.strip_prefix('-').unwrap_or(value);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(INVALID.into());
        }
        let digits = digits.trim_start_matches('0');
        return Ok(if digits.is_empty() {
            "0".into()
        } else if value.starts_with('-') {
            format!("-{digits}")
        } else {
            digits.into()
        });
    }
    if ty == "duration" {
        // Match the editor's exact months/days/nanoseconds representation.
        let text = value.strip_prefix('-').unwrap_or(value);
        let (months, text) = text.split_once("mo").ok_or(INVALID)?;
        let (days, text) = text.split_once('d').ok_or(INVALID)?;
        let nanos = text.strip_suffix("ns").ok_or(INVALID)?;
        let part = |digits: &str| {
            digits
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0 && n.to_string() == digits)
                .ok_or(INVALID)
        };
        let (months, days, nanos) = (part(months)?, part(days)?, part(nanos)?);
        if months > i64::from(i32::MAX) || days > i64::from(i32::MAX) {
            return Err(INVALID.into());
        }
        let sign = if value.starts_with('-') && (months != 0 || days != 0 || nanos != 0) {
            "-"
        } else {
            ""
        };
        return Ok(format!("{sign}{months}mo{days}d{nanos}ns"));
    }
    let number = Decimal::parse(value)?;
    let mut canonical = match ty {
        "decimal" => return Ok(number.literal()),
        "float" => value.parse::<f32>().map_err(|_| INVALID)?.to_string(),
        "double" => value.parse::<f64>().map_err(|_| INVALID)?.to_string(),
        _ => return Err(INVALID.into()),
    };
    // Accept the driver's shortest round-tripping decimal, including
    // negative zero. Refuse a write that would silently round pasted digits.
    if number.normalized() != Decimal::parse(&canonical)?.normalized() {
        return Err("The Cassandra floating-point value would lose precision".into());
    }
    if !canonical.contains(['.', 'e', 'E']) {
        canonical.push_str(".0");
    }
    Ok(canonical)
}
