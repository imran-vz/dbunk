//! Cell edits, row inserts, row deletes, and bulk imports.

use std::io::Cursor;
use std::time::Instant;

use futures_util::SinkExt;
use tokio_postgres::Transaction;

use crate::{
    quote_double, CellEdit, CellEditKeyValue, CommitCellEditsResult, DeleteRowsResult,
    ImportRowsResult, InsertRowResult, StoredConnection,
};

use super::query::{database_error, write_session};
use crate::query_session::postgres::TextParameter;

// ---------------------------------------------------------------------------
// Pure SQL builders
// ---------------------------------------------------------------------------

fn build_update(
    schema: &str,
    table: &str,
    set: &[CellEditKeyValue],
    identity: &[CellEditKeyValue],
) -> (String, Vec<Option<String>>) {
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let mut params: Vec<Option<String>> = Vec::with_capacity(set.len() + identity.len());
    let set_clause: Vec<String> = set
        .iter()
        .enumerate()
        .map(|(i, kv)| {
            params.push(kv.value.clone());
            format!("{} = ${}", quote_double(&kv.column), i + 1)
        })
        .collect();
    let where_clause: Vec<String> = identity
        .iter()
        .map(|kv| {
            params.push(kv.value.clone());
            if kv.value.is_none() {
                params.pop();
                format!("{} IS NULL", quote_double(&kv.column))
            } else {
                format!("{} = ${}", quote_double(&kv.column), params.len())
            }
        })
        .collect();
    let sql = format!(
        "UPDATE {} SET {} WHERE {}",
        qualified,
        set_clause.join(", "),
        where_clause.join(" AND ")
    );
    (sql, params)
}

fn build_insert(
    schema: &str,
    table: &str,
    values: &[CellEditKeyValue],
) -> (String, Vec<Option<String>>) {
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let mut params: Vec<Option<String>> = Vec::with_capacity(values.len());
    let column_list: Vec<String> = values.iter().map(|kv| quote_double(&kv.column)).collect();
    let placeholders: Vec<String> = values
        .iter()
        .enumerate()
        .map(|(i, kv)| {
            params.push(kv.value.clone());
            format!("${}", i + 1)
        })
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        qualified,
        column_list.join(", "),
        placeholders.join(", ")
    );
    (sql, params)
}

/// Keep the same batch bound for both imported and generated rows. PostgreSQL
/// encodes the number of bind parameters in two bytes.
pub(crate) fn batch_limit(width: usize) -> Result<usize, String> {
    if width == 0 || width > 60_000 {
        return Err("Expected 1 to 60000 mapped columns".to_owned());
    }
    Ok((60_000 / width).min(500))
}

fn build_bulk_insert(
    schema: &str,
    table: &str,
    columns: &[String],
    row_count: usize,
    override_identity: bool,
) -> String {
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let column_list = columns
        .iter()
        .map(|column| quote_double(column))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!("INSERT INTO {qualified} ({column_list})");
    if override_identity {
        sql.push_str(" OVERRIDING SYSTEM VALUE");
    }
    sql.push_str(" VALUES ");
    for row in 0..row_count {
        if row != 0 {
            sql.push_str(", ");
        }
        sql.push('(');
        for column in 0..columns.len() {
            if column != 0 {
                sql.push_str(", ");
            }
            sql.push('$');
            sql.push_str(&(row * columns.len() + column + 1).to_string());
        }
        sql.push(')');
    }
    sql
}

pub(crate) async fn insert_batch(
    tx: &Transaction<'_>,
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Vec<Option<String>>],
    override_identity: bool,
) -> Result<u64, String> {
    if rows.iter().any(|row| row.len() != columns.len()) {
        return Err("Row width does not match the mapped columns".to_owned());
    }
    let sql = build_bulk_insert(schema, table, columns, rows.len(), override_identity);
    // PostgreSQL infers each parameter's destination type from INSERT.
    // Bind text directly without interpolating catalog type names in SQL.
    let values = rows.iter().flatten().map(TextParameter).collect::<Vec<_>>();
    tx.execute_raw(&sql, values).await.map_err(database_error)
}

fn copy_record(row: &[Option<String>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, value) in row.iter().enumerate() {
        if index != 0 {
            bytes.push(b',');
        }
        if let Some(text) = value {
            bytes.push(b'"');
            for byte in text.bytes() {
                if byte == b'"' {
                    bytes.push(b'"');
                }
                bytes.push(byte);
            }
            bytes.push(b'"');
        } else {
            bytes.extend_from_slice(b"\\N");
        }
    }
    bytes.push(b'\n');
    bytes
}

