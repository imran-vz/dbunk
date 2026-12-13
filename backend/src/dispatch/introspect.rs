//! Catalog queries for MySQL and SQLite. The native MySQL worker supplies
//! its pinned driver options. Legacy callers still validate their own DSN.
//! Reading catalog metadata alone does not authorize mutations.

use sqlx::{any::AnyRow, Any, AnyConnection, Connection, MySqlConnection, Row};

use crate::{
    ColumnInfo, ConstraintInfo, DatabaseEngine, ForeignKeyInfo, IndexInfo, StoredConnection,
    StructureCapabilities, TableStructure,
};

use super::relational::{row_to_strings, sqlx_connect};

// A column or a default may itself be the literal string "NULL".
type CatalogRow = Vec<Option<String>>;

fn cell(row: &[Option<String>], index: usize) -> Option<&str> {
    row.get(index)?.as_deref()
}

fn cell_owned(row: &[Option<String>], index: usize) -> String {
    cell(row, index).unwrap_or_default().to_string()
}

async fn fetch(
    conn: &mut AnyConnection,
    sql: &str,
    binds: &[&str],
) -> Result<Vec<CatalogRow>, String> {
    let mut query = sqlx::query::<Any>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    let rows = query
        .fetch_all(conn)
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows.iter().map(catalog_row_to_strings).collect())
}

fn catalog_row_to_strings(row: &AnyRow) -> CatalogRow {
    use sqlx::ValueRef;
    row_to_strings(row)
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            row.try_get_raw(index)
                .ok()
                .filter(|raw| !raw.is_null())
                .map(|_| value)
        })
        .collect()
}

pub(super) async fn fetch_table_structure(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    match connection.engine() {
        DatabaseEngine::MySQL => {
            let schema = if schema.is_empty() {
                connection.database()
            } else {
                schema
            };
            super::ensure_sqlx_drivers();
            let dsn = super::relational::sqlx_dsn(connection)?;
            let mut conn = MySqlConnection::connect(&dsn)
                .await
                .map_err(|err| err.to_string())?;
            mysql_structure(&mut conn, schema, table).await
        }
        DatabaseEngine::SQLite => {
            sqlite_structure(&mut sqlx_connect(connection).await?, table).await
        }
        other => Err(format!(
            "BUG: sqlx-Any introspection reached for {}",
            super::relational::engine_name(&other)
        )),
    }
}

// ---------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------

// All projected fields are text, including ordinals. MySQL can mark
// CAST(... AS CHAR) as a binary type for TEXT columns, so read the UTF-8
// bytes directly. The catalog decoder treats NULL separately from empty.
async fn mysql_rows(
    conn: &mut MySqlConnection,
    sql: &str,
    binds: &[&str],
) -> Result<Vec<CatalogRow>, String> {
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    let rows = query.fetch_all(conn).await.map_err(|e| e.to_string())?;
    rows.into_iter()
        .map(|row| {
            (0..row.len())
                .map(|i| {
                    row.try_get_unchecked::<Option<String>, _>(i)
                        .map_err(|_| "Invalid MySQL catalog text".to_string())
                })
                .collect()
        })
        .collect()
}

