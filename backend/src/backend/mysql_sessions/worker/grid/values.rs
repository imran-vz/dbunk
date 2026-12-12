//! Input values are text from the MySQL text protocol. Reject ambiguous
//! display formats (notably BLOBs displayed as either text or hex) instead
//! of guessing the user's bytes.
use super::catalog::Column;
use chrono::{Datelike, NaiveDate, NaiveTime};
use std::fmt::Write;

const INVALID: &str = "Value is outside the column's type, precision or length";
const UNSUPPORTED: &str = "This MySQL type cannot be edited losslessly. Use the query editor";

fn text(value: &str) -> String {
    // Avoid interpreting a backslash in either sql_mode. Also keep all
    // non-ASCII value bytes out of the SQL parser's connection charset.
    if value
        .bytes()
        .all(|b| matches!(b, b' '..=b'~') && b != b'\\')
    {
        return format!("_utf8mb4'{}'", value.replace('\'', "''"));
    }
    let mut sql = String::from("CONVERT(X'");
    for byte in value.bytes() {
        write!(sql, "{byte:02X}").unwrap();
    }
    sql.push_str("' USING utf8mb4)");
    sql
}

fn integer(value: &str, width: usize, unsigned: bool) -> Result<String, &'static str> {
    if !(1..=64).contains(&width) {
        return Err(UNSUPPORTED);
    }
    let n = value.parse::<i128>().map_err(|_| INVALID)?;
    let span = 1_i128 << width;
    let range = if unsigned {
        0..span
    } else {
        -(span / 2)..span / 2
    };
    if !range.contains(&n) {
        return Err(INVALID);
    }
    Ok(n.to_string())
}

fn decimal(spec: &Column, value: &str) -> Result<String, &'static str> {
    let absolute = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = absolute.split_once('.').unwrap_or((absolute, ""));
    if !whole
        .bytes()
        .chain(fraction.bytes())
        .all(|b| b.is_ascii_digit())
        || whole.is_empty()
        || absolute.ends_with('.')
        || value.len() > 256
        || !(1..=65).contains(&spec.precision)
        || spec.scale > spec.precision
        || fraction.len() > spec.scale
    {
        return Err(INVALID);
    }
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    if whole.len() > spec.precision - spec.scale {
        return Err(INVALID);
    }
    let negative = value.starts_with('-') && (!whole.is_empty() || !fraction.is_empty());
    if negative && spec.unsigned {
        return Err(INVALID);
    }
    let sign = if negative { "-" } else { "" };
    let whole = if whole.is_empty() { "0" } else { whole };
    let point = if fraction.is_empty() { "" } else { "." };
    Ok(format!("{sign}{whole}{point}{fraction}"))
}

fn date(value: &str) -> Result<String, &'static str> {
    let parsed = value.parse::<NaiveDate>().map_err(|_| INVALID)?;
    if !(1000..=9999).contains(&parsed.year()) {
        return Err(INVALID);
    }
    Ok(parsed.to_string())
}

fn time(value: &str, scale: usize) -> Result<String, &'static str> {
    let (clock, fraction) = value.split_once('.').unwrap_or((value, ""));
    if scale > 6
        || fraction.len() > scale
        || !fraction.bytes().all(|c| c.is_ascii_digit())
        || clock.len() != 8
        || clock.ends_with(":60")
        || value.ends_with('.')
    {
        return Err(INVALID);
    }
    let clock = clock.parse::<NaiveTime>().map_err(|_| INVALID)?;
    let fraction = fraction.trim_end_matches('0');
    let point = if fraction.is_empty() { "" } else { "." };
    Ok(format!("{clock}{point}{fraction}"))
}

impl Column {
    pub(super) fn encode(&self, cell: Option<&str>) -> Result<String, &'static str> {
        let Some(value) = cell else {
            return if self.nullable && self.key.is_none() {
                Ok("NULL".into())
            } else {
                Err("This column requires a value")
            };
        };
        match self.ty.as_str() {
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => {
                if value.chars().count() as u64 > self.char_limit
                    || self.ty == "char" && value.ends_with(' ')
                {
                    return Err(INVALID);
                }
                match self.charset.as_str() {
                    "utf8mb4" => {}
                    "utf8mb3" | "utf8" if value.chars().all(|ch| ch.len_utf8() <= 3) => {}
                    _ if value.is_ascii() => {}
                    // The worker checks these against the actual server tables
                    // before returning the review and again before applying it.
                    name if crate::dispatch::transport::mysql_legacy_charset(name) => {}
                    _ => return Err("This MySQL column cannot safely store the supplied text"),
                }
                Ok(text(value))
            }
            "tinyint" => integer(value, 8, self.unsigned),
            "smallint" => integer(value, 16, self.unsigned),
            "mediumint" => integer(value, 24, self.unsigned),
            "int" => integer(value, 32, self.unsigned),
            "bigint" => integer(value, 64, self.unsigned),
            "bit" => integer(value, self.precision, true),
            "decimal" => decimal(self, value),
            "year" => {
                let year = value.parse::<u16>().map_err(|_| INVALID)?;
                if !(1901..=2155).contains(&year) {
                    return Err(INVALID);
                }
                Ok(year.to_string())
            }
            "date" => Ok(format!("'{}'", date(value)?)),
            "time" => Ok(format!("'{}'", time(value, self.temporal_scale)?)),
            "datetime" | "timestamp" => {
                if self.ty == "timestamp" && !self.fixed_timezone {
                    return Err("Set a fixed MySQL time zone for exact TIMESTAMP comparisons");
                }
                let (day, clock) = value.split_once([' ', 'T']).ok_or(INVALID)?;
                Ok(format!(
                    "'{} {}'",
                    date(day)?,
                    time(clock, self.temporal_scale)?
                ))
            }
            _ => Err(UNSUPPORTED),
        }
    }

    pub(super) fn guard(&self, name: &str, cell: Option<&str>) -> Result<String, &'static str> {
        let encoded = self.encode(cell)?;
        if cell.is_none() {
            return Ok(format!("{name} IS NULL"));
        }
        match self.ty.as_str() {
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => {
                // Collations may ignore case, accents or trailing spaces.
                let strict = format!(
                    "CAST(CONVERT({name} USING utf8mb4) AS BINARY) = CAST({encoded} AS BINARY)"
                );
                Ok(if self.key.is_some() {
                    format!("{name} = {encoded} AND {strict}")
                } else {
                    strict
                })
            }
            "bit" => Ok(format!("CAST({name} AS UNSIGNED) = {encoded}")),
            _ => Ok(format!("{name} = {encoded}")),
        }
    }
}
