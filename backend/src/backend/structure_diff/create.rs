//! Offline table design. The output is a draft for the normal query review
//! path. Never accept a caller-provided SQL fragment in a structural field.
use super::{
    objects::quote,
    suggest::{eligible_target, identifier},
    Dialect, Scalar,
};
use crate::backend::remote::schema::data_type;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    None,
    Primary,
    Partition,
    Clustering,
    Sorting,
    Static,
}

#[derive(Clone, Debug)]
pub enum Initial {
    Identity,
    Number(String),
    Text(String),
    CurrentTimestamp,
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub key: Key,
    pub initial: Option<Initial>,
}

#[derive(Clone, Debug)]
pub struct Table {
    pub dialect: Dialect,
    pub namespace: String,
    pub name: String,
    pub columns: Vec<Column>,
}

fn column_type(db: Dialect, column: &Column) -> Result<String, String> {
    let ty = column.data_type.trim();
    if ty.len() > 128 || !ty.is_ascii() || ty.chars().any(char::is_control) {
        return Err("Enter a supported data type".into());
    }
    let normalized = ty.to_ascii_lowercase();
    let spec = match db {
        Dialect::Cassandra | Dialect::SqlServer => return data_type(db == Dialect::SqlServer, ty),
        Dialect::ClickHouse => {
            let inner = if ty == "LowCardinality(String)" {
                return Ok(if column.nullable {
                    "LowCardinality(Nullable(String))"
                } else {
                    ty
                }
                .into());
            } else {
                format!("Nullable({ty})")
            };
            let parsed = Scalar::parse(db, &inner, 0, None)
                .ok_or("Enter a ClickHouse scalar type without Nullable")?
                .spec;
            if column.nullable {
                return Ok(parsed);
            }
            return Ok(parsed
                .strip_prefix("Nullable(")
                .and_then(|v| v.strip_suffix(')'))
                .ok_or("Invalid ClickHouse type")?
                .to_owned());
        }
        Dialect::Sqlite => match normalized.as_str() {
            "numeric" | "boolean" | "date" | "datetime" => {
                return Ok(normalized.to_ascii_uppercase())
            }
            _ => normalized,
        },
        Dialect::Mysql => match normalized.as_str() {
            "integer" => "int".into(),
            "json" | "timestamp" | "boolean" => return Ok(normalized),
            _ => normalized,
        },
        Dialect::Postgres => match normalized.as_str() {
            "int" => "integer".into(),
            "varchar" => "character varying".into(),
            "timestamp" | "time" => format!("{normalized} without time zone"),
            "timestamptz" => "timestamp with time zone".into(),
            _ if normalized.starts_with("varchar(") => {
                normalized.replacen("varchar(", "character varying(", 1)
            }
            _ => normalized,
        },
    };
    let spec = Scalar::parse(db, &spec, 0, None)
        .ok_or("Choose a supported scalar type or edit the SQL draft")?
        .spec;
    Ok(if db == Dialect::Postgres {
        format!("pg_catalog.{spec}")
    } else {
        spec
    })
}

fn default_value(db: Dialect, ty: &str, value: &Initial) -> Result<String, String> {
    if db == Dialect::Cassandra {
        return Err("Cassandra columns do not have default values".into());
    }
    let expression = match value {
        Initial::Number(text) => {
            let unsigned = text.strip_prefix('-').unwrap_or(text);
            let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
            if text.len() > 128
                || whole.is_empty()
                || text.ends_with('.')
                || !whole
                    .bytes()
                    .chain(fraction.bytes())
                    .all(|v| v.is_ascii_digit())
            {
                return Err("Enter a decimal number for the default".into());
            }
            text.clone()
        }
        Initial::Text(text) => {
            if text.len() > 4096
                || text.chars().any(char::is_control)
                || (db == Dialect::Mysql && text.contains('\\'))
            {
                return Err(
                    "Use a short text constant without control characters or MySQL backslashes"
                        .into(),
                );
            }
            match db {
                Dialect::Postgres => crate::quote_literal(text),
                Dialect::ClickHouse => {
                    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
                }
                Dialect::SqlServer => format!("N'{}'", text.replace('\'', "''")),
                _ => format!("'{}'", text.replace('\'', "''")),
            }
        }
        Initial::CurrentTimestamp => match db {
            Dialect::ClickHouse => "now()".into(),
            _ => "CURRENT_TIMESTAMP".into(),
        },
        Initial::Identity => {
            return match (db, ty) {
                (Dialect::Postgres, "pg_catalog.int2" | "pg_catalog.int4" | "pg_catalog.int8") => {
                    Ok(" GENERATED BY DEFAULT AS IDENTITY".into())
                }
                (Dialect::SqlServer, "int" | "smallint" | "bigint" | "tinyint") => {
                    Ok(" IDENTITY(1,1)".into())
                }
                (Dialect::Mysql, ty)
                    if matches!(
                        ty.trim_end_matches(" unsigned"),
                        "tinyint" | "smallint" | "mediumint" | "int" | "bigint"
                    ) =>
                {
                    Ok(" AUTO_INCREMENT".into())
                }
                (Dialect::Sqlite, "INTEGER") => Ok(" PRIMARY KEY AUTOINCREMENT".into()),
                _ => Err("Identity needs a supported integer primary key".into()),
            }
        }
    };
    Ok(format!(" DEFAULT {expression}"))
}