pub(crate) async fn mysql_structure(
    conn: &mut MySqlConnection,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    let column_rows = mysql_rows(
        conn,
        "SELECT CAST(column_name AS CHAR), CAST(column_type AS CHAR), \
                CAST(is_nullable AS CHAR), CAST(column_default AS CHAR), \
                CAST(extra AS CHAR), CAST(ordinal_position AS CHAR), VERSION() \
         FROM information_schema.columns \
         WHERE table_schema = ? AND table_name = ? \
         ORDER BY ordinal_position",
        &[schema, table],
    )
    .await?;
    if column_rows.is_empty() {
        return Err(format!(
            "table \"{schema}\".\"{table}\" was not found (or is not visible to this user)"
        ));
    }

    // MySQL calls hidden indexes invisible. MariaDB calls them ignored.
    // Older servers expose neither property. Only fixed expressions selected
    // here are inserted into the metadata query.
    let flags = mysql_rows(
        conn,
        "SELECT CAST(UPPER(column_name) AS CHAR) FROM information_schema.columns \
         WHERE UPPER(table_schema) = 'INFORMATION_SCHEMA' AND UPPER(table_name) = 'STATISTICS' \
         AND UPPER(column_name) IN ('IS_VISIBLE','IGNORED') LIMIT 2",
        &[],
    )
    .await;
    let visible = match flags {
        Ok(rows) if rows.iter().any(|r| cell(r, 0) == Some("IS_VISIBLE")) => "is_visible='YES'",
        Ok(rows) if rows.iter().any(|r| cell(r, 0) == Some("IGNORED")) => "ignored='NO'",
        Ok(rows) if rows.is_empty() => "TRUE",
        _ => "FALSE",
    };
    let index_rows = mysql_rows(
        conn,
        &format!(
            "SELECT CAST(index_name AS CHAR), CAST(non_unique AS CHAR), CAST(column_name AS CHAR), \
                CAST(index_type AS CHAR), CAST(CASE WHEN sub_part IS NULL AND `collation`='A' \
                AND column_name IS NOT NULL AND COALESCE(index_comment,'')='' AND {visible} \
                THEN 1 ELSE 0 END AS CHAR), CAST(seq_in_index AS CHAR) \
         FROM information_schema.statistics \
         WHERE table_schema = ? AND table_name = ? \
         ORDER BY index_name, seq_in_index LIMIT 65537"
        ),
        &[schema, table],
    )
    .await?;

    let fk_rows = mysql_rows(
        conn,
        "SELECT CAST(k.constraint_name AS CHAR), CAST(k.column_name AS CHAR), \
                CAST(k.referenced_table_schema AS CHAR), CAST(k.referenced_table_name AS CHAR), \
                CAST(k.referenced_column_name AS CHAR), CAST(r.update_rule AS CHAR), \
                CAST(r.delete_rule AS CHAR) \
         FROM information_schema.key_column_usage k \
         JOIN information_schema.referential_constraints r \
           ON r.constraint_schema = k.constraint_schema \
          AND r.constraint_name = k.constraint_name \
          AND r.table_name = k.table_name \
         WHERE k.table_schema = ? AND k.table_name = ? \
           AND k.referenced_table_name IS NOT NULL \
         ORDER BY k.constraint_name, k.ordinal_position",
        &[schema, table],
    )
    .await?;

    // CHECK constraints only exist from MySQL 8.0.16 / MariaDB 10.2 —
    // best-effort, an older server just reports none.
    let check_rows = match mysql_rows(
        conn,
        "SELECT CAST(c.constraint_name AS CHAR), CAST(c.check_clause AS CHAR), CAST(t.enforced AS CHAR) \
         FROM information_schema.check_constraints AS c JOIN information_schema.table_constraints AS t \
         ON c.constraint_schema=t.constraint_schema AND c.constraint_name=t.constraint_name \
         WHERE t.constraint_type='CHECK' AND t.table_schema=? AND t.table_name=? LIMIT 16385",
        &[schema, table],
    )
    .await {
        Ok(rows) => rows,
        Err(_) => mysql_rows(
            conn,
            "SELECT CAST(constraint_name AS CHAR), CAST(check_clause AS CHAR), 'YES' \
             FROM information_schema.check_constraints \
             WHERE constraint_schema = ? AND table_name = ? LIMIT 16385",
            &[schema, table],
        ).await.unwrap_or_default(),
    };
    if index_rows.len() > 65536 || check_rows.len() > 16384 {
        return Err("MySQL catalog exceeds the table structure limit".into());
    }

    // Primary key membership comes from the PRIMARY index, in key order.
    let primary_key_columns: Vec<String> = index_rows
        .iter()
        .filter(|row| cell(row, 0) == Some("PRIMARY"))
        .map(|row| cell_owned(row, 2))
        .collect();

    // MariaDB quotes literal defaults in COLUMN_DEFAULT. Its unquoted
    // NULL denotes SQL NULL. MySQL returns the literal without quotes.
    let maria =
        cell(&column_rows[0], 6).is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"));
    let columns: Vec<ColumnInfo> = column_rows
        .iter()
        .map(|row| {
            let name = cell_owned(row, 0);
            let extra = cell_owned(row, 4).to_ascii_lowercase();
            let declared_default = cell(row, 3)
                .filter(|v| !maria || *v != "NULL")
                .map(str::to_string);
            // MySQL keeps "this column fills itself in" in `extra`, not
            // in the default — surface it the way PostgreSQL surfaces
            // `nextval(...)` so both read the same downstream.
            let default_value = match declared_default {
                Some(value) => Some(value),
                None if extra.contains("auto_increment") => Some("AUTO_INCREMENT".to_string()),
                None => None,
            };
            let derivation_kind = if extra.contains("virtual generated") {
                Some("VIRTUAL".to_string())
            } else if extra.contains("stored generated") {
                Some("STORED".to_string())
            } else {
                None
            };
            ColumnInfo {
                is_primary_key: primary_key_columns.contains(&name),
                name,
                data_type: cell_owned(row, 1),
                nullable: cell(row, 2).unwrap_or("NO").eq_ignore_ascii_case("YES"),
                default_value,
                ordinal_position: cell(row, 5).and_then(|v| v.parse().ok()).unwrap_or(0),
                derivation_kind,
            }
        })
        .collect();

    let mut indexes: Vec<IndexInfo> = Vec::new();
    for row in &index_rows {
        let name = cell_owned(row, 0);
        let column = cell_owned(row, 2);
        match indexes.last_mut() {
            Some(index) if index.name == name => index.columns.push(column),
            _ => indexes.push(IndexInfo {
                is_unique: cell(row, 1) == Some("0"),
                is_primary: name == "PRIMARY",
                name,
                columns: vec![column],
                method: cell(row, 3).map(str::to_string),
            }),
        }
        if let Some(index) = indexes.last_mut() {
            if index.method.as_deref() == Some("BTREE")
                && (cell(row, 4) != Some("1")
                    || cell(row, 5).and_then(|s| s.parse::<usize>().ok())
                        != Some(index.columns.len())
                    || !matches!(cell(row, 1), Some("0" | "1")))
            {
                // A display-only list of names cannot recreate a prefix,
                // expression, hidden index or descending key.
                index.method = Some("BTREE (extended options)".into());
            }
        }
    }

    let mut foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
    for row in &fk_rows {
        let name = cell_owned(row, 0);
        match foreign_keys.last_mut() {
            Some(fk) if fk.name == name => {
                fk.columns.push(cell_owned(row, 1));
                fk.referenced_columns.push(cell_owned(row, 4));
            }
            _ => foreign_keys.push(ForeignKeyInfo {
                name,
                columns: vec![cell_owned(row, 1)],
                referenced_schema: cell_owned(row, 2),
                referenced_table: cell_owned(row, 3),
                referenced_columns: vec![cell_owned(row, 4)],
                on_update: cell(row, 5).map(str::to_string),
                on_delete: cell(row, 6).map(str::to_string),
            }),
        }
    }

    let constraints: Vec<ConstraintInfo> = check_rows
        .iter()
        .map(|row| ConstraintInfo {
            name: cell_owned(row, 0),
            kind: if cell(row, 2) == Some("YES") {
                "CHECK"
            } else {
                "CHECK NOT ENFORCED"
            }
            .into(),
            definition: cell_owned(row, 1),
        })
        .collect();

    Ok(assemble(
        columns,
        primary_key_columns,
        foreign_keys,
        indexes,
        constraints,
    ))
}

