//! Only literal defaults with known catalog representations are portable.
//! In particular MySQL and MariaDB disagree about string quoting. Reject
//! those text defaults rather than changing their meaning across servers.
use super::Dialect;

pub(super) fn rebuild(db: Dialect, spec: &str, raw: &str) -> Option<String> {
    if raw.len() > 4096
        || raw.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{2028}'|'\u{2029}')
        })
        || db == Dialect::Cassandra
    {
        return None;
    }
    let mut value = raw.trim();
    let ty = if db == Dialect::ClickHouse {
        value = value.strip_prefix("DEFAULT ")?;
        let spec = spec
            .strip_prefix("LowCardinality(")
            .and_then(|v| v.strip_suffix(')'))
            .unwrap_or(spec);
        spec.strip_prefix("Nullable(")?.strip_suffix(')')?
    } else {
        spec
    };
    // sys.default_constraints often wraps a constant in two pairs of
    // parentheses. Anything not consumed as a single literal below fails.
    for _ in 0..4 {
        let Some(inner) = value.strip_prefix('(').and_then(|v| v.strip_suffix(')')) else {
            break;
        };
        value = inner.trim();
    }
    if value.eq_ignore_ascii_case("NULL")
        && matches!(
            db,
            Dialect::Sqlite | Dialect::SqlServer | Dialect::ClickHouse
        )
    {
        return Some("NULL".into());
    }
    if let Some(element) = ty.strip_suffix("[]") {
        // Only the empty PostgreSQL array is independent of the element
        // delimiter, quoting rules, dimensions and server-specific codecs.
        if db != Dialect::Postgres {
            return None;
        }
        let cast = value.strip_prefix("'{}'::")?.strip_suffix("[]")?;
        if super::postgres(cast)? != element {
            return None;
        }
        return Some(format!("'{{}}'::pg_catalog.{ty}"));
    }
    let scalar = ty.split(['(', ' ']).next()?;
    match (db, scalar) {
        (Dialect::Postgres, "json" | "jsonb") => {
            let literal = value.strip_suffix(scalar)?.strip_suffix("::")?;
            let body = string_value(literal)?;
            // Validate without converting wide numbers, removing duplicate
            // keys, or reordering the input.
            serde_json::from_str::<&serde_json::value::RawValue>(&body).ok()?;
            Some(format!(
                "'{}'::pg_catalog.{scalar}",
                body.replace('\'', "''")
            ))
        }
        (Dialect::Postgres, "uuid")
        | (Dialect::ClickHouse, "UUID")
        | (Dialect::SqlServer, "uniqueidentifier") => {
            let id = typed_string(db, value, "::uuid")?;
            let uuid = uuid::Uuid::parse_str(id).ok()?;
            (id.len() == 36).then(|| format!("'{uuid}'"))
        }
        (Dialect::Postgres | Dialect::Mysql | Dialect::SqlServer, "date")
        | (Dialect::ClickHouse, "Date" | "Date32") => date(db, scalar, value),
        (Dialect::Postgres, "time" | "timestamp")
        | (Dialect::Mysql, "time" | "datetime")
        | (Dialect::SqlServer, "time" | "datetime2") => clock(db, ty, scalar, value),
        (Dialect::Sqlite, "REAL") => {
            let v = decimal(ty, value)?;
            v.parse::<f64>().ok()?.is_finite().then_some(v)
        }
        (Dialect::SqlServer, "varbinary" | "binary") => {
            let (_, size) = super::parameters(ty)?;
            let hex = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))?;
            if !hex.len().is_multiple_of(2)
                || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                || (size != "max" && hex.len() / 2 > size.parse::<usize>().ok()?)
            {
                return None;
            }
            Some(format!("0x{}", hex.to_ascii_uppercase()))
        }
        (Dialect::ClickHouse, "Int128" | "Int256" | "UInt128" | "UInt256") => {
            wide_integer(scalar, value)
        }

        (Dialect::Postgres, "bool") | (Dialect::ClickHouse, "Bool") => {
            if value.eq_ignore_ascii_case("true") {
                Some("true".into())
            } else if value.eq_ignore_ascii_case("false") {
                Some("false".into())
            } else {
                None
            }
        }
        (Dialect::Sqlite, "BLOB") => {
            let hex = value
                .strip_prefix(['x', 'X'])?
                .strip_prefix('\'')?
                .strip_suffix('\'')?;
            (hex.len().is_multiple_of(2) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| format!("X'{}'", hex.to_ascii_uppercase()))
        }
        (Dialect::Postgres, "text" | "varchar")
        | (Dialect::ClickHouse, "String")
        | (Dialect::Sqlite, "TEXT")
        | (Dialect::SqlServer, "nvarchar" | "varchar" | "char" | "nchar") => text(db, ty, value),
        (Dialect::Postgres, "numeric")
        | (Dialect::SqlServer, "numeric" | "decimal")
        | (Dialect::Mysql, "decimal")
        | (Dialect::ClickHouse, "Decimal") => decimal(ty, value),
        (Dialect::SqlServer, "bit") => match value {
            "0" | "1" => Some(value.into()),
            _ => None,
        },
        _ => integer(db, ty, scalar, value),
    }
}

