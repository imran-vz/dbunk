//! Generate a single editable statement. The document runs it through the
//! normal review gate, on the same session as the inspected structure.
use super::catalog::{bracket, literal};
use crate::quote_double;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    AddColumn,
    RenameColumn,
    DropColumn,
    CreateIndex,
    DropIndex,
    RenameTable,
}

fn checked(name: &str, tds: bool) -> Result<String, String> {
    if name.trim().is_empty()
        || name.chars().any(char::is_control)
        || name.encode_utf16().count() > 128
        || (!tds && name.len() > 48)
    {
        return Err("Enter a valid object name within the database identifier limit".into());
    }
    Ok(if tds {
        bracket(name)
    } else {
        quote_double(name)
    })
}

fn cql_scalar(spec: &str) -> bool {
    matches!(
        spec,
        "ascii"
            | "bigint"
            | "blob"
            | "boolean"
            | "date"
            | "decimal"
            | "double"
            | "duration"
            | "float"
            | "inet"
            | "int"
            | "smallint"
            | "text"
            | "time"
            | "timestamp"
            | "timeuuid"
            | "tinyint"
            | "uuid"
            | "varchar"
            | "varint"
    )
}

// Only rebuild built-in types. A UDT with the same name can have
// different fields in the destination keyspace.
struct CqlType {
    sql: String,
    multi_cell: bool,
    comparable: bool,
}

fn parse_cql(input: &mut &str, depth: usize) -> Option<CqlType> {
    if depth > 16 {
        return None;
    }
    let text = input.trim_start();
    let end = text
        .find(|c: char| !c.is_ascii_lowercase())
        .unwrap_or(text.len());
    let name = &text[..end];
    *input = text[end..].trim_start();
    if cql_scalar(name) {
        return Some(CqlType {
            sql: name.into(),
            multi_cell: false,
            comparable: name != "duration",
        });
    }
    *input = input.strip_prefix('<')?;
    let first = parse_cql(input, depth + 1)?;
    let mut comparable = first.comparable;
    let args = match name {
        "frozen" if first.multi_cell || first.sql.starts_with("tuple<") => first.sql,
        _ if first.multi_cell => return None,
        "list" => first.sql,
        "set" if comparable => first.sql,
        "map" if comparable => {
            *input = input.strip_prefix(',')?;
            let value = parse_cql(input, depth + 1)?;
            if value.multi_cell {
                return None;
            }
            comparable = value.comparable;
            format!("{}, {}", first.sql, value.sql)
        }
        "tuple" => {
            let mut fields = vec![first.sql];
            while let Some(rest) = input.strip_prefix(',') {
                *input = rest;
                let field = parse_cql(input, depth + 1)?;
                if field.multi_cell || fields.len() >= 256 {
                    return None;
                }
                comparable &= field.comparable;
                fields.push(field.sql);
            }
            fields.join(", ")
        }
        "vector"
            if matches!(
                first.sql.as_str(),
                "tinyint" | "smallint" | "int" | "bigint" | "float" | "double"
            ) =>
        {
            let rest = input.strip_prefix(',')?.trim_start();
            let end = rest.find(|c: char| !c.is_ascii_digit())?;
            let width = rest[..end].parse::<usize>().ok()?;
            if !(1..=4096).contains(&width) {
                return None;
            }
            *input = rest[end..].trim_start();
            comparable = false;
            format!("{}, {width}", first.sql)
        }
        _ => return None,
    };
    *input = input.strip_prefix('>')?.trim_start();
    Some(CqlType {
        sql: format!("{name}<{args}>"),
        multi_cell: matches!(name, "list" | "set" | "map"),
        comparable,
    })
}

pub(in crate::backend) fn cql_column(spec: &str, key: bool) -> Result<String, String> {
    let invalid = "Choose a supported Cassandra type or edit the CQL draft";
    if spec.len() > 4096 || !spec.is_ascii() || spec.chars().any(char::is_control) {
        return Err(invalid.into());
    }
    let normalized = spec.to_ascii_lowercase();
    let mut rest = normalized.as_str();
    let ty = parse_cql(&mut rest, 0).ok_or(invalid)?;
    if !rest.is_empty() {
        return Err(invalid.into());
    }
    if key && (ty.multi_cell || !ty.comparable) {
        return Err("Cassandra keys need comparable scalars, tuples or frozen collections".into());
    }
    Ok(ty.sql)
}

// No free-form SQL fragments in structural fields. Extra database-specific
// clauses can be added to the generated statement in the query editor.
pub(in crate::backend) fn data_type(tds: bool, spec: &str) -> Result<String, String> {
    if !tds {
        return cql_column(spec, false);
    }
    let spec = spec.trim().to_ascii_lowercase();
    let allowed = matches!(
        spec.as_str(),
        "int"
            | "tinyint"
            | "smallint"
            | "bigint"
            | "bit"
            | "date"
            | "time"
            | "datetime"
            | "datetime2"
            | "datetimeoffset"
            | "float"
            | "real"
            | "uniqueidentifier"
            | "money"
            | "smallmoney"
            | "xml"
            | "nvarchar(max)"
            | "varchar(max)"
            | "varbinary(max)"
    );
    if allowed {
        return Ok(spec);
    }
    if let Some((base, args)) = spec.strip_suffix(')').and_then(|s| s.split_once('(')) {
        let values = args
            .split(',')
            .map(|part| part.trim().parse::<u16>())
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default();
        match (base.trim(), values.as_slice()) {
            ("decimal" | "numeric", [precision, scale])
                if (1..=38).contains(precision) && scale <= precision =>
            {
                return Ok(format!("{}({precision},{scale})", base.trim()))
            }
            ("nvarchar" | "nchar", [n]) if (1..=4000).contains(n) => {
                return Ok(format!("{}({n})", base.trim()))
            }
            ("varchar" | "char" | "binary" | "varbinary", [n]) if (1..=8000).contains(n) => {
                return Ok(format!("{}({n})", base.trim()))
            }
            ("time" | "datetime2" | "datetimeoffset", [n]) if *n <= 7 => {
                return Ok(format!("{}({n})", base.trim()))
            }
            _ => {}
        }
    }
    Err("Choose a scalar type or write the full DDL in the query editor".into())
}

