use super::{Dataset, Output, MAX_OUTPUT, TOO_LARGE};
use crate::{quote_backtick, quote_double, quote_literal, DatabaseEngine as Engine};
use std::collections::HashSet;
use std::io::Write;

fn engine(name: &str) -> Result<Engine, String> {
    if name.len() > 32 {
        return Err("Choose a supported INSERT destination".into());
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "postgresql" | "postgres" => Ok(Engine::PostgreSQL),
        "sqlite" => Ok(Engine::SQLite),
        "mysql" => Ok(Engine::MySQL),
        "sql server" | "sqlserver" | "mssql" => Ok(Engine::SqlServer),
        "cassandra" => Ok(Engine::Cassandra),
        "clickhouse" => Ok(Engine::ClickHouse),
        _ => Err("Choose a supported INSERT destination".into()),
    }
}

fn identifier(engine: Engine, name: &str) -> Result<String, String> {
    // Reject lengths that would truncate or redirect the identifier.
    if name.len() > 1024
        || name.trim().is_empty()
        || name.chars().any(char::is_control)
        || match engine {
            Engine::PostgreSQL => name.len() > 63,
            Engine::MySQL => {
                name.chars().count() > 64
                    || name.ends_with(' ')
                    || name.chars().any(|c| c.len_utf16() > 1)
            }
            Engine::SqlServer => name.encode_utf16().count() > 128 || name.contains("$("),
            _ => false,
        }
    {
        return Err("A destination identifier is empty, too long or unsupported".into());
    }
    Ok(match engine {
        Engine::MySQL => quote_backtick(name),
        Engine::ClickHouse => crate::backend::clickhouse::quote_identifier(name),
        Engine::SqlServer => format!("[{}]", name.replace(']', "]]")),
        Engine::PostgreSQL | Engine::SQLite | Engine::Cassandra => quote_double(name),
        Engine::Redis => return Err("Redis does not support INSERT".into()),
    })
}

/// A single INSERT per row permits individual review, including on engines
/// with no multi-row VALUES support. Target types, keys and constraints must
/// be reviewed separately. Cassandra INSERT is an upsert.
pub fn insert_script(
    source: &Dataset,
    destination: &str,
    namespace: &str,
    table: &str,
) -> Result<String, String> {
    source.validate()?;
    let engine = engine(destination)?;
    if source.rows.is_empty() {
        return Err("Select a result with at least one row".into());
    }
    let plan = InsertPlan::new(source, engine, namespace, table)?;
    let mut output = Output::default();
    let mut seen = HashSet::new();
    for (i, row) in source.rows.iter().enumerate() {
        if !seen.insert(row) {
            return Err("The result contains duplicate rows. Review the source selection".into());
        }
        plan.row(&mut output, i + 1, row)?;
    }
    output.finish()
}

pub(super) struct InsertPlan {
    engine: Engine,
    header: String,
    kinds: Vec<Kind>,
}

impl InsertPlan {
    pub(super) fn for_file(
        layout: &Dataset,
        destination: &str,
        namespace: &str,
        table: &str,
    ) -> Result<Self, String> {
        layout.validate()?;
        Self::new(layout, engine(destination)?, namespace, table)
    }
    fn new(source: &Dataset, engine: Engine, namespace: &str, table: &str) -> Result<Self, String> {
        let mut header = String::from("INSERT INTO ");
        if !namespace.is_empty() {
            header.push_str(&identifier(engine, namespace)?);
            header.push('.');
        }
        header.push_str(&identifier(engine, table)?);
        header.push_str(" (");
        let mut kinds = Vec::new();
        let mut names = HashSet::new();
        for (i, name) in source.columns.iter().enumerate() {
            if matches!(engine, Engine::SQLite | Engine::MySQL | Engine::SqlServer)
                && !names.insert(name.to_lowercase())
            {
                return Err("Use distinct column names ignoring case for this destination".into());
            }
            if i > 0 {
                header.push_str(", ");
            }
            header.push_str(&identifier(engine, name)?);
            let ty = source.types.get(i).map_or("", String::as_str);
            kinds.push(Kind::parse(ty).ok_or_else(|| {
                format!(
                    "Unsupported type in column {}. Cast it to exact text first",
                    i + 1
                )
            })?);
        }
        // INSERT SELECT avoids the ClickHouse native VALUES data handshake.
        let select = engine == Engine::ClickHouse;
        header.push_str(if select { ") SELECT " } else { ") VALUES (" });
        Ok(Self {
            engine,
            header,
            kinds,
        })
    }
    pub(super) fn row(
        &self,
        output: &mut Output,
        number: usize,
        row: &[Option<String>],
    ) -> Result<(), String> {
        let engine = self.engine;
        let select = engine == Engine::ClickHouse;
        if self.kinds.len() != row.len() {
            return Err(format!(
                "Row {number} has a different width than the header"
            ));
        }
        output
            .write_all(self.header.as_bytes())
            .map_err(|_| TOO_LARGE)?;
        for (j, (kind, cell)) in self.kinds.iter().zip(row).enumerate() {
            if j > 0 {
                output.write_all(b", ").map_err(|_| TOO_LARGE)?;
            }
            let literal = match cell {
                None => "NULL".into(),
                Some(value) => kind
                    .literal(engine, value)
                    .map_err(|why| format!("Row {}, column {}. {why}", number, j + 1))?,
            };
            output
                .write_all(literal.as_bytes())
                .map_err(|_| TOO_LARGE)?;
        }
        output
            .write_all(if select { b";\n" } else { b");\n" })
            .map_err(|_| TOO_LARGE)?;
        Ok(())
    }
}