fn build_delete(
    schema: &str,
    table: &str,
    identity: &[CellEditKeyValue],
) -> (String, Vec<Option<String>>) {
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let mut params: Vec<Option<String>> = Vec::with_capacity(identity.len());
    let where_clause: Vec<String> = identity
        .iter()
        .map(|kv| {
            if kv.value.is_none() {
                format!("{} IS NULL", quote_double(&kv.column))
            } else {
                params.push(kv.value.clone());
                format!("{} = ${}", quote_double(&kv.column), params.len())
            }
        })
        .collect();
    let sql = format!(
        "DELETE FROM {} WHERE {}",
        qualified,
        where_clause.join(" AND ")
    );
    (sql, params)
}

// ---------------------------------------------------------------------------
// Public mutation operations
// ---------------------------------------------------------------------------

// The transaction owns the entire operation. Dropping it before commit
// rolls back the batch, including a non-unique or stale identity match.
async fn edit_one(
    tx: &Transaction<'_>,
    (sql, values): (String, Vec<Option<String>>),
) -> Result<(), String> {
    let count = tx
        .execute_raw(&sql, values.iter().map(TextParameter))
        .await
        .map_err(database_error)?;
    match count {
        1 => Ok(()),
        0 => Err("Row not found. Refresh and try again".to_owned()),
        _ => Err("The row identity matched more than one row".to_owned()),
    }
}

pub(crate) async fn commit(tx: Transaction<'_>) -> Result<(), String> {
    tx.commit().await.map_err(|error| {
        if error.as_db_error().is_none() {
            "Could not confirm the PostgreSQL commit. Check the table before retrying".to_owned()
        } else {
            database_error(error)
        }
    })
}

pub async fn commit_cell_edits(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    edits: &[CellEdit],
) -> Result<CommitCellEditsResult, String> {
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .transaction()
        .await
        .map_err(database_error)?;
    let start = Instant::now();

    for edit in edits {
        if edit.set.is_empty() {
            return Err("edit has no SET columns".to_string());
        }
        if edit.identity.is_empty() {
            return Err("edit has no identity columns".to_string());
        }
        edit_one(&tx, build_update(schema, table, &edit.set, &edit.identity)).await?;
    }

    commit(tx).await?;
    conn.close().await;

    Ok(CommitCellEditsResult {
        rows_affected: edits.len() as u64,
        runtime_ms: start.elapsed().as_millis() as u64,
        state: "committed".to_string(),
        database: String::new(),
        table: String::new(),
        mutation_ids: Vec::new(),
    })
}

pub async fn insert_row(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    values: &[CellEditKeyValue],
) -> Result<InsertRowResult, String> {
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .transaction()
        .await
        .map_err(database_error)?;
    let start = Instant::now();

    let (sql, params) = build_insert(schema, table, values);
    let rows_affected = tx
        .execute_raw(&sql, params.iter().map(TextParameter))
        .await
        .map_err(database_error)?;

    commit(tx).await?;
    conn.close().await;

    Ok(InsertRowResult {
        rows_affected,
        runtime_ms: start.elapsed().as_millis() as u64,
    })
}

pub async fn import_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Result<ImportRowsResult, String> {
    if columns.is_empty() {
        return Err("import has no mapped columns".to_string());
    }
    if rows.is_empty() {
        return Ok(ImportRowsResult {
            runtime_ms: 0,
            rows_affected: 0,
        });
    }
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .transaction()
        .await
        .map_err(database_error)?;
    let start = Instant::now();
    let mut rows_affected = 0;
    for chunk in rows.chunks(batch_limit(columns.len())?) {
        rows_affected += insert_batch(&tx, schema, table, columns, chunk, false).await?;
    }
    commit(tx).await?;
    conn.close().await;
    Ok(ImportRowsResult {
        runtime_ms: start.elapsed().as_millis() as u64,
        rows_affected,
    })
}

