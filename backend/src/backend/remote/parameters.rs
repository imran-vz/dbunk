//! Bound values are ephemeral and never interpolated into statement text.
//! A review digest includes the complete ordered list and its NULL markers.
use super::{statement::single_editor_statement, Review};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EncryptedParameter {
    pub sql_type: String,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub value: Option<String>,
}

pub fn validate(sql: &str, params: &[EncryptedParameter]) -> Result<(), String> {
    if params.is_empty() || params.len() > 256 || !single_editor_statement(sql, "SQL Server") {
        return Err("Use one SQL statement with 1 to 256 encrypted parameters".into());
    }
    use sqlparser::{
        dialect::MsSqlDialect,
        tokenizer::{Token, Tokenizer},
    };
    let tokens = Tokenizer::new(&MsSqlDialect {}, sql)
        .tokenize()
        .map_err(|_| "Check the SQL Server parameter markers")?;
    let mut count = 0;
    for token in tokens {
        if let Token::Placeholder(marker) = token {
            if marker != "?" {
                return Err("Use ? markers for encrypted parameters".into());
            }
            count += 1;
        }
    }
    if count != params.len() {
        return Err("Provide one encrypted parameter for each ? marker".into());
    }
    let mut remaining = 1024 * 1024;
    for (index, param) in params.iter().enumerate() {
        let value = param.value.as_deref();
        let ty = param.sql_type.as_str();
        remaining = usize::checked_sub(remaining, ty.len() + value.map_or(0, str::len))
            .ok_or("Encrypted parameters exceed 1 MiB")?;
        let valid = match (ty, value) {
            ("tinyint", Some(v)) => v.parse::<u8>().is_ok(),
            ("smallint", Some(v)) => v.parse::<i16>().is_ok(),
            ("real", Some(v)) => v.parse::<f32>().is_ok_and(f32::is_finite),
            ("float", Some(v)) => v.parse::<f64>().is_ok_and(f64::is_finite),
            ("date", Some(v)) => date(v),
            ("money" | "smallmoney", Some(v)) if v.len() <= 128 => money(ty, v),
            ("datetime" | "smalldatetime", Some(v)) => {
                v.is_ascii()
                    && v.as_bytes().get(10) == Some(&b'T')
                    && super::edits::temporal::sql(ty, v, 3).is_ok()
            }
            ("int", Some(v)) => v.parse::<i32>().is_ok(),
            ("bigint", Some(v)) => v.parse::<i64>().is_ok(),
            ("bit", Some("true" | "false" | "1" | "0")) => true,
            ("nvarchar" | "varchar" | "uniqueidentifier" | "varbinary", None) => true,
            ("nvarchar", Some(_)) => true,
            ("varchar", Some(v)) => v.is_ascii(),
            ("uniqueidentifier", Some(v)) => v.len() == 36 && uuid::Uuid::parse_str(v).is_ok(),
            ("varbinary", Some(v)) => v
                .strip_prefix("0x")
                .is_some_and(|h| h.len() % 2 == 0 && h.bytes().all(|c| c.is_ascii_hexdigit())),
            (ty, Some(v)) if ty.len() <= 32 && v.len() <= 128 => typed(ty, v),
            _ => false,
        };
        if !valid {
            let hint = if value.is_none() {
                "Use NULL only for text, uniqueidentifier or varbinary"
            } else if ty.starts_with("decimal") || ty.starts_with("numeric") {
                "Check decimal(p,s), scale and the 119-bit limit on the scaled value"
            } else if ty.starts_with("time(") {
                "Use time(0) to time(7) with at most millisecond precision"
            } else if ty.starts_with("date") || ty == "smalldatetime" {
                "Check the ISO date, T separator, offset and column precision"
            } else {
                "Check the type and value"
            };
            return Err(format!(
                "Encrypted parameter {} is invalid. {hint}.",
                index + 1
            ));
        }
    }
    Ok(())
}

fn money(ty: &str, value: &str) -> bool {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty()
        || unsigned.ends_with('.')
        || fraction.len() > 4
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let sign = if value.starts_with('-') { "-" } else { "" };
    let scaled = format!("{sign}{whole}{fraction:0<4}");
    if ty == "money" {
        scaled.parse::<i64>().is_ok()
    } else {
        scaled.parse::<i32>().is_ok()
    }
}

fn date(v: &str) -> bool {
    v.len() == 10
        && v.as_bytes()[4] == b'-'
        && v.as_bytes()[7] == b'-'
        && !v.starts_with("0000")
        && v.parse::<chrono::NaiveDate>().is_ok()
}