enum Kind {
    Untyped,
    Text,
    Integer,
    Decimal,
    Boolean,
    Uuid,
    Binary,
}

impl Kind {
    fn parse(ty: &str) -> Option<Self> {
        let lower = ty.trim().to_ascii_lowercase();
        let mut ty = lower.as_str();
        // Only strip known wrappers. A collection or UDT is a display value,
        // never executable CQL or an implicitly encoded string.
        while let Some(inner) = ty
            .strip_prefix("nullable(")
            .or_else(|| ty.strip_prefix("lowcardinality("))
            .and_then(|s| s.strip_suffix(')'))
        {
            ty = inner.trim();
            if ty.is_empty() {
                return None;
            }
        }
        if let Some((name, args)) = ty.strip_suffix(')').and_then(|s| s.split_once('(')) {
            let size = |v: &str| v.trim().parse::<u16>().is_ok();
            match name.trim() {
                "decimal" | "numeric"
                    if size(args)
                        || args
                            .split_once(',')
                            .is_some_and(|(p, s)| size(p) && size(s)) =>
                {
                    return Some(Self::Decimal)
                }
                "decimal32" | "decimal64" | "decimal128" | "decimal256" if size(args) => {
                    return Some(Self::Decimal)
                }
                "varchar" | "nvarchar" | "char" | "nchar" if size(args) || args == "max" => {
                    return Some(Self::Text)
                }
                "binary" | "varbinary" if size(args) || args == "max" => return Some(Self::Binary),
                _ => return None,
            }
        }
        Some(match ty {
            "" | "string" => Self::Untyped,
            "text" | "ascii" | "varchar" | "nvarchar" | "char" | "nchar" | "ntext"
            | "character varying" | "date" | "time" | "datetime" | "datetime2"
            | "datetimeoffset" | "smalldatetime" | "timestamp" | "timestamptz" | "inet"
            | "ipv4" | "ipv6" | "json" | "jsonb" | "xml" => Self::Text,
            "int" | "tinyint" | "smallint" | "integer" | "bigint" | "varint" | "int2" | "int4"
            | "int8" | "int16" | "int32" | "int64" | "int128" | "int256" | "uint8" | "uint16"
            | "uint32" | "uint64" | "uint128" | "uint256" => Self::Integer,
            "numeric" | "decimal" | "money" | "smallmoney" => Self::Decimal,
            "bit" | "bool" | "boolean" => Self::Boolean,
            "uuid" | "timeuuid" | "uniqueidentifier" => Self::Uuid,
            "blob" | "binary" | "varbinary" | "image" | "bytea" => Self::Binary,
            _ => return None,
        })
    }

    fn literal(&self, engine: Engine, value: &str) -> Result<String, &'static str> {
        if value.len() > MAX_OUTPUT {
            return Err(TOO_LARGE);
        }
        match self {
            Self::Binary => binary(engine, value),
            Self::Integer | Self::Decimal => number(engine, value, matches!(self, Self::Decimal)),
            Self::Boolean => {
                let flag = match value {
                    "t" | "true" | "1" => true,
                    "f" | "false" | "0" => false,
                    _ => return Err("Invalid boolean"),
                };
                Ok(match engine {
                    Engine::SqlServer | Engine::SQLite => u8::from(flag).to_string(),
                    _ => flag.to_string(),
                })
            }
            Self::Uuid if engine == Engine::Cassandra => {
                let id = uuid::Uuid::parse_str(value).map_err(|_| "Invalid UUID")?;
                Ok(id.hyphenated().to_string())
            }
            Self::Untyped if hex_payload(value).is_some() || value.contains('\u{fffd}') => {
                Err("Ambiguous binary or lossy text preview. Select a typed or explicitly encoded value")
            }
            Self::Text | Self::Untyped | Self::Uuid => text(engine, value),
        }
    }
}

