//! Reuse the native grid and navigator. Their database node represents
//! a SQL Server schema in the selected database, or a Cassandra keyspace.
use super::{Limits, RemoteSession, Rows};
use crate::backend::clickhouse::{
    ClickHouseCatalog, ClickHouseDatabase, ClickHouseMaterializedView, ClickHouseRows,
    ClickHouseSkipIndex, ClickHouseStructure, ClickHouseStructureColumn, ClickHouseTable,
    BROWSE_PAGE_ROWS,
};
use crate::DatabaseEngine;
use std::collections::BTreeMap;

const CATALOG_LIMITS: Limits = Limits {
    max_rows: 20_001,
    max_bytes: 32 * 1024 * 1024,
};
const STRUCTURE_LIMITS: Limits = Limits {
    max_rows: 20_000,
    max_bytes: 8 * 1024 * 1024,
};
pub(super) const BROWSE_BYTES: usize = 16 * 1024 * 1024;

// Fetch one extra row within the TDS limit to distinguish truncation from an
// exact fit without abandoning an unread stream and retiring the session.
const SQL_OBJECTS: &str = "
SELECT TOP (20001) s.name, o.name, o.type
FROM sys.schemas AS s
LEFT JOIN sys.objects AS o ON o.schema_id = s.schema_id
    AND o.type IN ('U', 'V', 'ET') AND o.is_ms_shipped = 0
