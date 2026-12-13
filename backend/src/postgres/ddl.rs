//! DDL execution, DDL export, and materialized view refresh.

use std::collections::BTreeSet;
use std::time::Instant;

use tokio_postgres::{
    types::{ToSql, Type},
    Client, GenericClient,
};

use crate::{quote_double, ExecuteDdlResult, ExportDdlResult, StoredConnection};

use super::query::{database_error, field, session, write_session};

pub(crate) async fn export_relation_ddl(
    conn: &(impl GenericClient + Sync),
    schema: &str,
    table: &str,
) -> Result<String, String> {
    let params = &[
        (&schema as &(dyn ToSql + Sync), Type::TEXT),
        (&table, Type::TEXT),
    ];
    let relation = conn.query_typed_opt(
        r#"
        SELECT c.relkind::text AS relkind, c.relispopulated,
               pg_catalog.current_setting('server_version_num')::int AS server_version,
               CASE WHEN c.relkind IN ('v', 'm') THEN pg_catalog.pg_get_viewdef(c.oid, true) END AS view_sql,
               CASE WHEN c.relkind = 'p' THEN pg_catalog.pg_get_partkeydef(c.oid) END AS partition_key,
               CASE WHEN c.relispartition THEN pg_catalog.pg_get_expr(c.relpartbound, c.oid) END AS partition_bound,
               parent_namespace.nspname AS parent_schema,
               parent.relname AS parent_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        LEFT JOIN pg_catalog.pg_inherits inherits ON c.relispartition AND inherits.inhrelid = c.oid
        LEFT JOIN pg_catalog.pg_class parent ON parent.oid = inherits.inhparent
        LEFT JOIN pg_catalog.pg_namespace parent_namespace ON parent_namespace.oid = parent.relnamespace
        WHERE n.nspname = $1 AND c.relname = $2
          AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
        "#,
        params,
    )
    .await
    .map_err(database_error)?;
    let Some(relation) = relation else {
        return Err(format!("relation {schema}.{table} was not found"));
    };
    let relkind: String = field(&relation, "relkind")?;
    if relkind == "f" {
        return super::objects::describe_foreign_table(conn, schema, table)
            .await
            .map(|(definition, _)| definition)
            .map_err(|_| format!("Could not export foreign table {schema}.{table}"));
    }
    let partition_key: Option<String> = field(&relation, "partition_key")?;
    let partition_bound: Option<String> = field(&relation, "partition_bound")?;
    let parent_schema: Option<String> = field(&relation, "parent_schema")?;
    let parent_name: Option<String> = field(&relation, "parent_name")?;
    let partition_parent = parent_schema.zip(parent_name);
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    if relkind == "v" || relkind == "m" {
        let view_sql: String = field(&relation, "view_sql")?;
        let body = view_sql.trim_end().trim_end_matches(';');
        if relkind == "m" {
            let data = if field(&relation, "relispopulated")? {
                "WITH DATA"
            } else {
                "WITH NO DATA"
            };
            return Ok(format!(
                "CREATE MATERIALIZED VIEW {qualified} AS\n{body} {data};"
            ));
        }
        return Ok(format!("CREATE VIEW {qualified} AS\n{body};"));
    }

    // A partition inherits its columns from the parent. Only constraints
    // declared on the partition itself can appear in PARTITION OF.
    let mut definitions = Vec::new();
    if partition_parent.is_none() {
        // The parser must never see the absent catalog column on PostgreSQL 10/11.
        let generated = if field::<i32>(&relation, "server_version")? >= 120_000 {
            "a.attgenerated::text"
        } else {
            "''::text"
        };
        let sql = format!(
            r#"
        SELECT a.attname,
               pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
               a.attnotnull, a.attidentity::text AS identity_kind,
               {generated} AS generated_kind,
               pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS default_expr,
               CASE WHEN col.oid IS NOT NULL THEN pg_catalog.format('%I.%I', cn.nspname, col.collname)
               END AS collation,
               CASE WHEN seq.seqrelid IS NOT NULL THEN pg_catalog.format(
                   ' (START WITH %s INCREMENT BY %s MINVALUE %s MAXVALUE %s CACHE %s %s)',
                   seq.seqstart, seq.seqincrement, seq.seqmin, seq.seqmax, seq.seqcache,
                   CASE WHEN seq.seqcycle THEN 'CYCLE' ELSE 'NO CYCLE' END)
               END AS identity_options
        FROM pg_catalog.pg_attribute a
        JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
        LEFT JOIN pg_catalog.pg_collation col ON col.oid = a.attcollation AND a.attcollation <> t.typcollation
        LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = col.collnamespace
        LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        LEFT JOIN pg_catalog.pg_depend dep ON a.attidentity <> ''
            AND dep.refclassid = 'pg_catalog.pg_class'::regclass
            AND dep.refobjid = a.attrelid AND dep.refobjsubid = a.attnum
            AND dep.classid = 'pg_catalog.pg_class'::regclass AND dep.deptype = 'i'
        LEFT JOIN pg_catalog.pg_sequence seq ON seq.seqrelid = dep.objid
        WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped
        ORDER BY a.attnum
        "#
        );
        let columns = conn
            .query_typed(&sql, params)
            .await
            .map_err(database_error)?;

        for column in columns {
            let name: String = field(&column, "attname")?;
            let data_type: String = field(&column, "data_type")?;
            let not_null: bool = field(&column, "attnotnull")?;
            let default_expr: Option<String> = field(&column, "default_expr")?;
            let mut line = format!("  {} {}", quote_double(&name), data_type);
            if let Some(collation) = field::<Option<String>>(&column, "collation")? {
                line.push_str(" COLLATE ");
                line.push_str(&collation);
            }
            let identity: String = field(&column, "identity_kind")?;
            let generated: String = field(&column, "generated_kind")?;
            let options: Option<String> = field(&column, "identity_options")?;
            append_generation(
                &mut line,
                &identity,
                &generated,
                default_expr.as_deref(),
                options.as_deref(),
            )?;
            if not_null {
                line.push_str(" NOT NULL");
            }
            definitions.push(line);
        }
    }

    let constraints = conn
        .query_typed(
            r#"
        SELECT conname, pg_catalog.pg_get_constraintdef(con.oid, true) AS definition
        FROM pg_catalog.pg_constraint con
        JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND c.relname = $2 AND con.conislocal
          AND con.contype <> 'n' -- PostgreSQL 18 also records column NOT NULL in pg_constraint.
        ORDER BY con.contype, con.conname
        "#,
            params,
        )
        .await
        .map_err(database_error)?;
    for constraint in constraints {
        let name: String = field(&constraint, "conname")?;
        let definition: String = field(&constraint, "definition")?;
        definitions.push(format!(
            "  CONSTRAINT {} {}",
            quote_double(&name),
            definition
        ));
    }

    let mut ddl = match partition_parent {
        Some((parent_schema, parent_name)) => {
            let parent = format!(
                "{}.{}",
                quote_double(&parent_schema),
                quote_double(&parent_name)
            );
            let mut ddl = format!("CREATE TABLE {qualified} PARTITION OF {parent}");
            if !definitions.is_empty() {
                ddl.push_str(&format!(" (\n{}\n)", definitions.join(",\n")));
            }
            ddl.push(' ');
            ddl.push_str(
                partition_bound
                    .as_deref()
                    .ok_or("Missing PostgreSQL partition bound")?,
            );
            ddl
        }
        None => format!("CREATE TABLE {qualified} (\n{}\n)", definitions.join(",\n")),
    };
    if let Some(partition_key) = partition_key {
        ddl.push_str(" PARTITION BY ");
        ddl.push_str(&partition_key);
    }
    ddl.push(';');
    // Indexes attached from a partitioned parent are recorded in pg_inherits
    // and are recreated by the parent's index, not by the partition.
    let indexes = conn
        .query_typed(
            r#"
        SELECT i.indexdef
        FROM pg_catalog.pg_indexes i
        JOIN pg_catalog.pg_class idx ON idx.relname = i.indexname
        JOIN pg_catalog.pg_namespace ns ON ns.nspname = i.schemaname AND ns.oid = idx.relnamespace
        WHERE i.schemaname = $1 AND i.tablename = $2
          AND NOT EXISTS (
            SELECT 1 FROM pg_catalog.pg_constraint con
            WHERE con.conindid = idx.oid AND con.contype IN ('p', 'u', 'x')
          )
          AND NOT EXISTS (
            SELECT 1 FROM pg_catalog.pg_inherits inherited WHERE inherited.inhrelid = idx.oid
          )
        ORDER BY i.indexname
        "#,
            params,
        )
        .await
        .map_err(database_error)?;
    for index in indexes {
        ddl.push('\n');
        let definition: String = field(&index, "indexdef")?;
        ddl.push_str(definition.trim_end_matches(';'));
        ddl.push(';');
    }
    Ok(ddl)
}