pub(in crate::backend) fn alter_nullable(
    namespace: &str,
    table: &str,
    column: &str,
    spec: &str,
) -> Result<String, String> {
    Ok(format!(
        "ALTER TABLE {}.{} ALTER COLUMN {} {} NULL;",
        checked(namespace, true)?,
        checked(table, true)?,
        checked(column, true)?,
        data_type(true, spec)?
    ))
}

/// For CreateIndex, provide the index name then one column. For AddColumn,
/// provide a column name and type. All names are individual unquoted parts.
pub fn statement(
    engine: &str,
    namespace: &str,
    table: &str,
    change: Change,
    name: &str,
    value: &str,
) -> Result<String, String> {
    let tds = match engine {
        "SQL Server" => true,
        "Cassandra" => false,
        _ => return Err("Choose a SQL Server or Cassandra table".into()),
    };
    let schema = checked(namespace, tds)?;
    let table = checked(table, tds)?;
    let object = format!("{schema}.{table}");
    let ident = checked(name, tds)?;
    let sql = match change {
        Change::AddColumn => {
            let ty = data_type(tds, value)?;
            let null = if tds { " NULL" } else { "" };
            format!("ALTER TABLE {object} ADD {ident} {ty}{null};")
        }
        Change::DropColumn if tds => format!("ALTER TABLE {object} DROP COLUMN {ident};"),
        Change::DropColumn => format!("ALTER TABLE {object} DROP {ident};"),
        Change::RenameColumn => {
            let new_name = checked(value, tds)?;
            if value == name {
                return Err("Enter a different column name".into());
            }
            if tds {
                format!(
                    "EXEC sys.sp_rename N{}, N{}, N'COLUMN';",
                    literal(&format!("{object}.{ident}")),
                    literal(value)
                )
            } else {
                format!("ALTER TABLE {object} RENAME {ident} TO {new_name};")
            }
        }
        Change::RenameTable if tds => format!(
            "EXEC sys.sp_rename N{}, N{}, N'OBJECT';",
            literal(&object),
            literal(name)
        ),
        Change::RenameTable => {
            return Err(
                "Cassandra requires a new table and a data migration to rename a table".into(),
            )
        }
        Change::CreateIndex => {
            let column = checked(value, tds)?;
            format!("CREATE INDEX {ident} ON {object} ({column});")
        }
        Change::DropIndex if tds => format!("DROP INDEX {ident} ON {object};"),
        Change::DropIndex => format!("DROP INDEX {schema}.{ident};"),
    };
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn collection_types_are_built_from_known_elements_only() {
        assert_eq!(
            data_type(false, "Frozen<Map<text,bigint>>").unwrap(),
            "frozen<map<text, bigint>>"
        );
        for bad in [
            "list<text> static",
            "set<text, int>",
            "map<int>",
            "map<text, blob>;",
            "list<bad>",
            "frozen<int>",
        ] {
            assert!(data_type(false, bad).is_err());
        }
    }

    #[test]
    fn cql_nested_values_keep_frozen_boundaries_and_comparator_rules() {
        assert_eq!(
            data_type(false, "Map < text, frozen<list<tuple<int,text>>>>").unwrap(),
            "map<text, frozen<list<tuple<int, text>>>>"
        );
        assert_eq!(
            data_type(false, "VECTOR<float,3>").unwrap(),
            "vector<float, 3>"
        );
        for invalid in [
            "set<duration>",
            "map<tuple<text,duration>,int>",
            "map<text,list<int>>",
            "vector<float,0>",
            "vector<float,4097>",
            "vector<int,3> static",
            "map<text,frozen<custom>>",
            "tuple<int,>",
            "frozen<frozen<map<int,int>>>",
            "tuple<int,text>); DROP TABLE t; --",
        ] {
            assert!(data_type(false, invalid).is_err(), "{invalid}");
        }
        let nested = format!("{}int{}", "tuple<".repeat(17), ">".repeat(17));
        assert!(data_type(false, &nested).is_err());
    }

    #[test]
    fn dialects_quote_names_and_reject_clauses_in_types() {
        let tds = |kind, name, value| statement("SQL Server", "dbo", "O'Brien", kind, name, value);
        assert_eq!(
            tds(Change::AddColumn, "a]b", "DECIMAL(12, 2)").unwrap(),
            "ALTER TABLE [dbo].[O'Brien] ADD [a]]b] decimal(12,2) NULL;"
        );
        assert_eq!(
            tds(Change::RenameColumn, "id", "order'id").unwrap(),
            "EXEC sys.sp_rename N'[dbo].[O''Brien].[id]', N'order''id', N'COLUMN';"
        );
        for bad in [
            "int; DROP TABLE t",
            "nvarchar(0)",
            "decimal(3,5)",
            "int CHECK(1=1)",
            "varchar(4) --",
        ] {
            assert!(tds(Change::AddColumn, "tag", bad).is_err());
        }
        assert_eq!(
            statement(
                "Cassandra",
                "app",
                "events",
                Change::CreateIndex,
                "ix",
                "ti\"me"
            )
            .unwrap(),
            r#"CREATE INDEX "ix" ON "app"."events" ("ti""me");"#
        );
        assert!(statement("Cassandra", "app", "events", Change::RenameTable, "log", "").is_err());
    }
}
