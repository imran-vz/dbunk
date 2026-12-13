//! Only rebuild complete supported declarations and constants. Quote target
//! identifiers separately. Do not copy expressions or DDL from the catalog.
mod literal;
use super::{Dialect, Kind, Snapshot};
use crate::backend::{
    clickhouse::quote_identifier,
    remote::schema::{self, Change},
};
use crate::{quote_backtick, quote_double};

#[derive(Clone)]
pub(super) struct Scalar {
    position: usize,
    pub(super) spec: String,
    default: Option<String>,
}

impl Scalar {
    pub(super) fn parse(
        engine: Dialect,
        ty: &str,
        position: usize,
        default: Option<&str>,
    ) -> Option<Self> {
        if ty.len() > 128 || !ty.is_ascii() || ty.chars().any(char::is_control) {
            return None;
        }
        let spec = match engine {
            Dialect::ClickHouse => clickhouse(ty)?,
            Dialect::Sqlite => match ty.to_ascii_uppercase().as_str() {
                // These also work when the destination is a STRICT table.
                "INT" | "INTEGER" | "REAL" | "TEXT" | "BLOB" => ty.to_ascii_uppercase(),
                _ => return None,
            },
            Dialect::Mysql => mysql(&ty.to_ascii_lowercase())?,
            Dialect::Postgres => {
                let ty = ty.to_ascii_lowercase();
                if let Some(inner) = ty.strip_suffix("[]") {
                    format!("{}[]", postgres(inner)?)
                } else {
                    postgres(&ty)?
                }
            }
            Dialect::Cassandra => {
                let base = ty.strip_suffix(" STATIC").unwrap_or(ty);
                if !base.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'<' | b'>' | b',' | b' ')
                }) {
                    return None;
                }
                ty.into()
            }
            Dialect::SqlServer => ty.strip_suffix(" NULL").unwrap_or(ty).into(),
        };
        Some(Self {
            position,
            default: match default {
                Some(raw) => Some(literal::rebuild(engine, &spec, raw)?),
                None => None,
            },
            spec,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.spec.len() + self.default.as_ref().map_or(0, String::len)
    }

    pub(super) fn needs_matching_keys(&self) -> bool {
        self.spec.contains('<') || self.spec.ends_with(" STATIC")
    }

    // Limit previews to widening within one type family. An ALTER can
    // still take locks or require dependency changes on the target server.
    fn widens(&self, old: &Self, engine: Dialect) -> Option<()> {
        if self.position != old.position {
            return None;
        }
        let integers = match engine {
            Dialect::Postgres => &["int2", "int4", "int8"][..],
            Dialect::SqlServer => &["tinyint", "smallint", "int", "bigint"][..],
            _ => return None,
        };
        if let Some(before) = integers.iter().position(|&ty| ty == old.spec) {
            let after = integers.iter().position(|&ty| ty == self.spec)?;
            return (after > before).then_some(());
        }
        let (old_type, old_args) = parameters(&old.spec)?;
        if engine == Dialect::Postgres
            && self.spec == old_type
            && matches!(old_type, "varchar" | "numeric")
        {
            return Some(());
        }
        let (new_type, new_args) = parameters(&self.spec)?;
        if old_type != new_type {
            return None;
        }
        match (engine, new_type) {
            (Dialect::SqlServer, "varbinary") if new_args == "max" => {
                (1..=8000).contains(&integer(old_args)?).then_some(())
            }
            (Dialect::Postgres, "varchar" | "time" | "timetz" | "timestamp" | "timestamptz")
            | (Dialect::SqlServer, "varbinary" | "time" | "datetime2" | "datetimeoffset") => {
                (integer(new_args)? > integer(old_args)?).then_some(())
            }
            (Dialect::Postgres, "numeric") | (Dialect::SqlServer, "decimal" | "numeric") => {
                // Both sides of the decimal point must retain their capacity.
                let capacity = |args: &str| {
                    let (p, s) = args.split_once(',')?;
                    let (precision, scale) = (integer(p)?, integer(s)?);
                    Some((precision.checked_sub(scale)?, scale))
                };
                let (whole, fraction) = capacity(old_args)?;
                let (new_whole, new_fraction) = capacity(new_args)?;
                (new_whole >= whole
                    && new_fraction >= fraction
                    && (new_whole > whole || new_fraction > fraction))
                    .then_some(())
            }
            _ => None,
        }
    }

    pub(super) fn statement(
        &self,
        target: &Snapshot,
        column: &str,
        old: Option<&Self>,
    ) -> Option<(usize, String)> {
        let meta = &target.endpoint;
        let ns = meta.namespace.as_str();
        let table = meta.table.as_str();
        if !identifier(meta.engine, column)
            || !eligible_target(meta.engine, ns, table)
            || (meta.engine == Dialect::ClickHouse && column.contains('.'))
        {
            return None;
        }
        let spec = &self.spec;
        if let Some(old) = old {
            if old.default.is_some() {
                return None;
            }
            if let Some(value) = &self.default {
                if self.position != old.position || self.spec != old.spec {
                    return None;
                }
                let sql = match meta.engine {
                    Dialect::Postgres => format!(
                        "ALTER TABLE ONLY {}.{} ALTER COLUMN {} SET DEFAULT {value};",
                        quote_double(ns),
                        quote_double(table),
                        quote_double(column)
                    ),
                    Dialect::Mysql => format!(
                        "ALTER TABLE {}.{} ALTER COLUMN {} SET DEFAULT {value};",
                        quote_backtick(ns),
                        quote_backtick(table),
                        quote_backtick(column)
                    ),
                    Dialect::ClickHouse => format!(
                        "ALTER TABLE {}.{} MODIFY COLUMN {} DEFAULT {value};",
                        quote_identifier(ns),
                        quote_identifier(table),
                        quote_identifier(column)
                    ),
                    Dialect::SqlServer => {
                        schema::statement("SQL Server", ns, table, Change::AddColumn, column, spec)
                            .ok()?;
                        let quote = |s: &str| format!("[{}]", s.replace(']', "]]"));
                        format!(
                            "ALTER TABLE {}.{} ADD DEFAULT ({value}) FOR {};",
                            quote(ns),
                            quote(table),
                            quote(column)
                        )
                    }
                    _ => return None,
                };
                return Some((self.position, sql));
            }
            self.widens(old, meta.engine)?;
            let sql = match meta.engine {
                Dialect::Postgres => format!(
                    "ALTER TABLE ONLY {}.{} ALTER COLUMN {} TYPE pg_catalog.{spec};",
                    quote_double(ns),
                    quote_double(table),
                    quote_double(column)
                ),
                Dialect::SqlServer => schema::alter_nullable(ns, table, column, spec).ok()?,
                _ => return None,
            };
            return Some((self.position, sql));
        }
        let mut sql = match meta.engine {
            Dialect::Cassandra => {
                let base = spec.strip_suffix(" STATIC");
                let statement = schema::statement(
                    "Cassandra",
                    ns,
                    table,
                    Change::AddColumn,
                    column,
                    base.unwrap_or(spec),
                )
                .ok()?;
                if base.is_some() {
                    target.items.get(&Kind::ClusteringKey)?.get("clustering")?;
                    format!("{} STATIC;", statement.strip_suffix(';')?)
                } else {
                    statement
                }
            }
            Dialect::SqlServer => {
                schema::statement("SQL Server", ns, table, Change::AddColumn, column, spec).ok()?
            }
            Dialect::Sqlite => format!(
                "ALTER TABLE {}.{} ADD COLUMN {} {spec};",
                quote_double(ns),
                quote_double(table),
                quote_double(column)
            ),
            Dialect::Mysql => format!(
                "ALTER TABLE {}.{} ADD COLUMN {} {spec} NULL;",
                quote_backtick(ns),
                quote_backtick(table),
                quote_backtick(column)
            ),
            Dialect::Postgres => format!(
                "ALTER TABLE ONLY {}.{} ADD COLUMN {} pg_catalog.{spec};",
                quote_double(ns),
                quote_double(table),
                quote_double(column)
            ),
            Dialect::ClickHouse => format!(
                "ALTER TABLE {}.{} ADD COLUMN {} {spec};",
                quote_identifier(ns),
                quote_identifier(table),
                quote_identifier(column)
            ),
        };
        if let Some(value) = &self.default {
            sql = format!("{} DEFAULT {value};", sql.strip_suffix(';')?);
        }
        Some((self.position, sql))
    }
}

