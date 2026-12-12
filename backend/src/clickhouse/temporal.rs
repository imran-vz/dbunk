//! Shared validation for typed literals and reviewed grid values. ClickHouse
//! can normalize invalid dates and times or choose one side of a DST fold.
//! Require one representable value before constructing any write.
use chrono::TimeZone;
use klickhouse::Tz;

pub(crate) fn date(value: &str, wide: bool) -> bool {
    let (min, max) = if wide {
        ("1900-01-01", "2299-12-31")
    } else {
        ("1970-01-01", "2149-06-06")
    };
    value.len() == 10
        && (min..=max).contains(&value)
        && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .is_ok_and(|date| date.to_string() == value)
}

/// Canonical UTC text for toDateTime[64]. An explicit offset fixes the
/// instant. Wall-clock input requires a known zone and an unambiguous time.
pub(crate) fn utc(value: &str, scale: Option<usize>, zone: Option<Tz>) -> Option<String> {
    let decimal = scale.unwrap_or(0);
    if decimal > 9
        || value.len() > 64
        || value
            .split_once('.')
            .is_some_and(|(_, frac)| frac.bytes().take_while(u8::is_ascii_digit).count() > 9)
    {
        return None;
    }
    let dt = if let Ok(v) = chrono::DateTime::parse_from_rfc3339(value) {
        v.naive_utc()
    } else {
        let local = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f").ok()?;
        zone?.from_local_datetime(&local).single()?.naive_utc()
    }
    .and_utc();
    let nanos = dt.timestamp_subsec_nanos();
    if (scale.is_none() && u32::try_from(dt.timestamp()).is_err())
        || !(-2208988800..10413792000).contains(&dt.timestamp())
        || (decimal == 9 && dt.timestamp_nanos_opt().is_none())
        || nanos >= 1_000_000_000
        || !nanos.is_multiple_of(10u32.pow(9 - decimal as u32))
    {
        return None;
    }
    let mut text = dt.format("%Y-%m-%d %H:%M:%S").to_string();
    if decimal > 0 {
        text.push('.');
        text.push_str(&format!("{nanos:09}")[..decimal]);
    }
    Some(text)
}

/// The server text parser can subtract the fraction of a negative Unix
/// second. Use signed epoch ticks there to avoid reflecting the fraction.
pub(crate) fn datetime64_expr(utc: &str, scale: usize) -> Option<String> {
    if utc < "1970" {
        let dt = chrono::NaiveDateTime::parse_from_str(utc, "%Y-%m-%d %H:%M:%S%.f").ok()?;
        let ticks = dt.and_utc().timestamp_nanos_opt()?;
        Some(format!(
            "CAST(fromUnixTimestamp64Nano({ticks},'UTC') AS DateTime64({scale},'UTC'))"
        ))
    } else {
        Some(format!("toDateTime64('{utc}',{scale},'UTC')"))
    }
}

/// Time64 is a signed duration, not a 24-hour clock. HTTP serializes
/// overflowing values at the boundary, so those originals are ambiguous.
pub(crate) fn clock(value: &str, scale: usize, http_original: bool) -> bool {
    if scale > 9 || value.len() > 20 {
        return false;
    }
    let duration = value.strip_prefix('-').unwrap_or(value);
    let (hms, fraction) = duration.split_once('.').unwrap_or((duration, ""));
    if duration.ends_with('.')
        || fraction.len() > scale
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let mut parts = hms.split(':');
    let (Some(hours), Some(minutes), Some(seconds), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    (2..=3).contains(&hours.len())
        && minutes.len() == 2
        && seconds.len() == 2
        && [hours, minutes, seconds]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        && minutes < "60"
        && seconds < "60"
        && !(http_original && hms == "999:59:59")
}
