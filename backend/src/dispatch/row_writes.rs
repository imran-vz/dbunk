//! Transactional writes on one private SQLx connection. No statement is
//! replayed on a fresh connection, even if the commit reply is lost.
use super::relational::sqlx_connect;
use crate::{
    qualified_table_name, quote_backtick, quote_double, CellEdit, CellEditKeyValue,
    CommitCellEditsResult, DatabaseEngine, DeleteRowsResult, ImportRowsResult, InsertRowResult,
    StoredConnection,
};
use sqlx::{Any, AnyConnection, Executor, Row};
use std::collections::HashSet;
use std::time::Instant;

fn db_error(error: sqlx::Error) -> String {
    error.to_string()
}

fn quoted(engine: &DatabaseEngine, name: &str) -> String {
    match engine {
        DatabaseEngine::MySQL => quote_backtick(name),
        _ => quote_double(name),
    }
}

fn columns<'a>(
    engine: &DatabaseEngine,
    names: impl Iterator<Item = &'a str>,
) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for name in names {
        if name.is_empty() || name.contains('\0') || !seen.insert(name.to_ascii_lowercase()) {
            return Err("Expected distinct, nonempty column names".into());
        }
        result.push(quoted(engine, name));
    }
    if result.is_empty() {
        return Err("At least one column is required".into());
    }
    Ok(result)
}

fn target(engine: &DatabaseEngine, schema: &str, table: &str) -> String {
    let schema = match engine {
        DatabaseEngine::SQLite if schema.is_empty() => "main",
        _ => schema,
    };
    qualified_table_name(engine, schema, table)
}

async fn mysql_begin(conn: &mut AnyConnection, schema: &str, table: &str) -> Result<(), String> {
    let safe = sqlx::query(
        "SELECT 1 WHERE @@GLOBAL.read_only = 0
          AND @@SESSION.foreign_key_checks = 1 AND @@SESSION.unique_checks = 1
          AND (FIND_IN_SET('STRICT_TRANS_TABLES', @@SESSION.sql_mode)
            OR FIND_IN_SET('STRICT_ALL_TABLES', @@SESSION.sql_mode))",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?;
    if safe.is_none() {
        return Err("MySQL writes require a writable server, strict SQL mode, foreign key and unique checks".into());
    }
    // Lock the table definition before checking its engine. A temporary
    // table can shadow an identically named InnoDB table in the catalog.
    conn.execute("START TRANSACTION").await.map_err(db_error)?;
    let name = target(&DatabaseEngine::MySQL, schema, table);
    conn.execute(format!("SELECT 1 FROM {name} LIMIT 0").as_str())
        .await
        .map_err(db_error)?;
    let create = conn
        .fetch_one(format!("SHOW CREATE TABLE {name}").as_str())
        .await
        .map_err(db_error)?;
    let permanent = create
        .try_get::<&str, _>(1)
        .is_ok_and(|ddl| ddl.starts_with("CREATE TABLE "))
        || create
            .try_get::<&[u8], _>(1)
            .is_ok_and(|ddl| ddl.starts_with(b"CREATE TABLE "));
    let found = sqlx::query(
        "SELECT 1 FROM information_schema.TABLES
          WHERE CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)
            AND CAST(TABLE_NAME AS BINARY) = CAST(? AS BINARY)
            AND TABLE_TYPE = 'BASE TABLE' AND ENGINE = 'InnoDB'",
    )
    .bind(schema)
    .bind(table)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?;
    if !permanent || found.is_none() {
        return Err("MySQL writes require an InnoDB base table".into());
    }
    Ok(())
}