pub(super) fn eligible_target(engine: Dialect, namespace: &str, table: &str) -> bool {
    if !identifier(engine, namespace) || !identifier(engine, table) {
        return false;
    }
    let namespace = namespace.to_ascii_lowercase();
    let system = match engine {
        Dialect::Sqlite => table.to_ascii_lowercase().starts_with("sqlite_"),
        Dialect::Postgres => namespace.starts_with("pg_") || namespace == "information_schema",
        Dialect::Mysql | Dialect::SqlServer => matches!(
            namespace.as_str(),
            "sys" | "mysql" | "information_schema" | "performance_schema"
        ),
        Dialect::ClickHouse => matches!(namespace.as_str(), "system" | "information_schema"),
        Dialect::Cassandra => namespace == "system" || namespace.starts_with("system_"),
    };
    !system
}

pub(super) fn identifier(engine: Dialect, name: &str) -> bool {
    if name.trim().is_empty()
        || name.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{2028}'|'\u{2029}')
        })
    {
        return false;
    }
    match engine {
        Dialect::Postgres => name.len() <= 63,
        Dialect::Mysql => name.chars().count() <= 64 && !name.contains('\\'),
        Dialect::SqlServer => name.encode_utf16().count() <= 128,
        Dialect::Cassandra => name.len() <= 48,
        _ => name.len() <= 1024,
    }
}