fn unquote(value: &str) -> Option<&str> {
    value.strip_prefix('\'')?.strip_suffix('\'')
}

fn string_value(value: &str) -> Option<String> {
    let body = unquote(value)?;
    if body.contains('\\') || body.replace("''", "").contains('\'') {
        return None;
    }
    Some(body.replace("''", "'"))
}

fn typed_string<'a>(db: Dialect, value: &'a str, cast: &str) -> Option<&'a str> {
    match db {
        Dialect::Postgres => unquote(value.strip_suffix(cast)?),
        Dialect::SqlServer => unquote(value.strip_prefix('N').unwrap_or(value)),
        // MySQL returns the unquoted DATE. MariaDB can include quotes.
        Dialect::Mysql => Some(unquote(value).unwrap_or(value)),
        _ => unquote(value),
    }
}

fn date(db: Dialect, ty: &str, value: &str) -> Option<String> {
    let raw = typed_string(db, value, "::date")?;
    let iso = iso_day(db, raw)?;
    match (db, ty) {
        (Dialect::ClickHouse, "Date") if !("1970-01-01"..="2149-06-06").contains(&iso.as_str()) => {
            None
        }
        (Dialect::ClickHouse, "Date32")
            if !("1900-01-01"..="2299-12-31").contains(&iso.as_str()) =>
        {
            None
        }
        // Eight digits are independent of language and DATEFORMAT.
        (Dialect::SqlServer, _) => Some(format!("'{}'", iso.replace('-', ""))),
        _ => Some(format!("'{iso}'")),
    }
}

fn iso_day(db: Dialect, raw: &str) -> Option<String> {
    let compact = db == Dialect::SqlServer && raw.len() == 8;
    let format = if compact { "%Y%m%d" } else { "%Y-%m-%d" };
    let date = chrono::NaiveDate::parse_from_str(raw, format).ok()?;
    if date.format(format).to_string() != raw || raw.starts_with("0000") || raw.len() > 10 {
        return None;
    }
    let iso = date.format("%Y-%m-%d").to_string();
    (db != Dialect::Mysql || iso.as_str() >= "1000-01-01").then_some(iso)
}

// Only wall-clock literals. In particular, never drop an offset, round a
// fractional second or apply the local time zone during a schema comparison.
fn clock(db: Dialect, ty: &str, scalar: &str, value: &str) -> Option<String> {
    let cast = if scalar == "time" {
        "::time without time zone"
    } else {
        "::timestamp without time zone"
    };
    let raw = typed_string(db, value, cast)?;
    let (prefix, time) = if scalar == "time" {
        (String::new(), raw)
    } else {
        let (date, time) = raw.split_once(['T', ' '])?;
        let day = iso_day(db, date)?;
        let sep = if db == Dialect::SqlServer { 'T' } else { ' ' };
        (format!("{day}{sep}"), time)
    };
    let (hms, fraction) = match time.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (time, ""),
    };
    let parsed = chrono::NaiveTime::parse_from_str(hms, "%H:%M:%S").ok()?;
    let scale = match super::parameters(ty) {
        Some((_, n)) => super::integer(n)?,
        None if db == Dialect::Mysql => 0,
        None if db == Dialect::SqlServer => 7,
        None => 6,
    };
    if hms.len() != 8
        || parsed.format("%H:%M:%S").to_string() != hms
        || hms.ends_with(":60")
        || fraction.len() > scale as usize
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("'{prefix}{time}'"))
}