pub async fn copy_import_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Result<ImportRowsResult, String> {
    if columns.is_empty() {
        return Err("import has no mapped columns".to_string());
    }
    if rows.is_empty() {
        return Ok(ImportRowsResult {
            runtime_ms: 0,
            rows_affected: 0,
        });
    }
    if rows.iter().any(|row| row.len() != columns.len()) {
        return Err("Row width does not match the mapped columns".to_owned());
    }
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .transaction()
        .await
        .map_err(database_error)?;
    let start = Instant::now();
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let column_list = columns
        .iter()
        .map(|column| quote_double(column))
        .collect::<Vec<_>>()
        .join(", ");
    let statement =
        format!(r"COPY {qualified} ({column_list}) FROM STDIN WITH (FORMAT csv, NULL E'\\N')");
    let rows_affected = {
        let copy = tx.copy_in(&statement).await.map_err(database_error)?;
        tokio::pin!(copy);
        // Feed complete CSV records with backpressure. The sink coalesces
        // small records, and a failed stream never reaches COMMIT.
        for row in rows {
            copy.as_mut()
                .feed(Cursor::new(copy_record(row)))
                .await
                .map_err(database_error)?;
        }
        copy.as_mut().finish().await.map_err(database_error)?
    };
    commit(tx).await?;
    conn.close().await;
    Ok(ImportRowsResult {
        runtime_ms: start.elapsed().as_millis() as u64,
        rows_affected,
    })
}