fn parameters(spec: &str) -> Option<(&str, &str)> {
    spec.strip_suffix(')')?.split_once('(')
}

fn integer(s: &str) -> Option<u32> {
    let s = s.trim();
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn precision(args: &str, max: u32, max_scale: u32) -> Option<String> {
    let (whole, scale) = args.split_once(',')?;
    let (p, s) = (integer(whole)?, integer(scale)?);
    (p > 0 && p <= max && s <= p && s <= max_scale).then(|| format!("{p},{s}"))
}

fn mysql(spec: &str) -> Option<String> {
    let (ty, unsigned) = spec
        .strip_suffix(" unsigned")
        .map_or((spec, false), |base| (base, true));
    let (base, args) = parameters(ty).map_or((ty, None), |(name, args)| (name, Some(args)));
    let value = match (base, args) {
        ("tinyint" | "smallint" | "mediumint" | "int" | "bigint", width) => {
            if let Some(width) = width {
                let n = integer(width)?;
                if !(1..=255).contains(&n) {
                    return None;
                }
                format!("{base}({n})")
            } else {
                base.into()
            }
        }
        ("decimal", Some(args)) => format!("decimal({})", precision(args, 65, 30)?),
        _ if unsigned => return None,
        (
            "float" | "double" | "date" | "datetime" | "time" | "text" | "tinytext" | "mediumtext"
            | "longtext" | "blob" | "tinyblob" | "mediumblob" | "longblob",
            None,
        ) => base.into(),
        ("datetime" | "time", Some(args)) if integer(args)? <= 6 => {
            format!("{base}({})", integer(args)?)
        }
        ("varchar" | "varbinary" | "char" | "binary", Some(args)) => {
            let n = integer(args)?;
            let max = if matches!(base, "char" | "binary") {
                255
            } else {
                16383
            };
            if !(1..=max).contains(&n) {
                return None;
            }
            format!("{base}({n})")
        }
        _ => return None,
    };
    Some(if unsigned {
        format!("{value} unsigned")
    } else {
        value
    })
}

fn timezone(raw: &str) -> Option<klickhouse::Tz> {
    raw.trim()
        .strip_prefix('\'')?
        .strip_suffix('\'')?
        .parse()
        .ok()
}

fn clickhouse(spec: &str) -> Option<String> {
    if let Some(inner) = spec
        .strip_prefix("LowCardinality(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return (inner == "Nullable(String)").then(|| spec.to_owned());
    }
    let inner = spec.strip_prefix("Nullable(")?.strip_suffix(')')?;
    let scalar = match inner {
        "String" | "UUID" | "Date" | "Date32" | "DateTime" | "Bool" | "IPv4" | "IPv6" | "Int8"
        | "Int16" | "Int32" | "Int64" | "Int128" | "Int256" | "UInt8" | "UInt16" | "UInt32"
        | "UInt64" | "UInt128" | "UInt256" | "Float32" | "Float64" => inner.to_owned(),
        _ => match parameters(inner)? {
            ("Decimal", args) => format!("Decimal({})", precision(args, 76, 76)?),
            ("DateTime", args) => format!("DateTime('{}')", timezone(args)?),
            ("DateTime64", args) => {
                let (scale, zone) = match args.split_once(',') {
                    Some((scale, zone)) => (scale, format!(", '{}'", timezone(zone)?)),
                    None => (args, String::new()),
                };
                let digits = integer(scale)?;
                if digits > 9 {
                    return None;
                }
                format!("DateTime64({digits}{zone})")
            }
            ("FixedString", args) if (1..=65535).contains(&integer(args)?) => {
                format!("FixedString({})", integer(args)?)
            }
            _ => return None,
        },
    };
    Some(format!("Nullable({scalar})"))
}

fn postgres(spec: &str) -> Option<String> {
    let builtin = match spec {
        "integer" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "boolean" => "bool",
        "real" => "float4",
        "double precision" => "float8",
        "character varying" => "varchar",
        "time without time zone" => "time",
        "time with time zone" => "timetz",
        "timestamp without time zone" => "timestamp",
        "timestamp with time zone" => "timestamptz",
        "text" | "date" | "bytea" | "uuid" | "inet" | "cidr" | "json" | "jsonb" | "numeric" => spec,
        _ => {
            for (suffix, zone) in [(" with time zone", "tz"), (" without time zone", "")] {
                if let Some(timed) = spec.strip_suffix(suffix) {
                    let (base, arg) = parameters(timed)?;
                    let digits = integer(arg)?;
                    return (matches!(base, "time" | "timestamp") && digits <= 6)
                        .then(|| format!("{base}{zone}({digits})"));
                }
            }
            return match parameters(spec)? {
                ("numeric", args) => Some(format!("numeric({})", precision(args, 1000, 1000)?)),
                ("character varying", args) if (1..=10_485_760).contains(&integer(args)?) => {
                    Some(format!("varchar({})", integer(args)?))
                }
                _ => None,
            };
        }
    };
    Some(builtin.to_owned())
}