// ---------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------

async fn sqlite_structure(conn: &mut AnyConnection, table: &str) -> Result<TableStructure, String> {
    let column_rows = fetch(
        conn,
        "SELECT name, type, \"notnull\", dflt_value, pk, cid FROM pragma_table_info(?)",
        &[table],
    )
    .await?;
    if column_rows.is_empty() {
        return Err(format!("table \"{table}\" was not found"));
    }

    // `pk` is the 1-based position within the primary key, 0 when the
    // column isn't part of it.
    let mut key_members: Vec<(i64, String)> = column_rows
        .iter()
        .filter_map(|row| {
            let position: i64 = cell(row, 4).and_then(|v| v.parse().ok()).unwrap_or(0);
            (position > 0).then(|| (position, cell_owned(row, 0)))
        })
        .collect();
    key_members.sort_by_key(|(position, _)| *position);
    let primary_key_columns: Vec<String> = key_members.into_iter().map(|(_, name)| name).collect();

    let columns: Vec<ColumnInfo> = column_rows
        .iter()
        .map(|row| {
            let name = cell_owned(row, 0);
            ColumnInfo {
                is_primary_key: primary_key_columns.contains(&name),
                name,
                data_type: cell_owned(row, 1),
                nullable: cell(row, 2) != Some("1"),
                default_value: cell(row, 3).map(str::to_string),
                ordinal_position: cell(row, 5)
                    .and_then(|v| v.parse::<i32>().ok())
                    .map(|cid| cid + 1)
                    .unwrap_or(0),
                derivation_kind: None,
            }
        })
        .collect();

    let fk_rows = fetch(
        conn,
        "SELECT id, seq, \"table\", \"from\", \"to\", on_update, on_delete \
         FROM pragma_foreign_key_list(?) ORDER BY id, seq",
        &[table],
    )
    .await?;
    let mut foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
    for row in &fk_rows {
        let id = cell_owned(row, 0);
        let child = cell_owned(row, 3);
        // A NULL `to` means "the parent's primary key" — resolve it so
        // the seeder always has a concrete column to sample.
        let parent_table = cell_owned(row, 2);
        let parent_column = match cell(row, 4) {
            Some(column) => column.to_string(),
            None => sqlite_primary_key_column(conn, &parent_table, cell(row, 1).unwrap_or("0"))
                .await
                .unwrap_or_default(),
        };
        let name = format!("fk_{table}_{id}");
        match foreign_keys.last_mut() {
            Some(fk) if fk.name == name => {
                fk.columns.push(child);
                fk.referenced_columns.push(parent_column);
            }
            _ => foreign_keys.push(ForeignKeyInfo {
                name,
                columns: vec![child],
                referenced_schema: String::new(),
                referenced_table: parent_table,
                referenced_columns: vec![parent_column],
                on_update: cell(row, 5).map(str::to_string),
                on_delete: cell(row, 6).map(str::to_string),
            }),
        }
    }

    let index_rows = fetch(
        conn,
        "SELECT name, \"unique\", origin FROM pragma_index_list(?)",
        &[table],
    )
    .await?;
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for row in &index_rows {
        let name = cell_owned(row, 0);
        let member_rows = fetch(
            conn,
            "SELECT name FROM pragma_index_info(?) ORDER BY seqno",
            &[name.as_str()],
        )
        .await?;
        indexes.push(IndexInfo {
            columns: member_rows.iter().map(|row| cell_owned(row, 0)).collect(),
            is_unique: cell(row, 1) == Some("1"),
            // origin "pk" marks the implicit index behind a non-rowid
            // primary key.
            is_primary: cell(row, 2) == Some("pk"),
            name,
            method: None,
        });
    }

    Ok(assemble(
        columns,
        primary_key_columns,
        foreign_keys,
        indexes,
        Vec::new(),
    ))
}

