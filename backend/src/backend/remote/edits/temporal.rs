//! Match the scalar formats emitted by our TDS and CQL decoders. Validate
//! the actual fractional precision before letting a server round a literal.
use super::{literal, INVALID, STALE};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

fn check_input(value: &str) -> Result<(), String> {
    // Chrono accepts and truncates fractions longer than nine digits.
    if value.len() > 64
        || value.split_once('.').is_some_and(|(_, fraction)| {
            fraction.bytes().take_while(u8::is_ascii_digit).count() > 9
        })
    {
        return Err(INVALID.into());
    }
    Ok(())
}

fn exact_time(time: NaiveTime, scale: u8) -> Result<String, String> {
    let ns = time.nanosecond();
    if scale > 9 || ns >= 1_000_000_000 || !ns.is_multiple_of(10u32.pow(9 - u32::from(scale))) {
        return Err(INVALID.into());
    }
    let base = time.format("%H:%M:%S");
    if scale == 0 {
        return Ok(base.to_string());
    }
    Ok(format!(
        "{base}.{}",
        &format!("{ns:09}")[..usize::from(scale)]
    ))
}

pub(super) fn cql(ty: &str, value: &str) -> Result<String, String> {
    check_input(value)?;
    match ty {
        "date" => {
            // The decoder emits the exact unsigned day count for dates
            // outside the portable four-digit ISO year range.
            if let Ok(days) = value.parse::<u32>() {
                return Ok(days.to_string());
            }
            let date = value.parse::<NaiveDate>().map_err(|_| INVALID)?;
            // Numeric CQL dates use an unsigned day count centered at 2^31.
            let days = i64::from(date.to_epoch_days()) + (1_i64 << 31);
            Ok(days.to_string())
        }
        "time" => {
            let time = value
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .unwrap_or(value);
            let time = if let Ok(nanos) = time.parse::<u64>() {
                let seconds = u32::try_from(nanos / 1_000_000_000).map_err(|_| INVALID)?;
                NaiveTime::from_num_seconds_from_midnight_opt(
                    seconds,
                    (nanos % 1_000_000_000) as u32,
                )
                .ok_or(INVALID)?
            } else {
                time.parse::<NaiveTime>().map_err(|_| INVALID)?
            };
            Ok(literal(&exact_time(time, 9)?))
        }
        "timestamp" => {
            if let Ok(ms) = value.parse::<i64>() {
                return Ok(ms.to_string());
            }
            let date = DateTime::parse_from_rfc3339(value)
                .or_else(|_| DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%z"))
                .or_else(|_| DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z"))
                .map_err(|_| INVALID)?;
            let ns = date.timestamp_subsec_nanos();
            if ns >= 1_000_000_000 || !ns.is_multiple_of(1_000_000) {
                return Err(INVALID.into());
            }
            Ok(date.timestamp_millis().to_string())
        }
        _ => Err(STALE.into()),
    }
}

fn iso_date(date: NaiveDate) -> Result<String, String> {
    if !(1..=9999).contains(&date.year()) {
        return Err(INVALID.into());
    }
    Ok(date.format("%Y-%m-%d").to_string())
}

// TDS datetime uses ticks of 1/300 second. Our decoder emits the truncated
// nanosecond value. SQL Server accepts only the rounded millisecond form.
fn legacy_time(time: NaiveTime) -> Result<String, String> {
    let ns = u64::from(time.nanosecond());
    let tick = (ns * 300 + 500_000_000) / 1_000_000_000;
    let ms = (tick * 1000 + 150) / 300;
    if tick >= 300 || (ns != tick * 1_000_000_000 / 300 && ns != ms * 1_000_000) {
        return Err(INVALID.into());
    }
    Ok(format!("{}.{ms:03}", time.format("%H:%M:%S")))
}

pub(in crate::backend::remote) fn sql(ty: &str, value: &str, scale: u8) -> Result<String, String> {
    check_input(value)?;
    if scale > 7 {
        return Err(STALE.into());
    }
    match ty {
        "date" => {
            let date = value.parse::<NaiveDate>().map_err(|_| INVALID)?;
            Ok(format!(
                "CONVERT(date, '{}', 112)",
                iso_date(date)?.replace('-', "")
            ))
        }
        "time" => {
            let time = value.parse::<NaiveTime>().map_err(|_| INVALID)?;
            let time = exact_time(time, scale)?;
            Ok(format!("CAST('{time}' AS time({scale}))"))
        }
        "datetimeoffset" => {
            let date = DateTime::parse_from_rfc3339(value)
                .or_else(|_| DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f %:z"))
                .map_err(|_| INVALID)?;
            if date.offset().local_minus_utc().unsigned_abs() > 14 * 3600
                || !(1..=9999).contains(&date.naive_utc().year())
            {
                return Err(INVALID.into());
            }
            let day = iso_date(date.date_naive())?;
            let time = exact_time(date.time(), scale)?;
            let offset = date.format("%:z");
            Ok(format!(
                "CAST('{day}T{time}{offset}' AS datetimeoffset({scale}))"
            ))
        }
        "datetime" | "smalldatetime" | "datetime2" => {
            let date = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
                .or_else(|_| value.parse::<NaiveDateTime>())
                .map_err(|_| INVALID)?;
            let day = iso_date(date.date())?;
            let (time, target) = match ty {
                "datetime" if date.year() >= 1753 => (legacy_time(date.time())?, "datetime".into()),
                "smalldatetime"
                    if ("1900-01-01"..="2079-06-06").contains(&day.as_str())
                        && date.second() == 0 =>
                {
                    (exact_time(date.time(), 0)?, "smalldatetime".into())
                }
                "datetime2" => (
                    exact_time(date.time(), scale)?,
                    format!("datetime2({scale})"),
                ),
                _ => return Err(INVALID.into()),
            };
            Ok(format!("CONVERT({target}, '{day}T{time}', 126)"))
        }
        _ => Err(STALE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporal_guards_preserve_offsets_and_reject_rounding() {
        let date = sql("datetimeoffset", "2024-06-01 03:15:10.125 +05:30", 3).unwrap();
        assert_eq!(
            date,
            "CAST('2024-06-01T03:15:10.125+05:30' AS datetimeoffset(3))"
        );
        assert!(sql("datetime2", "2024-06-01 03:15:10.1234", 3).is_err());
        assert!(sql("smalldatetime", "2024-06-01 03:15:01", 0).is_err());
        assert_eq!(
            sql("datetime", "2024-06-01 03:15:10.006666666", 3).unwrap(),
            sql("datetime", "2024-06-01 03:15:10.007", 3).unwrap()
        );
        assert!(sql("datetime", "2024-06-01 03:15:10.006", 3).is_err());
        assert_eq!(
            cql("time", "'06:05:04.000000123'").unwrap(),
            "'06:05:04.000000123'"
        );
        assert_eq!(cql("date", "1970-01-01").unwrap(), "2147483648");
        assert!(cql("timestamp", "1970-01-01T00:00:00.0000000001Z").is_err());
    }
}