pub async fn delete_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    rows: &[Vec<CellEditKeyValue>],
) -> Result<DeleteRowsResult, String> {
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .transaction()
        .await
        .map_err(database_error)?;
    let start = Instant::now();

    for identity in rows {
        if identity.is_empty() {
            return Err("missing identity".to_string());
        }
        edit_one(&tx, build_delete(schema, table, identity)).await?;
    }

    commit(tx).await?;
    conn.close().await;

    Ok(DeleteRowsResult {
        rows_affected: rows.len() as u64,
        runtime_ms: start.elapsed().as_millis() as u64,
        state: "committed".to_string(),
        database: String::new(),
        table: String::new(),
        mutation_ids: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(column: &str, value: Option<&str>) -> CellEditKeyValue {
        CellEditKeyValue {
            column: column.to_string(),
            value: value.map(str::to_string),
        }
    }

    #[test]
    fn copy_keeps_null_text_empty_strings_and_multiline_cells_distinct() {
        let row = [
            None,
            Some(r"\N".into()),
            Some(String::new()),
            Some("quoted \"text\",\r\n雪".into()),
        ];
        assert_eq!(
            copy_record(&row),
            "\\N,\"\\N\",\"\",\"quoted \"\"text\"\",\r\n雪\"\n".as_bytes()
        );
    }

    #[test]
    fn wide_imports_fit_the_bind_limit_and_keep_row_order() {
        assert!(batch_limit(0).is_err());
        assert!(batch_limit(1_600).unwrap() * 1_600 <= 65_535);
        let sql = build_bulk_insert("public", "order", &["id".into(), "a\"b".into()], 2, false);
        assert_eq!(
            sql,
            r#"INSERT INTO "public"."order" ("id", "a""b") VALUES ($1, $2), ($3, $4)"#
        );
    }

    #[tokio::test]
    async fn malformed_copy_rows_fail_before_opening_a_session() {
        let connection =
            crate::app::test_postgres_connection("copy", crate::SafeMode::Protected, true);
        let message = copy_import_rows(
            &connection,
            "public",
            "items",
            &["id".into()],
            &[vec![Some("42".into()), Some("extra".into())]],
        )
        .await
        .unwrap_err();
        assert!(message.contains("width"));
    }

    #[test]
    fn update_emits_set_then_where_with_aligned_params() {
        let set = vec![kv("name", Some("Alice")), kv("email", Some("a@b.c"))];
        let identity = vec![kv("id", Some("42"))];
        let (sql, params) = build_update("public", "users", &set, &identity);
        assert_eq!(
            sql,
            r#"UPDATE "public"."users" SET "name" = $1, "email" = $2 WHERE "id" = $3"#
        );
        assert_eq!(
            params,
            vec![
                Some("Alice".into()),
                Some("a@b.c".into()),
                Some("42".into())
            ]
        );
    }

    #[test]
    fn update_binds_none_for_set_null_value() {
        let set = vec![kv("name", None)];
        let identity = vec![kv("id", Some("42"))];
        let (sql, params) = build_update("public", "users", &set, &identity);
        assert_eq!(
            sql,
            r#"UPDATE "public"."users" SET "name" = $1 WHERE "id" = $2"#
        );
        assert_eq!(params, vec![None, Some("42".into())]);
    }

    #[test]
    fn update_renders_null_identity_as_is_null_and_skips_param() {
        let set = vec![kv("name", Some("Alice"))];
        let identity = vec![kv("deleted_at", None)];
        let (sql, params) = build_update("public", "users", &set, &identity);
        assert_eq!(
            sql,
            r#"UPDATE "public"."users" SET "name" = $1 WHERE "deleted_at" IS NULL"#
        );
        assert_eq!(params, vec![Some("Alice".into())]);
    }

    #[test]
    fn update_keeps_param_indices_when_identity_mixes_null_and_value() {
        let set = vec![kv("a", Some("1")), kv("b", Some("2"))];
        let identity = vec![kv("nulled", None), kv("real", Some("x"))];
        let (sql, params) = build_update("public", "t", &set, &identity);
        assert_eq!(
            sql,
            r#"UPDATE "public"."t" SET "a" = $1, "b" = $2 WHERE "nulled" IS NULL AND "real" = $3"#
        );
        assert_eq!(
            params,
            vec![Some("1".into()), Some("2".into()), Some("x".into())]
        );
    }

    #[test]
    fn update_quotes_identifiers_with_embedded_quotes() {
        let set = vec![kv(r#"weird"col"#, Some("v"))];
        let identity = vec![kv("id", Some("1"))];
        let (sql, _) = build_update(r#"my"schema"#, r#"my"table"#, &set, &identity);
        assert_eq!(
            sql,
            r#"UPDATE "my""schema"."my""table" SET "weird""col" = $1 WHERE "id" = $2"#
        );
    }

    #[test]
    fn insert_emits_columns_in_order_with_aligned_placeholders() {
        let values = vec![kv("name", Some("Alice")), kv("email", Some("a@b.c"))];
        let (sql, params) = build_insert("public", "users", &values);
        assert_eq!(
            sql,
            r#"INSERT INTO "public"."users" ("name", "email") VALUES ($1, $2)"#
        );
        assert_eq!(params, vec![Some("Alice".into()), Some("a@b.c".into())]);
    }

    #[test]
    fn insert_binds_none_for_null_columns() {
        let values = vec![kv("name", Some("Alice")), kv("middle_name", None)];
        let (sql, params) = build_insert("public", "users", &values);
        assert_eq!(
            sql,
            r#"INSERT INTO "public"."users" ("name", "middle_name") VALUES ($1, $2)"#
        );
        assert_eq!(params, vec![Some("Alice".into()), None]);
    }

    #[test]
    fn insert_quotes_identifiers_with_embedded_quotes() {
        let values = vec![kv(r#"col"name"#, Some("v"))];
        let (sql, _) = build_insert(r#"my"schema"#, r#"my"table"#, &values);
        assert_eq!(
            sql,
            r#"INSERT INTO "my""schema"."my""table" ("col""name") VALUES ($1)"#
        );
    }

    #[test]
    fn delete_emits_where_clause_with_aligned_params() {
        let identity = vec![kv("id", Some("42"))];
        let (sql, params) = build_delete("public", "users", &identity);
        assert_eq!(sql, r#"DELETE FROM "public"."users" WHERE "id" = $1"#);
        assert_eq!(params, vec![Some("42".into())]);
    }

    #[test]
    fn delete_supports_composite_identity() {
        let identity = vec![kv("a", Some("1")), kv("b", Some("2"))];
        let (sql, params) = build_delete("public", "t", &identity);
        assert_eq!(
            sql,
            r#"DELETE FROM "public"."t" WHERE "a" = $1 AND "b" = $2"#
        );
        assert_eq!(params, vec![Some("1".into()), Some("2".into())]);
    }

    #[test]
    fn delete_renders_null_identity_as_is_null_and_skips_param() {
        let identity = vec![kv("deleted_at", None), kv("id", Some("42"))];
        let (sql, params) = build_delete("public", "t", &identity);
        assert_eq!(
            sql,
            r#"DELETE FROM "public"."t" WHERE "deleted_at" IS NULL AND "id" = $1"#
        );
        assert_eq!(params, vec![Some("42".into())]);
    }

    #[test]
    fn delete_quotes_identifiers_with_embedded_quotes() {
        let identity = vec![kv(r#"odd"col"#, Some("1"))];
        let (sql, _) = build_delete(r#"my"schema"#, r#"my"table"#, &identity);
        assert_eq!(
            sql,
            r#"DELETE FROM "my""schema"."my""table" WHERE "odd""col" = $1"#
        );
    }
}