fn text(db: Dialect, ty: &str, mut value: &str) -> Option<String> {
    if db == Dialect::Postgres {
        value = value
            .strip_suffix("::text")
            .or_else(|| value.strip_suffix("::character varying"))
            .unwrap_or(value);
    }
    let mut prefix = "";
    if db == Dialect::SqlServer {
        if let Some(s) = value.strip_prefix('N') {
            prefix = "N";
            value = s;
        }
        if !value.is_ascii() && (prefix.is_empty() || !ty.starts_with('n')) {
            return None;
        }
    }
    let literal = string_value(value)?;
    if let Some((_, size)) = super::parameters(ty) {
        let n = if db == Dialect::SqlServer {
            literal.encode_utf16().count()
        } else {
            literal.chars().count()
        };
        if size != "max" && n > size.parse::<usize>().ok()? {
            return None;
        }
    }
    Some(format!("{prefix}'{}'", literal.replace('\'', "''")))
}

fn decimal(ty: &str, value: &str) -> Option<String> {
    let signed = !ty.ends_with(" unsigned");
    let ty = ty.strip_suffix(" unsigned").unwrap_or(ty);
    let digits = value.strip_prefix('-').unwrap_or(value);
    if (!signed && value.starts_with('-')) || digits.len() > 1001 {
        return None;
    }
    let (whole, fraction) = match digits.split_once('.') {
        Some((_, "")) => return None,
        Some(pair) => pair,
        None => (digits, ""),
    };
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if let Some((_, args)) = super::parameters(ty) {
        let (precision, scale) = args.split_once(',')?;
        let scale = super::integer(scale)? as usize;
        let whole_limit = (super::integer(precision)? as usize).checked_sub(scale)?;
        if whole.trim_start_matches('0').len() > whole_limit || fraction.len() > scale {
            return None;
        }
    }
    Some(value.into())
}

// Large ClickHouse numeric tokens may be rounded through Float64. Reconstruct
// a typed conversion from canonical digits, after checking the entire range.
fn wide_integer(ty: &str, value: &str) -> Option<String> {
    use num_bigint::BigInt;
    if value.len() > 79
        || !value
            .strip_prefix('-')
            .unwrap_or(value)
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let value = value.parse::<BigInt>().ok()?;
    let width = if ty.ends_with("128") { 128usize } else { 256 };
    let signed = ty.starts_with("Int");
    let limit = BigInt::from(1) << (width - usize::from(signed));
    let min = if signed { -&limit } else { BigInt::from(0) };
    if value < min || value >= limit {
        return None;
    }
    let digits = value.to_string();
    if digits.parse::<i64>().is_ok() {
        Some(digits)
    } else {
        Some(format!("CAST('{digits}' AS {ty})"))
    }
}

fn integer(db: Dialect, ty: &str, scalar: &str, value: &str) -> Option<String> {
    let width = match (db, scalar) {
        (Dialect::Mysql | Dialect::SqlServer, "tinyint")
        | (Dialect::ClickHouse, "UInt8" | "Int8") => 8,
        (Dialect::Mysql | Dialect::SqlServer, "smallint")
        | (Dialect::Postgres, "int2")
        | (Dialect::ClickHouse, "UInt16" | "Int16") => 16,
        (Dialect::Mysql, "mediumint") => 24,
        (Dialect::Mysql | Dialect::SqlServer, "int")
        | (Dialect::Postgres, "int4")
        | (Dialect::ClickHouse, "UInt32" | "Int32") => 32,
        (Dialect::Mysql | Dialect::SqlServer, "bigint")
        | (Dialect::Postgres, "int8")
        | (Dialect::ClickHouse, "UInt64" | "Int64")
        | (Dialect::Sqlite, "INTEGER" | "INT") => 64,
        _ => return None,
    };
    let unsigned = ty.ends_with(" unsigned")
        || scalar.starts_with("UInt")
        || (db == Dialect::SqlServer && scalar == "tinyint");
    let n = value.parse::<i128>().ok()?;
    let limit = 1i128 << if unsigned { width } else { width - 1 };
    let min = if unsigned { 0 } else { -limit };
    (min..limit).contains(&n).then(|| n.to_string())
}
