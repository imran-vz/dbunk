//! A bare fractional SQL expression would be Float64 before the final
//! assignment. Parse its decimal digits and use the string overload of
//! toDecimal* instead, accounting for the widest whole and fraction at
//! each position across rows, tuples and arrays.
use super::UNSUPPORTED;
use num_bigint::BigUint;
use std::fmt::Write;

const PRECISION: &str = "ClickHouse native INSERT needs a common exact type within Int256, UInt256 or Decimal(76). Use HTTP for other numeric literals";

#[derive(Default)]
pub(super) struct Width {
    whole: usize,
    scale: usize,
    negative: bool,
    unsigned: bool,
}

impl Width {
    pub(super) fn include(&mut self, text: &str, negative: bool) -> Result<String, &'static str> {
        let expanded;
        let text = if let Some((base, exponent)) = text.split_once(['e', 'E']) {
            // Move the decimal point in text. Parsing an intermediate f64
            // would lose significant digits before toDecimal sees them.
            let exponent = exponent.parse::<i32>().map_err(|_| PRECISION)?;
            if !(-76..=77).contains(&exponent) || base.len() > 79 {
                return Err(PRECISION);
            }
            let (whole, fraction) = base.split_once('.').unwrap_or((base, ""));
            let point = whole.len() as i32 + exponent;
            let mut digits = format!("{whole}{fraction}");
            expanded = if point <= 0 {
                format!("0.{}{digits}", "0".repeat((-point) as usize))
            } else if point as usize >= digits.len() {
                format!("{digits}{}", "0".repeat(point as usize - digits.len()))
            } else {
                digits.insert(point as usize, '.');
                digits
            };
            expanded.as_str()
        } else {
            text
        };
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        if fraction.is_empty() && whole.is_empty()
            || text.ends_with('.')
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(UNSUPPORTED);
        }
        let whole = whole.trim_start_matches('0');
        self.whole = self.whole.max(whole.len());
        self.scale = self.scale.max(fraction.len());
        if self.whole > 78 || (self.scale > 0 && self.whole + self.scale > 76) {
            return Err(PRECISION);
        }
        // Decimal has a 76-digit cap, but Int256 and UInt256 reach 77
        // and 78 digits. Check the actual limits before ClickHouse casts,
        // since integer conversion can silently wrap out-of-range inputs.
        self.negative |= negative && !whole.is_empty();
        if whole.len() > 76 {
            let magnitude = whole.parse::<BigUint>().map_err(|_| PRECISION)?;
            let signed_boundary = BigUint::from(1u8) << 255usize;
            if negative && magnitude > signed_boundary || magnitude.bits() > 256 {
                return Err(PRECISION);
            }
            self.unsigned |= !negative && magnitude >= signed_boundary;
        }
        if self.negative && self.unsigned {
            return Err(PRECISION);
        }
        let sign = if negative && (!whole.is_empty() || !fraction.is_empty()) {
            "-"
        } else {
            ""
        };
        let whole = if whole.is_empty() { "0" } else { whole };
        let dot = if fraction.is_empty() { "" } else { "." };
        Ok(format!("{sign}{whole}{dot}{fraction}"))
    }

    pub(super) fn render(&self, text: &str, out: &mut String) {
        if self.scale > 0 {
            let bits = match self.whole + self.scale {
                0..=9 => 32,
                10..=18 => 64,
                19..=38 => 128,
                _ => 256,
            };
            write!(out, "toDecimal{bits}('{text}',{})", self.scale).unwrap();
        } else if self.unsigned {
            write!(out, "toUInt256('{text}')").unwrap();
        } else if self.whole >= 10 {
            // A UInt64 mixed with a negative literal has no lossless
            // 64-bit common type. Use a signed type large enough for all rows.
            let bits = match self.whole {
                0..=18 => 64,
                19..=38 => 128,
                _ => 256,
            };
            write!(out, "toInt{bits}('{text}')").unwrap();
        } else {
            out.push_str(text);
        }
    }
}