fn typed(ty: &str, v: &str) -> bool {
    let Some((name, args)) = ty.strip_suffix(')').and_then(|t| t.split_once('(')) else {
        return false;
    };
    if args.is_empty() || !args.bytes().all(|b| b.is_ascii_digit() || b == b',') {
        return false;
    }
    match name {
        "decimal" | "numeric" => {
            let Some((p, s)) = args.split_once(',') else {
                return false;
            };
            let (Ok(p), Ok(s)) = (p.parse::<usize>(), s.parse::<usize>()) else {
                return false;
            };
            let magnitude = v.strip_prefix('-').unwrap_or(v);
            let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
            (1..=38).contains(&p)
                && s <= p
                && !whole.is_empty()
                && !magnitude.ends_with('.')
                && whole
                    .bytes()
                    .chain(fraction.bytes())
                    .all(|b| b.is_ascii_digit())
                && whole.trim_start_matches('0').len() <= p - s
                && fraction.len() <= s
                // JDBC 13.6.3 reserves 16 bytes for sign plus BigInteger's
                // signed representation of the absolute unscaled value.
                && format!("{whole}{fraction:0<s$}").parse::<u128>().is_ok_and(|n|n < (1_u128 << 119))
        }
        "time" => {
            let Ok(scale @ 0..=7) = args.parse::<u8>() else {
                return false;
            };
            v.len() >= 8
                && v.is_ascii()
                && v.as_bytes()[2] == b':'
                && v.as_bytes()[5] == b':'
                && !v.ends_with('.')
                && v.split_once('.')
                    .is_none_or(|(_, fraction)| fraction.len() <= usize::from(scale))
                && super::edits::temporal::sql(name, v, scale.min(3)).is_ok()
        }
        "datetime2" | "datetimeoffset" => {
            use chrono::{Datelike, Timelike};
            let Ok(scale @ 0..=7) = args.parse::<usize>() else {
                return false;
            };
            if v.len() < 19 || !v.is_ascii() || !date(&v[..10]) || &v[10..11] != "T" {
                return false;
            }
            let fraction = v[19..]
                .strip_prefix('.')
                .map_or(0, |s| s.bytes().take_while(u8::is_ascii_digit).count());
            if fraction > scale || (fraction == 0 && v.as_bytes().get(19) == Some(&b'.')) {
                return false;
            }
            if name == "datetime2" {
                v.len() == 19 + fraction + usize::from(fraction > 0)
                    && v.parse::<chrono::NaiveDateTime>()
                        .is_ok_and(|dt| dt.nanosecond() < 1_000_000_000)
            } else {
                chrono::DateTime::parse_from_rfc3339(v).is_ok_and(|dt| {
                    dt.nanosecond() < 1_000_000_000
                        && dt.offset().local_minus_utc().abs() <= 14 * 3600
                        && (1..=9999).contains(&dt.naive_utc().year())
                })
            }
        }
        _ => false,
    }
}

impl Review {
    pub(super) fn bound(generation: uuid::Uuid, sql: &str, params: &[EncryptedParameter]) -> Self {
        if params.is_empty() {
            return Self::new(generation, sql);
        }
        let mut hash = Sha256::new();
        hash.update(b"\xffdbunk-encrypted-bind-v1");
        let mut field = |value: &str| {
            hash.update(value.len().to_be_bytes());
            hash.update(value.as_bytes());
        };
        field(sql);
        for param in params {
            field(&param.sql_type);
            if let Some(value) = &param.value {
                field("value");
                field(value);
            } else {
                field("null");
            }
        }
        Self {
            generation,
            digest: hash.finalize().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_types_must_fit_before_the_driver_can_round_or_truncate() {
        for (ty, valid, invalid) in [
            ("tinyint", "255", "256"),
            ("smallint", "-32768", "-32769"),
            ("float", "1e-10", "inf"),
            ("real", "3.5", "NaN"),
            ("decimal(4,2)", "-99.99", "100.00"),
            ("numeric(2,2)", "0.01", "0.001"),
            ("date", "2024-02-29", "2023-02-29"),
            ("money", "-922337203685477.5808", "922337203685477.5808"),
            ("smallmoney", "214748.3647", "214748.3648"),
            (
                "datetime",
                "2025-03-09T02:30:00.003",
                "2025-03-09T02:30:00.001",
            ),
            (
                "smalldatetime",
                "2025-03-09T02:30:00",
                "2025-03-09T02:30:01",
            ),
            ("time(7)", "23:59:59.1230000", "23:59:59.1234567"),
            (
                "decimal(38,9)",
                "664613997892457936451903530.140172287",
                "664613997892457936451903530.140172288",
            ),
            (
                "datetime2(3)",
                "2025-04-02T23:59:59.999",
                "2025-04-02T23:59:59.9999",
            ),
            (
                "datetimeoffset(7)",
                "2024-02-29T09:10:11.1234567+05:30",
                "2024-02-29T09:10:11+14:30",
            ),
        ] {
            let check = |v: &str| {
                validate(
                    "SELECT * FROM t WHERE a = ?",
                    &[EncryptedParameter {
                        sql_type: ty.into(),
                        value: Some(v.into()),
                    }],
                )
            };
            assert!(check(valid).is_ok(), "{ty}");
            let error = check(invalid).unwrap_err();
            assert!(error.contains("parameter 1"), "{ty}");
            assert!(!error.contains(invalid), "{ty}");
        }
        for ty in [
            "numeric(39,0)",
            "decimal(2,3)",
            "decimal(+1,0)",
            "numeric(-1,0)",
            "decimal(2,0,0)",
        ] {
            assert!(!typed(ty, "1"));
        }
    }

    #[test]
    fn a_review_cannot_authorize_different_parameters_or_a_plain_statement() {
        let generation = uuid::Uuid::new_v4();
        let sql = "INSERT INTO dbo.demo (secret) VALUES (?)";
        let mut p = [EncryptedParameter {
            sql_type: "nvarchar".into(),
            value: Some(String::new()),
        }];
        validate(sql, &p).unwrap();
        let first = Review::bound(generation, sql, &p);
        assert!(first != Review::new(generation, sql));
        p[0].value = None;
        assert!(first != Review::bound(generation, sql, &p));
        p[0].sql_type = "int".into();
        assert!(validate(sql, &p).is_err());
        assert!(serde_json::from_str::<EncryptedParameter>(r#"{"sqlType":"nvarchar"}"#).is_err());
        p[0].value = Some("42".into());
        assert!(validate("SELECT * FROM x WHERE secret = ?", &p).is_ok());
        assert!(validate("SELECT ?; DELETE FROM x", &p).is_err());
    }
}