WHERE o.object_id IS NOT NULL OR (s.schema_id < 16384 AND s.name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest'))
ORDER BY s.name, o.name";

const CQL_KEYSPACES: &str = "SELECT keyspace_name FROM system_schema.keyspaces LIMIT 20001";
const CQL_TABLES: &str = "SELECT keyspace_name, table_name FROM system_schema.tables LIMIT 20001";
const CQL_VIEWS: &str =
    "SELECT keyspace_name, view_name, base_table_name FROM system_schema.views LIMIT 20001";

#[derive(Default)]
struct Catalog {
    groups: BTreeMap<String, ClickHouseDatabase>,
    truncated: bool,
}

enum Objects {
    Schema,
    Keyspaces,
    Tables,
    Views,
}

pub(super) fn cell(row: &[Option<String>], index: usize) -> Result<&str, String> {
    row.get(index)
        .and_then(Option::as_deref)
        .ok_or_else(|| "Incomplete catalog response".into())
}

impl Catalog {
    fn add(&mut self, result: Rows, source: Objects) -> Result<(), String> {
        let cap = CATALOG_LIMITS.max_rows - 1;
        self.truncated |= result.truncated || result.rows.len() > cap;
        for row in result.rows.into_iter().take(cap) {
            let name = cell(&row, 0)?;
            let schema = matches!(source, Objects::Schema);
            let group = self
                .groups
                .entry(name.into())
                .or_insert_with(|| ClickHouseDatabase {
                    name: name.into(),
                    engine: if schema { "Schema" } else { "Keyspace" }.into(),
                    listed: true,
                    system: if schema {
                        matches!(name, "sys" | "INFORMATION_SCHEMA")
                    } else {
                        name == "system" || name.starts_with("system_")
                    },
                    ..Default::default()
                });
            if schema && row.get(1) == Some(&None) {
                continue;
            }
            let object = || cell(&row, 1).map(str::to_owned);
            match source {
                Objects::Schema => {
                    let (engine, list) = match cell(&row, 2)?.trim() {
                        "U" => ("Table", &mut group.tables),
                        "ET" => ("External table", &mut group.tables),
                        "V" => ("View", &mut group.views),
                        _ => return Err("Unexpected SQL Server object type".into()),
                    };
                    list.push(ClickHouseTable {
                        name: object()?,
                        engine: engine.into(),
                    });
                }
                Objects::Tables => group.tables.push(ClickHouseTable {
                    name: object()?,
                    engine: "Table".into(),
                }),
                Objects::Views => group.materialized_views.push(ClickHouseMaterializedView {
                    name: object()?,
                    target: Some(format!("{name}.{}", cell(&row, 2)?)),
                }),
                Objects::Keyspaces => {}
            }
        }
        Ok(())
    }

    fn finish(self) -> ClickHouseCatalog {
        let mut databases = self.groups.into_values().collect::<Vec<_>>();
        databases.sort_by_key(|db| db.system);
        for db in &mut databases {
            db.tables.sort_by(|a, b| a.name.cmp(&b.name));
            db.views.sort_by(|a, b| a.name.cmp(&b.name));
            db.materialized_views.sort_by(|a, b| a.name.cmp(&b.name));
        }
        ClickHouseCatalog {
            databases,
            truncated: self.truncated,
            ..Default::default()
        }
    }
}

impl RemoteSession {
    pub async fn catalog(&self) -> Result<ClickHouseCatalog, String> {
        let mut catalog = Catalog::default();
        let id = uuid::Uuid::new_v4().to_string();
        match self.engine() {
            DatabaseEngine::SqlServer => {
                catalog.add(
                    self.metadata(SQL_OBJECTS, CATALOG_LIMITS, &id).await?,
                    Objects::Schema,
                )?;
            }
            DatabaseEngine::Cassandra => {
                for (sql, source) in [
                    (CQL_KEYSPACES, Objects::Keyspaces),
                    (CQL_TABLES, Objects::Tables),
                    (CQL_VIEWS, Objects::Views),
                ] {
                    catalog.add(self.metadata(sql, CATALOG_LIMITS, &id).await?, source)?;
                }
            }
            _ => return Err("Unsupported catalog engine".into()),
        }
        Ok(catalog.finish())
    }

    pub async fn browse(
        &self,
        database: &str,
        table: &str,
        order: Option<(&str, bool)>,
        offset: u64,
        limit: usize,
        query_id: &str,
    ) -> Result<ClickHouseRows, String> {
        check_names(database, table)?;
        let limit = limit.clamp(1, BROWSE_PAGE_ROWS);
        let (result, approximate) = match self.engine() {
            DatabaseEngine::SqlServer => {
                let pk = self
                    .metadata(
                        &primary_key_query(database, table),
                        STRUCTURE_LIMITS,
                        query_id,
                    )
                    .await?;
                if pk.truncated {
                    return Err("Could not read the complete SQL Server primary key".into());
                }
                let key = pk
                    .rows
                    .iter()
                    .map(|row| cell(row, 0))
                    .collect::<Result<Vec<_>, _>>()?;
                let sql = sql_page(database, table, order, &key, offset, limit)?;
                let limits = Limits {
                    max_rows: limit,
                    max_bytes: BROWSE_BYTES,
                };
                (self.read(&sql, limits, query_id).await?, key.is_empty())
            }
            DatabaseEngine::Cassandra => {
                let sql = cql_page(database, table, order)?;
                (self.browse_cql(&sql, offset, limit, query_id).await?, false)
            }
            _ => return Err("Unsupported browse engine".into()),
        };
        let mut rows = result.into_grid();
        if rows.truncated.is_some() {
            return Err(
                "Table page exceeds the result budget. Select fewer columns in a query".into(),
            );
        }
        rows.approximate_order = approximate;
        Ok(rows)
    }

    pub async fn structure(
        &self,
        database: &str,
        table: &str,
        query_id: &str,
    ) -> Result<ClickHouseStructure, String> {
        check_names(database, table)?;
        match self.engine() {
            DatabaseEngine::SqlServer => {
                let sql = sql_structure_query(database, table);
                sql_structure(self.metadata(&sql, STRUCTURE_LIMITS, query_id).await?)
            }
            DatabaseEngine::Cassandra => {
                let predicate = format!(
                    "keyspace_name = {} AND table_name = {}",
                    literal(database),
                    literal(table)
                );
                let columns = format!(
                    r#"SELECT column_name, "type", kind, "position", clustering_order FROM system_schema.columns WHERE {predicate}"#
                );
                let indexes = format!(
                    "SELECT index_name, kind, options FROM system_schema.indexes WHERE {predicate}"
                );
                let columns = self.metadata(&columns, STRUCTURE_LIMITS, query_id).await?;
                let indexes = self.metadata(&indexes, STRUCTURE_LIMITS, query_id).await?;
                cql_structure(columns, indexes)
            }
            _ => Err("Unsupported structure engine".into()),
        }
    }
}

pub(super) fn check_names(database: &str, table: &str) -> Result<(), String> {
    if [database, table]
        .iter()
        .any(|name| name.is_empty() || name.len() > 4096 || name.contains('\0'))
    {
        return Err("Invalid schema or object name".into());
    }
    Ok(())
}

pub(super) fn literal(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}

pub(super) fn bracket(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn primary_key_query(database: &str, table: &str) -> String {
    format!(
        "SELECT c.name FROM sys.indexes AS i
        JOIN sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
        JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
        WHERE i.is_primary_key = 1 AND ic.key_ordinal > 0 AND i.object_id = OBJECT_ID(N{})
        ORDER BY ic.key_ordinal",
        literal(&format!("{}.{}", bracket(database), bracket(table)))
    )
}

fn sql_page(
    database: &str,
    table: &str,
    order: Option<(&str, bool)>,
    key: &[&str],
    offset: u64,
    limit: usize,
) -> Result<String, String> {
    if offset > i64::MAX as u64 {
        return Err("SQL Server page offset is too large".into());
    }
    let mut terms = Vec::new();
    if let Some((column, desc)) = order {
        check_names(database, column)?;
        terms.push(format!(
            "{}{}",
            bracket(column),
            if desc { " DESC" } else { "" }
        ));
    }
    for &column in key {
        if order.is_none_or(|(selected, _)| selected != column) {
            terms.push(bracket(column));
        }
    }
    if terms.is_empty() {
        terms.push("(SELECT NULL)".into());
    }
    Ok(format!(
        "SELECT * FROM {}.{} ORDER BY {} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY",
        bracket(database),
        bracket(table),
        terms.join(", ")
    ))
}

// A paging token only applies to the exact original statement. Never
// approximate cluster-wide sorting by reordering the visible rows.
pub(super) fn cql_page(
    database: &str,
    table: &str,
    order: Option<(&str, bool)>,
) -> Result<String, String> {
    if order.is_some() {
        return Err(
            "Cassandra sorting requires a partition key. Run a CQL query with WHERE and ORDER BY"
                .into(),
        );
    }
    Ok(format!(
        "SELECT * FROM {}.{}",
        crate::quote_double(database),
        crate::quote_double(table)
    ))
}

fn sql_structure_query(database: &str, table: &str) -> String {
    let name = literal(&format!("{}.{}", bracket(database), bracket(table)));
    // TDS supports multiple result sets. Keep one request and one byte budget
    // for columns, indexes, checks and the stored module definition (views).
    format!(
        r#"
DECLARE @object_id int = OBJECT_ID(N{name});
SELECT c.name, t.name COLLATE DATABASE_DEFAULT +
    CASE
        WHEN t.is_user_defined = 1 THEN ''
        WHEN t.name IN ('varchar','nvarchar','binary','varbinary','char','nchar') THEN
            '(' + CASE WHEN c.max_length = -1 THEN 'max'
                       WHEN t.name IN ('nchar','nvarchar') THEN CONVERT(varchar(6), c.max_length / 2)
                       ELSE CONVERT(varchar(6), c.max_length) END + ')'
        WHEN t.name IN ('numeric','decimal') THEN
            '(' + CONVERT(varchar(3), c.precision) + ',' + CONVERT(varchar(3), c.scale) + ')'
        WHEN t.name IN ('datetime2','time','datetimeoffset') THEN
            '(' + CONVERT(varchar(3), c.scale) + ')'
        ELSE ''
    END +
    CASE WHEN c.is_identity = 1 THEN ' IDENTITY' ELSE '' END +
    CASE WHEN c.encryption_type IS NOT NULL THEN
        CONCAT(' ENCRYPTED ', c.encryption_type_desc COLLATE DATABASE_DEFAULT,
               ' (', c.encryption_algorithm_name COLLATE DATABASE_DEFAULT, ')')
        ELSE '' END +
    CASE WHEN c.is_masked=1 THEN ' MASKED' ELSE '' END +
    CASE WHEN c.generated_always_type<>0 THEN ' GENERATED ALWAYS' ELSE '' END +
    CASE WHEN c.is_hidden=1 THEN ' HIDDEN' ELSE '' END +
    CASE WHEN c.is_nullable = 0 THEN ' NOT NULL' ELSE '' END,
    COALESCE('AS ' + cc.definition, dc.definition)
FROM sys.columns AS c
JOIN sys.types AS t ON c.user_type_id = t.user_type_id
LEFT JOIN sys.default_constraints AS dc ON dc.object_id = c.default_object_id
LEFT JOIN sys.computed_columns AS cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
WHERE c.object_id = @object_id ORDER BY c.column_id;

SELECT i.name, i.type_desc, i.is_primary_key, i.is_unique, c.name, ic.is_descending_key, ic.is_included_column,
       i.has_filter, i.is_disabled, i.is_unique_constraint, i.ignore_dup_key, ic.partition_ordinal
FROM sys.indexes AS i
JOIN sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
WHERE i.object_id = @object_id AND i.index_id > 0 AND i.is_hypothetical = 0
ORDER BY i.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id;

SELECT name, definition, is_not_trusted, is_disabled, is_not_for_replication
FROM sys.check_constraints WHERE parent_object_id = @object_id ORDER BY name;
SELECT type_desc, OBJECT_DEFINITION(object_id) FROM sys.objects WHERE object_id = @object_id;"#
    )
}

fn sql_structure(columns: Rows) -> Result<ClickHouseStructure, String> {
    use crate::backend::clickhouse::{SqlServerCheckState, SqlServerIndexDetails};
    if columns.truncated || columns.additional.iter().any(|set| set.truncated) {
        return Err("SQL Server structure exceeds the metadata limit".into());
    }
    let [indexes, checks, object] = columns.additional.as_slice() else {
        return Err("Incomplete SQL Server structure response".into());
    };
    let object = object
        .rows
        .first()
        .ok_or("SQL Server object is no longer visible")?;
    let mut structure = ClickHouseStructure {
        engine: cell(object, 0)?.replace('_', " "),
        ddl: object.get(1).cloned().flatten().unwrap_or_default(),
        ..Default::default()
    };
    let mut keys = Vec::new();
    let mut included = Vec::new();
    let mut previous = None;
    for row in &indexes.rows {
        let name = cell(row, 0)?;
        if previous != Some(name) {
            previous = Some(name);
            if let Some(index) = structure.skip_indexes.last_mut() {
                index.expression = index_expression(&keys, &included);
            }
            keys.clear();
            included.clear();
            let prefix = if cell(row, 2)? == "1" {
                "PRIMARY KEY "
            } else if cell(row, 3)? == "1" {
                "UNIQUE "
            } else {
                ""
            };
            structure.skip_indexes.push(ClickHouseSkipIndex {
                name: name.into(),
                kind: format!("{prefix}{}", cell(row, 1)?),
                expression: String::new(),
            });
        }
        let column = cell(row, 4)?;
        let details =
            structure
                .sql_indexes
                .entry(name.to_owned())
                .or_insert(SqlServerIndexDetails {
                    filtered: cell(row, 7)? != "0",
                    disabled: cell(row, 8)? != "0",
                    unique_constraint: cell(row, 9)? != "0",
                    ignore_dup_key: cell(row, 10)? != "0",
                    ..Default::default()
                });
        details.partitioned |= cell(row, 11)? != "0";
        if cell(row, 6)? == "1" && !cell(row, 1)?.contains("COLUMNSTORE") {
            details.include.push(column.to_owned());
            included.push(bracket(column));
        } else {
            details.keys.push((column.to_owned(), cell(row, 5)? == "1"));
            if cell(row, 2)? == "1" {
                structure.sorting_key.push(column.into());
            }
            let direction = if cell(row, 5)? == "1" { " DESC" } else { "" };
            keys.push(format!("{}{direction}", bracket(column)));
        }
    }
    if let Some(index) = structure.skip_indexes.last_mut() {
        index.expression = index_expression(&keys, &included);
    }
    for row in &columns.rows {
        let name = cell(row, 0)?.to_owned();
        structure.columns.push(ClickHouseStructureColumn {
            in_sorting_key: structure.sorting_key.contains(&name),
            name,
            type_name: cell(row, 1)?.into(),
            default: row.get(2).cloned().flatten(),
        });
    }
    for row in &checks.rows {
        if let Some(Some(definition)) = row.get(1) {
            structure.sql_checks.insert(
                cell(row, 0)?.to_owned(),
                SqlServerCheckState {
                    trusted: cell(row, 2)? == "0",
                    enabled: cell(row, 3)? == "0",
                    not_for_replication: cell(row, 4)? != "0",
                },
            );
            structure
                .constraints
                .push((cell(row, 0)?.into(), definition.clone()));
        }
    }
    Ok(structure)
}

fn index_expression(keys: &[String], included: &[String]) -> String {
    let mut expression = keys.join(", ");
    if !included.is_empty() {
        expression.push_str(&format!(" INCLUDE ({})", included.join(", ")));
    }
    expression
}

fn cql_structure(columns: Rows, indexes: Rows) -> Result<ClickHouseStructure, String> {
    if columns.truncated || indexes.truncated {
        return Err("Cassandra structure exceeds the metadata limit".into());
    }
    if columns.rows.is_empty() {
        return Err("Cassandra object is no longer visible".into());
    }
    let mut structure = ClickHouseStructure {
        engine: "Cassandra".into(),
        ..Default::default()
    };
    // system_schema.columns is ordered by name. Recover composite key order
    // from kind and position independently for the partition and clustering keys.
    let mut fields = Vec::new();
    for row in &columns.rows {
        let kind = match cell(row, 2)? {
            "partition_key" => 0,
            "clustering" => 1,
            "static" => 2,
            _ => 3,
        };
        let position = cell(row, 3)?
            .parse::<i32>()
            .map_err(|_| "Invalid Cassandra column position")?;
        fields.push((kind, position, cell(row, 0)?, cell(row, 1)?, cell(row, 4)?));
    }
    fields.sort_unstable();
    let mut partition = Vec::new();
    for (kind, _, name, data_type, order) in fields {
        let mut type_name = data_type.to_owned();
        match kind {
            0 => partition.push(crate::quote_double(name)),
            1 => structure.sorting_key.push(format!(
                "{} {}",
                crate::quote_double(name),
                order.to_ascii_uppercase()
            )),
            2 => type_name.push_str(" STATIC"),
            _ => {}
        }
        structure.columns.push(ClickHouseStructureColumn {
            name: name.into(),
            type_name,
            in_sorting_key: kind == 1,
            default: None,
        });
    }
    if !partition.is_empty() {
        structure.partition_by = Some(partition.join(", "));
    }
    for row in &indexes.rows {
        structure.skip_indexes.push(ClickHouseSkipIndex {
            name: cell(row, 0)?.into(),
            kind: cell(row, 1)?.into(),
            expression: cell(row, 2)?.into(),
        });
    }
    Ok(structure)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(rows: &[&[&str]]) -> Rows {
        Rows {
            rows: rows
                .iter()
                .map(|row| row.iter().map(|text| Some((*text).into())).collect())
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn sql_server_escapes_identifiers_and_orders_ties_by_remaining_key() {
        let sql = sql_page(
            "db]o",
            "t.name",
            Some(("co]l", true)),
            &["co]l", "id"],
            100,
            101,
        )
        .unwrap();
        assert_eq!(sql, "SELECT * FROM [db]]o].[t.name] ORDER BY [co]]l] DESC, [id] OFFSET 100 ROWS FETCH NEXT 101 ROWS ONLY");
        assert!(primary_key_query("O'Brien", "abc]").contains("OBJECT_ID(N'[O''Brien].[abc]]]')"));
        assert!(sql_page("dbo", "v", None, &[], 0, 10)
            .unwrap()
            .contains("ORDER BY (SELECT NULL)"));
    }

    #[test]
    fn cql_quotes_the_object_and_never_sorts_an_incomplete_page() {
        let sql = cql_page("Ks", "A\"B", None).unwrap();
        assert_eq!(sql, r#"SELECT * FROM "Ks"."A""B""#);
        assert!(cql_page("ks", "t", Some(("id", false))).is_err());
    }

    #[test]
    fn catalog_keeps_empty_keyspaces_and_base_table_metadata() {
        let mut catalog = Catalog::default();
        catalog
            .add(
                result(&[&["system"], &["z"], &["empty"]]),
                Objects::Keyspaces,
            )
            .unwrap();
        catalog
            .add(result(&[&["z", "mv", "events"]]), Objects::Views)
            .unwrap();
        let catalog = catalog.finish();
        assert_eq!(catalog.databases[0].name, "empty");
        assert_eq!(
            catalog.databases[1].materialized_views[0].target.as_deref(),
            Some("z.events")
        );
        assert!(catalog.databases[2].system);
    }

    #[test]
    fn cql_keys_use_declared_positions_not_column_name_order() {
        let columns = result(&[
            &["a", "int", "partition_key", "1", "none"],
            &["b", "timestamp", "clustering", "0", "desc"],
            &["d", "text", "static", "-1", "none"],
            &["z", "uuid", "partition_key", "0", "none"],
        ]);
        let shape = cql_structure(columns, Rows::default()).unwrap();
        assert_eq!(shape.partition_by.as_deref(), Some(r#""z", "a""#));
        assert_eq!(shape.sorting_key, [r#""b" DESC"#]);
        assert_eq!(shape.columns[3].type_name, "text STATIC");
    }

    #[test]
    fn sql_structure_distinguishes_key_and_included_columns() {
        let mut columns = result(&[&["id", "int NOT NULL"], &["label", "nvarchar(max)"]]);
        columns.additional = vec![
            result(&[
                &[
                    "pk",
                    "CLUSTERED",
                    "1",
                    "1",
                    "id",
                    "0",
                    "0",
                    "0",
                    "0",
                    "0",
                    "0",
                    "0",
                ],
                &[
                    "labels",
                    "NONCLUSTERED",
                    "0",
                    "0",
                    "label",
                    "1",
                    "0",
                    "1",
                    "0",
                    "0",
                    "0",
                    "0",
                ],
                &[
                    "labels",
                    "NONCLUSTERED",
                    "0",
                    "0",
                    "id",
                    "0",
                    "1",
                    "1",
                    "0",
                    "0",
                    "0",
                    "0",
                ],
            ]),
            result(&[&["positive", "([id] > 0)", "0", "0", "0"]]),
            result(&[&["USER_TABLE"]]),
        ];
        let shape = sql_structure(columns).unwrap();
        assert_eq!(shape.sorting_key, ["id"]);
        assert!(shape.columns[0].in_sorting_key);
        assert_eq!(
            shape.skip_indexes[1].expression,
            "[label] DESC INCLUDE ([id])"
        );
        assert_eq!(shape.constraints[0].0, "positive");
        assert!(shape.sql_checks["positive"].trusted);
        assert!(shape.sql_indexes["labels"].filtered);
        assert_eq!(shape.sql_indexes["labels"].keys, [("label".into(), true)]);
        assert_eq!(shape.sql_indexes["labels"].include, ["id"]);
    }
}