// PostgreSQL stores generated expressions and ordinary defaults in
// pg_attrdef, but their CREATE TABLE clauses have different semantics.
fn append_generation(
    column: &mut String,
    identity: &str,
    generated: &str,
    expression: Option<&str>,
    identity_options: Option<&str>,
) -> Result<(), String> {
    match (identity, generated, expression, identity_options) {
        ("a" | "d", "", None, Some(options)) => {
            column.push_str(if identity == "a" {
                " GENERATED ALWAYS AS IDENTITY"
            } else {
                " GENERATED BY DEFAULT AS IDENTITY"
            });
            column.push_str(options);
        }
        ("", "s" | "v", Some(sql), None) => {
            column.push_str(" GENERATED ALWAYS AS (");
            column.push_str(sql);
            column.push_str(if generated == "s" {
                ") STORED"
            } else {
                ") VIRTUAL"
            });
        }
        ("", "", Some(sql), None) => {
            column.push_str(" DEFAULT ");
            column.push_str(sql);
        }
        ("", "", None, None) => (),
        _ => return Err("Unsupported PostgreSQL column generation metadata".into()),
    }
    Ok(())
}

async fn relation_names(
    conn: &Client,
    schema: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    conn.query_typed(
        r#"
        SELECT n.nspname, c.relname
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND ($1::text IS NULL OR n.nspname = $1)
          AND n.nspname NOT IN ('pg_catalog', 'information_schema')
          AND n.nspname NOT LIKE 'pg_toast%'
        ORDER BY n.nspname, c.relname
        "#,
        &[(&schema, Type::TEXT)],
    )
    .await
    .map_err(database_error)?
    .into_iter()
    .map(|row| Ok((field(&row, "nspname")?, field(&row, "relname")?)))
    .collect()
}