impl Table {
    pub fn statement(&self) -> Result<String, String> {
        use Dialect::*;
        let db = self.dialect;
        if !eligible_target(db, &self.namespace, &self.name) {
            return Err("Choose a user namespace and a valid table name".into());
        }
        if !(1..=1024).contains(&self.columns.len()) {
            return Err("Use between 1 and 1024 columns".into());
        }
        let mut names = HashSet::new();
        let mut definitions = Vec::new();
        let mut primary = Vec::new();
        let mut partition = Vec::new();
        let mut ordered = Vec::new();
        let mut has_static = false;
        let mut identity = false;
        let mut bytes = 0;
        for (i, column) in self.columns.iter().enumerate() {
            let error = |message: &str| format!("Column {}. {message}", i + 1);
            let name = &column.name;
            if !identifier(db, name) {
                return Err(error("Check the column name"));
            }
            let canonical = if matches!(db, Sqlite | Mysql | SqlServer) {
                name.to_lowercase()
            } else {
                name.clone()
            };
            if !names.insert(canonical) {
                return Err(error("Duplicate column name"));
            }
            let field = quote(db, name);
            let ty = column_type(db, column).map_err(|e| error(&e))?;
            match (db, column.key) {
                (Cassandra, Key::Static) => has_static = true,
                (Cassandra | ClickHouse, Key::Partition) => partition.push(field.clone()),
                (Cassandra, Key::Clustering) | (ClickHouse, Key::Sorting) => {
                    ordered.push(field.clone())
                }
                (Sqlite | Postgres | Mysql | SqlServer, Key::Primary) => {
                    primary.push(field.clone())
                }
                (_, Key::None) => {}
                _ => return Err(error("Choose a key role supported by this database")),
            }
            let key = !matches!(column.key, Key::None | Key::Static);
            if key && column.nullable {
                return Err(error("Key columns cannot be nullable"));
            }
            if db == Cassandra
                && ((!key && !column.nullable) || (key && (ty.contains('<') || ty == "duration")))
            {
                return Err(error(
                    "Cassandra needs scalar keys and nullable non-key columns",
                ));
            }
            let mut declaration = format!("{field} {ty}");
            let generated = matches!(column.initial, Some(Initial::Identity));
            if generated {
                if identity || column.key != Key::Primary || primary.len() != 1 {
                    return Err(error(
                        "Use a single identity at the start of the primary key",
                    ));
                }
                identity = true;
                declaration
                    .push_str(&default_value(db, &ty, &Initial::Identity).map_err(|e| error(&e))?);
            }
            if column.key == Key::Static {
                declaration.push_str(" STATIC")
            }
            if !(matches!(db, ClickHouse | Cassandra) || generated && db == Sqlite) {
                declaration.push_str(if column.nullable {
                    " NULL"
                } else {
                    " NOT NULL"
                });
            }
            if let Some(initial) = column.initial.as_ref().filter(|_| !generated) {
                declaration.push_str(&default_value(db, &ty, initial).map_err(|e| error(&e))?);
            }
            bytes += declaration.len() + 4;
            if bytes > 512 * 1024 {
                return Err("The table definition exceeds 512 KiB".into());
            }
            definitions.push(declaration);
        }
        let mut suffix = String::new();
        match db {
            Cassandra => {
                if partition.is_empty() {
                    return Err("Select at least one partition key".into());
                }
                if has_static && ordered.is_empty() {
                    return Err("Static columns require a clustering key".into());
                }
                let key = if partition.len() == 1 {
                    partition.remove(0)
                } else {
                    format!("({})", partition.join(", "))
                };
                ordered.insert(0, key);
                definitions.push(format!("PRIMARY KEY ({})", ordered.join(", ")));
            }
            ClickHouse => {
                suffix.push_str("\nENGINE = MergeTree");
                if !partition.is_empty() {
                    suffix.push_str(&format!("\nPARTITION BY ({})", partition.join(", ")))
                }
                if ordered.is_empty() {
                    suffix.push_str("\nORDER BY tuple()")
                } else {
                    suffix.push_str(&format!("\nORDER BY ({})", ordered.join(", ")))
                }
            }
            Sqlite if identity => {
                if primary.len() != 1 {
                    return Err("SQLite AUTOINCREMENT requires a single primary key".into());
                }
            }
            _ => {
                if !primary.is_empty() {
                    definitions.push(format!("PRIMARY KEY ({})", primary.join(", ")))
                }
                if db == Mysql {
                    suffix.push_str(" ENGINE=InnoDB")
                }
            }
        }
        let sql = format!(
            "CREATE TABLE {}.{} (\n    {}\n){suffix};",
            quote(db, &self.namespace),
            quote(db, &self.name),
            definitions.join(",\n    ")
        );
        if sql.len() > 1024 * 1024 {
            return Err("The create statement exceeds 1 MiB".into());
        }
        Ok(sql)
    }
}

#[cfg(test)]
mod tests;