/// The `seq`-th column of `table`'s primary key, for foreign keys
/// declared without an explicit parent column.
async fn sqlite_primary_key_column(
    conn: &mut AnyConnection,
    table: &str,
    seq: &str,
) -> Option<String> {
    let rows = fetch(
        conn,
        "SELECT name, pk FROM pragma_table_info(?) WHERE pk > 0 ORDER BY pk",
        &[table],
    )
    .await
    .ok()?;
    let index: usize = seq.parse().unwrap_or(0);
    rows.get(index).map(|row| cell_owned(row, 0))
}

// ---------------------------------------------------------------------------

fn assemble(
    columns: Vec<ColumnInfo>,
    primary_key_columns: Vec<String>,
    foreign_keys: Vec<ForeignKeyInfo>,
    indexes: Vec<IndexInfo>,
    constraints: Vec<ConstraintInfo>,
) -> TableStructure {
    let has_primary_key = !primary_key_columns.is_empty();
    TableStructure {
        columns,
        primary_key: has_primary_key.then_some(primary_key_columns),
        foreign_keys,
        indexes,
        constraints,
        capabilities: StructureCapabilities {
            columns: true,
            primary_key: true,
            foreign_keys: true,
            indexes: true,
            constraints: true,
            // Row mutation on these engines is still unimplemented —
            // reading the shape doesn't imply we can write through it.
            can_insert_rows: false,
            can_update_rows: false,
            can_delete_rows: false,
            can_alter_schema: false,
            uniqueness_guarantee: if has_primary_key {
                "exact".to_string()
            } else {
                "best-effort".to_string()
            },
            triggers: false,
            policies: false,
            privileges: false,
        },
        triggers: Vec::new(),
        policies: Vec::new(),
        privileges: Vec::new(),
        row_security: None,
        table_engine: None,
        partition_by: None,
        sample_by: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_postgres_structures_report_no_table_security() {
        let structure = assemble(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        assert!(!structure.capabilities.triggers);
        assert!(!structure.capabilities.policies);
        assert!(!structure.capabilities.privileges);
        assert!(structure.triggers.is_empty());
        assert!(structure.policies.is_empty());
        assert!(structure.privileges.is_empty());
        assert!(structure.row_security.is_none());
        let json = serde_json::to_value(&structure).expect("serialize");
        assert!(json.get("rowSecurity").is_none());
        assert_eq!(json["capabilities"]["triggers"], false);
    }
}