/// The returned connection owns a transaction until commit or drop. It
/// never returns to a pool where another request could inherit this work.
pub(super) async fn begin_write(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<AnyConnection, String> {
    if connection.policy().read_only {
        return Err("This connection is read-only".into());
    }
    if table.is_empty() || table.contains('\0') || schema.contains('\0') {
        return Err("Invalid write target".into());
    }
    match connection.engine() {
        DatabaseEngine::SQLite => {
            if !schema.is_empty() && !schema.eq_ignore_ascii_case("main") {
                return Err("Use the native SQLite session for attached databases".into());
            }
            let mut conn = sqlx_connect(connection).await?;
            conn.execute("BEGIN IMMEDIATE").await.map_err(db_error)?;
            let found = sqlx::query(
                "SELECT 1 FROM pragma_table_list()
                 WHERE schema='main' AND type='table' AND name=? COLLATE NOCASE
                   AND lower(substr(name,1,7)) <> 'sqlite_'",
            )
            .bind(table)
            .fetch_optional(&mut conn)
            .await
            .map_err(db_error)?;
            if found.is_none() {
                return Err("SQLite writes require an ordinary table".into());
            }
            Ok(conn)
        }
        DatabaseEngine::MySQL => {
            let schema = if schema.is_empty() {
                connection.database()
            } else {
                schema
            };
            if schema.is_empty() || schema.contains('\0') {
                return Err("A MySQL database is required".into());
            }
            let mut conn = sqlx_connect(connection).await?;
            mysql_begin(&mut conn, schema, table).await?;
            Ok(conn)
        }
        _ => Err("Expected a MySQL or SQLite connection".into()),
    }
}

pub(super) async fn commit(mut conn: AnyConnection) -> Result<(), String> {
    conn.execute("COMMIT").await.map_err(|error| match error {
        sqlx::Error::Database(error) => error.message().to_owned(),
        _ => "Commit could not be confirmed. Check the table before retrying".to_owned(),
    })?;
    Ok(())
}

// Even strict sessions can warn about a lossy conversion. Inspect the
// diagnostics immediately, before another table access can clear them.
async fn check_warnings(conn: &mut AnyConnection) -> Result<(), String> {
    if conn
        .fetch_optional("SELECT 1 WHERE @@warning_count > 0")
        .await
        .map_err(db_error)?
        .is_some()
    {
        return Err("MySQL reported a warning. Check the column types and limits".into());
    }
    Ok(())
}

pub(super) async fn insert_batch(
    conn: &mut AnyConnection,
    engine: &DatabaseEngine,
    schema: &str,
    table: &str,
    names: &[String],
    rows: &[Vec<Option<String>>],
) -> Result<u64, String> {
    let (verb, limit) = match engine {
        DatabaseEngine::MySQL => ("INSERT", 60_000),
        // Override table-level ON CONFLICT REPLACE and IGNORE. An import
        // must never silently delete another row or skip an invalid one.
        DatabaseEngine::SQLite => ("INSERT OR ABORT", 900),
        _ => return Err("Expected a MySQL or SQLite connection".into()),
    };
    let fields = columns(engine, names.iter().map(String::as_str))?;
    if rows.iter().any(|row| row.len() != fields.len()) {
        return Err("Row width does not match the mapped columns".into());
    }
    let target = target(engine, schema, table);
    let prefix = format!("{verb} INTO {target} ({}) VALUES ", fields.join(", "));
    let tuple = format!("({})", vec!["?"; fields.len()].join(", "));
    let mut total = 0;
    for batch in rows.chunks((limit / fields.len()).clamp(1, 500)) {
        let sql = format!("{prefix}{}", vec![tuple.as_str(); batch.len()].join(", "));
        let mut query = sqlx::query::<Any>(&sql);
        for value in batch.iter().flatten() {
            query = query.bind(value.as_deref());
        }
        let inserted = query
            .execute(&mut *conn)
            .await
            .map_err(db_error)?
            .rows_affected();
        if *engine == DatabaseEngine::MySQL {
            check_warnings(conn).await?;
        }
        if inserted != batch.len() as u64 {
            return Err("The database did not insert every requested row".into());
        }
        total += inserted;
    }
    Ok(total)
}

pub(super) async fn import_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Result<ImportRowsResult, String> {
    if rows.is_empty() {
        return Ok(ImportRowsResult {
            rows_affected: 0,
            runtime_ms: 0,
        });
    }
    let start = Instant::now();
    let mut conn = begin_write(connection, schema, table).await?;
    let rows_affected = insert_batch(
        &mut conn,
        &connection.engine(),
        schema,
        table,
        columns,
        rows,
    )
    .await?;
    commit(conn).await?;
    Ok(ImportRowsResult {
        rows_affected,
        runtime_ms: start.elapsed().as_millis() as u64,
    })
}

pub(super) async fn insert_row(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    values: &[CellEditKeyValue],
) -> Result<InsertRowResult, String> {
    let columns = values.iter().map(|v| v.column.clone()).collect::<Vec<_>>();
    let row = values.iter().map(|v| v.value.clone()).collect();
    let result = import_rows(connection, schema, table, &columns, &[row]).await?;
    Ok(InsertRowResult {
        rows_affected: result.rows_affected,
        runtime_ms: result.runtime_ms,
    })
}

/// A delete has no SET list. Lock and count matches before the statement:
/// MySQL can report zero changed rows for an update to the existing value.
async fn change_one(
    conn: &mut AnyConnection,
    engine: &DatabaseEngine,
    schema: &str,
    table: &str,
    identity: &[CellEditKeyValue],
    set: Option<&[CellEditKeyValue]>,
) -> Result<(), String> {
    let fields = columns(engine, identity.iter().map(|v| v.column.as_str()))?;
    let relation = target(engine, schema, table);
    let qualifier = quoted(engine, table);
    // Qualify each column so SQLite cannot interpret a missing column as
    // a double-quoted string literal.
    let mysql = *engine == DatabaseEngine::MySQL;
    let mut params = Vec::new();
    let predicate = fields
        .iter()
        .zip(identity)
        .map(|(name, value)| {
            let column = format!("{qualifier}.{name}");
            let Some(text) = value.value.as_deref() else {
                return format!("{column} IS NULL");
            };
            params.push(text);
            if mysql {
                // Preserve the indexed lookup, then reject an inexact match
                // from a case-insensitive collation or numeric coercion.
                params.push(text);
                format!("{column} = ? AND CAST(CONVERT({column} USING utf8mb4) AS BINARY) = CAST(? AS BINARY)")
            } else {
                format!("{column} COLLATE BINARY = ?")
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let lock = if mysql { " FOR UPDATE" } else { "" };
    let check = format!("SELECT 1 FROM {relation} WHERE {predicate} LIMIT 2{lock}");
    let mut query = sqlx::query::<Any>(&check);
    for &value in &params {
        query = query.bind(value);
    }
    match query.fetch_all(&mut *conn).await.map_err(db_error)?.len() {
        0 => return Err("The row no longer matches. Refresh before editing".into()),
        1 => (),
        _ => return Err("The row identity matched multiple rows".into()),
    }
    let sql = if let Some(values) = set {
        let assignments = columns(engine, values.iter().map(|v| v.column.as_str()))?
            .into_iter()
            .map(|name| format!("{name} = ?"))
            .collect::<Vec<_>>()
            .join(", ");
        let verb = if mysql { "UPDATE" } else { "UPDATE OR ABORT" };
        format!("{verb} {relation} SET {assignments} WHERE {predicate}")
    } else {
        format!("DELETE FROM {relation} WHERE {predicate}")
    };
    let mut query = sqlx::query::<Any>(&sql);
    for value in set.unwrap_or_default() {
        query = query.bind(value.value.as_deref());
    }
    for value in params {
        query = query.bind(value);
    }
    let affected = query
        .execute(&mut *conn)
        .await
        .map_err(db_error)?
        .rows_affected();
    if mysql {
        check_warnings(conn).await?;
    }
    if affected != 1 && !(mysql && set.is_some() && affected == 0) {
        return Err("The database did not change exactly one row".into());
    }
    Ok(())
}

pub(super) async fn commit_cell_edits(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    edits: &[CellEdit],
) -> Result<CommitCellEditsResult, String> {
    let start = Instant::now();
    let mut conn = begin_write(connection, schema, table).await?;
    for edit in edits {
        change_one(
            &mut conn,
            &connection.engine(),
            schema,
            table,
            &edit.identity,
            Some(&edit.set),
        )
        .await?;
    }
    commit(conn).await?;
    Ok(CommitCellEditsResult {
        rows_affected: edits.len() as u64,
        runtime_ms: start.elapsed().as_millis() as u64,
        state: "committed".into(),
        database: String::new(),
        table: String::new(),
        mutation_ids: Vec::new(),
    })
}

pub(super) async fn delete_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    rows: &[Vec<CellEditKeyValue>],
) -> Result<DeleteRowsResult, String> {
    let start = Instant::now();
    let mut conn = begin_write(connection, schema, table).await?;
    for identity in rows {
        change_one(
            &mut conn,
            &connection.engine(),
            schema,
            table,
            identity,
            None,
        )
        .await?;
    }
    commit(conn).await?;
    Ok(DeleteRowsResult {
        rows_affected: rows.len() as u64,
        runtime_ms: start.elapsed().as_millis() as u64,
        state: "committed".into(),
        database: String::new(),
        table: String::new(),
        mutation_ids: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "t\"x";

    async fn fixture() -> (tempfile::NamedTempFile, StoredConnection) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = StoredConnection::SQLite(crate::SqliteStoredConnection {
            options: Default::default(),
            organization: Default::default(),
            id: "row-write-test".into(),
            name: "SQLite".into(),
            database: file.path().to_str().unwrap().to_owned(),
            host: String::new(),
            port: 0,
            user: String::new(),
            password: String::new(),
            role: "read/write".into(),
            environment: Default::default(),
            safe_mode: Default::default(),
            read_only: false,
            last_activity_at: None,
        });
        let mut conn = sqlx_connect(&connection).await.unwrap();
        conn.execute(
            r#"CREATE TABLE "t""x" (id INTEGER PRIMARY KEY ON CONFLICT REPLACE, "value" TEXT COLLATE NOCASE)"#,
        )
        .await
        .unwrap();
        (file, connection)
    }

    fn kv(column: &str, value: Option<&str>) -> CellEditKeyValue {
        CellEditKeyValue {
            column: column.into(),
            value: value.map(str::to_owned),
        }
    }

    async fn values(connection: &StoredConnection) -> Vec<Option<String>> {
        let mut conn = sqlx_connect(connection).await.unwrap();
        sqlx::query_scalar(r#"SELECT "value" FROM "t""x" ORDER BY id"#)
            .fetch_all(&mut conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn sqlite_edits_and_deletes_rollback_stale_and_ambiguous_identities() {
        let (_file, connection) = fixture().await;
        let text = "one's ?; DELETE FROM t";
        for id in ["1", "2", "3"] {
            let value = (id == "1").then_some(text);
            insert_row(
                &connection,
                "",
                TABLE,
                &[kv("id", Some(id)), kv("value", value)],
            )
            .await
            .unwrap();
        }
        let edit = |identity| CellEdit {
            row_index: 0,
            identity,
            set: vec![kv("value", Some("new"))],
        };
        let stale = edit(vec![kv("value", Some(&text.to_uppercase()))]);
        assert!(commit_cell_edits(&connection, "main", TABLE, &[stale])
            .await
            .is_err());
        let edits = [
            edit(vec![kv("id", Some("1"))]),
            edit(vec![kv("value", None)]),
        ];
        assert!(commit_cell_edits(&connection, "main", TABLE, &edits)
            .await
            .is_err());
        assert_eq!(
            values(&connection).await,
            [Some(text.to_owned()), None, None]
        );
        commit_cell_edits(&connection, "main", TABLE, &edits[..1])
            .await
            .unwrap();
        let deletes = [
            vec![kv("id", Some("2")), kv("value", None)],
            vec![kv("id", Some("1")), kv("value", Some(text))],
        ];
        assert!(delete_rows(&connection, "main", TABLE, &deletes)
            .await
            .is_err());
        assert_eq!(
            values(&connection).await,
            [Some("new".to_owned()), None, None]
        );
        delete_rows(&connection, "main", TABLE, &deletes[..1])
            .await
            .unwrap();
        assert_eq!(values(&connection).await, [Some("new".to_owned()), None]);
    }

    #[tokio::test]
    async fn sqlite_import_conflict_in_last_batch_preserves_original_rows() {
        let (_file, mut connection) = fixture().await;
        insert_row(
            &connection,
            "main",
            TABLE,
            &[kv("id", Some("0")), kv("value", Some("original"))],
        )
        .await
        .unwrap();
        let rows: Vec<_> = (0..=500)
            .rev()
            .map(|i| vec![Some(i.to_string()), None])
            .collect();
        assert!(import_rows(
            &connection,
            "main",
            TABLE,
            &["id".into(), "value".into()],
            &rows
        )
        .await
        .is_err());
        assert_eq!(values(&connection).await, [Some("original".to_owned())]);
        let StoredConnection::SQLite(file) = &mut connection else {
            unreachable!()
        };
        file.read_only = true;
        let err = delete_rows(&connection, "main", TABLE, &[vec![kv("id", Some("0"))]])
            .await
            .unwrap_err();
        assert!(err.contains("read-only"));
    }
}