fn hex_payload(value: &str) -> Option<&str> {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("\\x"))
        .or_else(|| value.strip_prefix("x'").and_then(|s| s.strip_suffix('\'')))
        .filter(|s| s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn binary(engine: Engine, value: &str) -> Result<String, &'static str> {
    let hex =
        hex_payload(value).ok_or("Binary values require a complete hexadecimal representation")?;
    Ok(match engine {
        Engine::PostgreSQL => format!("pg_catalog.decode('{hex}', 'hex')"),
        Engine::SQLite | Engine::MySQL => format!("X'{hex}'"),
        Engine::SqlServer | Engine::Cassandra => format!("0x{hex}"),
        Engine::ClickHouse => format!("unhex('{hex}')"),
        Engine::Redis => return Err("Unsupported destination"),
    })
}

fn number(engine: Engine, value: &str, decimal: bool) -> Result<String, &'static str> {
    let raw = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = match raw.split_once('.') {
        Some((whole, fraction)) if decimal && !fraction.is_empty() => (whole, fraction),
        Some(_) => return Err("Invalid exact number"),
        None => (raw, ""),
    };
    if whole.is_empty()
        || (whole.len() > 1 && whole.starts_with('0'))
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err("Invalid exact number");
    }
    let precision = whole.len() + fraction.len();
    let overflow = "Choose an exact text representation for this destination and precision";
    match engine {
        Engine::SQLite if decimal || value.parse::<i64>().is_err() => Err(overflow),
        Engine::MySQL if precision > 65 || fraction.len() > 30 => Err(overflow),
        Engine::SqlServer if precision > 38 => Err(overflow),
        Engine::ClickHouse if decimal && precision <= 76 => {
            Ok(format!("toDecimal256('{value}', {})", fraction.len()))
        }
        Engine::ClickHouse
            if decimal || (value.parse::<i64>().is_err() && value.parse::<u64>().is_err()) =>
        {
            Err(overflow)
        }
        _ if precision > 4096 => Err(overflow),
        _ => Ok(value.to_owned()),
    }
}

fn text(engine: Engine, value: &str) -> Result<String, &'static str> {
    if value.contains('\0') {
        return Err("A text value contains a zero byte. Export it as binary instead");
    }
    let multiline = value.contains(['\r', '\n']);
    Ok(match engine {
        Engine::PostgreSQL => quote_literal(value),
        // The MySQL connection may have NO_BACKSLASH_ESCAPES on or off.
        Engine::MySQL if value.bytes().any(|b| !matches!(b, 32..=126) || b == b'\\') => {
            if value.len() > MAX_OUTPUT / 2 {
                return Err(TOO_LARGE);
            }
            format!(
                "CONVERT(X'{}' USING utf8mb4)",
                &crate::bytes_to_hex(value.as_bytes())[2..]
            )
        }
        // Do not let a line containing GO or a sqlcmd variable split a value.
        Engine::SqlServer if multiline || value.contains("$(") => {
            if value.len() > MAX_OUTPUT / 2 {
                return Err(TOO_LARGE);
            }
            let bytes: Vec<_> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
            if bytes.len() > MAX_OUTPUT / 2 {
                return Err(TOO_LARGE);
            }
            format!("CONVERT(nvarchar(max), {})", crate::bytes_to_hex(&bytes))
        }
        Engine::SqlServer => format!("N'{}'", value.replace('\'', "''")),
        Engine::ClickHouse if value.contains('\\') || multiline => {
            if value.len() > MAX_OUTPUT / 2 {
                return Err(TOO_LARGE);
            }
            format!("unhex('{}')", &crate::bytes_to_hex(value.as_bytes())[2..])
        }
        Engine::SQLite | Engine::MySQL | Engine::ClickHouse | Engine::Cassandra => {
            format!("'{}'", value.replace('\'', "''"))
        }
        Engine::Redis => return Err("Unsupported destination"),
    })
}