pub async fn export_ddl(
    connection: &StoredConnection,
    scope: &str,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<ExportDdlResult, String> {
    let conn = session(connection).await?;
    let start = Instant::now();
    let client = conn.client.as_ref();
    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(database_error)?;
    let sql = match scope {
        "table" => {
            let schema = schema.ok_or_else(|| "DDL export requires a schema".to_string())?;
            let table = table.ok_or_else(|| "table DDL export requires a table".to_string())?;
            export_relation_ddl(client, schema, table).await?
        }
        "schema" => {
            let schema = schema.ok_or_else(|| "schema DDL export requires a schema".to_string())?;
            let names = relation_names(client, Some(schema)).await?;
            let mut parts = Vec::with_capacity(names.len() + 1);
            parts.push(format!(
                "CREATE SCHEMA IF NOT EXISTS {};",
                quote_double(schema)
            ));
            for (schema, table) in names {
                parts.push(export_relation_ddl(client, &schema, &table).await?);
            }
            parts.join("\n\n")
        }
        "database" => {
            let names = relation_names(client, None).await?;
            let mut schemas = BTreeSet::new();
            for (schema, _) in &names {
                if schema != "public" {
                    schemas.insert(schema.clone());
                }
            }
            let mut parts = Vec::with_capacity(names.len() + schemas.len());
            for schema in schemas {
                parts.push(format!(
                    "CREATE SCHEMA IF NOT EXISTS {};",
                    quote_double(&schema)
                ));
            }
            for (schema, table) in names {
                parts.push(export_relation_ddl(client, &schema, &table).await?);
            }
            parts.join("\n\n")
        }
        _ => return Err("unsupported DDL export scope".to_string()),
    };
    client
        .batch_execute("COMMIT")
        .await
        .map_err(database_error)?;
    let runtime_ms = start.elapsed().as_millis() as u64;
    conn.close().await;
    Ok(ExportDdlResult { sql, runtime_ms })
}

pub async fn execute_ddl(
    connection: &StoredConnection,
    sql: &str,
) -> Result<ExecuteDdlResult, String> {
    let conn = write_session(connection).await?;
    let start = Instant::now();
    let client = conn.client.as_ref();
    client
        .batch_execute("BEGIN")
        .await
        .map_err(database_error)?;
    let result = match client.batch_execute(sql).await {
        Ok(()) => client.batch_execute("COMMIT").await,
        Err(error) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(error)
        }
    };
    let runtime_ms = start.elapsed().as_millis() as u64;
    conn.close().await;
    result.map_err(database_error)?;
    Ok(ExecuteDdlResult { runtime_ms })
}

pub async fn refresh_materialized_view(
    connection: &StoredConnection,
    schema: &str,
    view: &str,
    concurrently: bool,
) -> Result<ExecuteDdlResult, String> {
    let conn = write_session(connection).await?;
    let start = Instant::now();
    let qualified = format!("{}.{}", quote_double(schema), quote_double(view));
    let sql = if concurrently {
        format!("REFRESH MATERIALIZED VIEW CONCURRENTLY {qualified}")
    } else {
        format!("REFRESH MATERIALIZED VIEW {qualified}")
    };
    conn.client
        .batch_execute(&sql)
        .await
        .map_err(database_error)?;
    let runtime_ms = start.elapsed().as_millis() as u64;
    conn.close().await;
    Ok(ExecuteDdlResult { runtime_ms })
}

#[cfg(test)]
mod tests {
    use super::append_generation;

    #[test]
    fn generated_columns_and_identity_sequences_keep_their_write_semantics() {
        let mut identity = "id bigint".to_owned();
        append_generation(
            &mut identity,
            "d",
            "",
            None,
            Some(" (START WITH 5 INCREMENT BY 2)"),
        )
        .unwrap();
        assert_eq!(
            identity,
            "id bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 5 INCREMENT BY 2)"
        );

        for (kind, storage) in [("s", "STORED"), ("v", "VIRTUAL")] {
            let mut column = "total integer".to_owned();
            append_generation(&mut column, "", kind, Some("price * units"), None).unwrap();
            assert_eq!(
                column,
                format!("total integer GENERATED ALWAYS AS (price * units) {storage}")
            );
        }
        let mut incomplete = String::new();
        assert!(append_generation(&mut incomplete, "a", "", None, None).is_err());
        assert!(append_generation(&mut incomplete, "", "s", None, None).is_err());
        assert!(append_generation(&mut incomplete, "", "?", Some("1"), None).is_err());
    }
}
