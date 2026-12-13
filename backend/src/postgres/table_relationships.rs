use std::collections::BTreeSet;

use tokio_postgres::{types::Type, Client, Row};

use crate::{SchemaRelationships, StoredConnection};

use super::query::{database_error, field, session, snapshot};
use super::schema::RelationshipRows;

pub async fn fetch_table_schema_relationships(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<SchemaRelationships, String> {
    let mut connection = session(connection).await?;
    let tx = snapshot(&mut connection).await?;
    let client = tx.client();
    let foreign_keys = client
        .query_typed(
            r#"
        WITH focus AS (
          SELECT c.oid
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1
            AND c.relname = $2
            AND c.relkind IN ('r', 'p')
        )
        SELECT con.conname::text AS name,
               nsp.nspname::text AS from_schema,
               cls.relname::text AS from_table,
               nsp_ref.nspname::text AS to_schema,
               cls_ref.relname::text AS to_table,
               con.confupdtype::text AS on_update,
               con.confdeltype::text AS on_delete,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.conrelid AND att.attnum = u.attnum
               ) AS from_columns,
               (
                   SELECT array_agg(att.attnotnull ORDER BY u.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.conrelid AND att.attnum = u.attnum
               ) AS from_columns_not_null,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.confkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.confrelid AND att.attnum = u.attnum
               ) AS to_columns
        FROM pg_constraint con
        JOIN pg_class cls ON cls.oid = con.conrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        JOIN pg_class cls_ref ON cls_ref.oid = con.confrelid
        JOIN pg_namespace nsp_ref ON nsp_ref.oid = cls_ref.relnamespace
        WHERE con.contype = 'f'
          AND con.conparentid = 0
          AND (
            con.conrelid IN (SELECT oid FROM focus)
            OR con.confrelid IN (SELECT oid FROM focus)
          )
        ORDER BY nsp.nspname, cls.relname, con.conname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    // The focus and the endpoints of its incoming and outgoing keys are
    // exactly the nodes of this map.
    let mut tables = BTreeSet::from([(schema.to_string(), table.to_string())]);
    for row in &foreign_keys {
        tables.insert((field(row, "from_schema")?, field(row, "from_table")?));
        tables.insert((field(row, "to_schema")?, field(row, "to_table")?));
    }
    let columns = involved(
        client,
        schema,
        table,
        r#"
        SELECT n.nspname::text AS schema_name,
               cls.relname::text AS table_name,
               a.attname::text AS column_name,
               format_type(a.atttypid, a.atttypmod)::text AS data_type,
               (NOT a.attnotnull)::bool AS nullable,
               a.attnum::int AS ordinal_position,
               EXISTS (
                 SELECT 1
                 FROM pg_index ix
                 CROSS JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS u(attnum, ord)
                 WHERE ix.indrelid = cls.oid
                   AND ix.indisprimary
                   AND u.ord <= ix.indnkeyatts
                   AND u.attnum = a.attnum
               ) AS is_primary_key,
               d.description::text AS comment
        FROM involved i
        JOIN pg_class cls ON cls.oid = i.oid
        JOIN pg_namespace n ON n.oid = cls.relnamespace
        JOIN pg_attribute a ON a.attrelid = cls.oid
        LEFT JOIN pg_description d
          ON d.objoid = cls.oid
         AND d.objsubid = a.attnum
         AND d.classoid = 'pg_class'::regclass
        WHERE a.attnum > 0
          AND NOT a.attisdropped
        ORDER BY n.nspname, cls.relname, a.attnum
        "#,
    )
    .await?;
    let unique_indexes = involved(
        client,
        schema,
        table,
        r#"
        SELECT n.nspname::text AS schema_name,
               cls.relname::text AS table_name,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(ix.indkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = ix.indrelid AND att.attnum = u.attnum
                   WHERE u.ord <= ix.indnkeyatts
               ) AS columns
        FROM pg_index ix
        JOIN involved i ON i.oid = ix.indrelid
        JOIN pg_class cls ON cls.oid = ix.indrelid
        JOIN pg_namespace n ON n.oid = cls.relnamespace
        WHERE ix.indisunique
          AND ix.indisvalid
          AND ix.indpred IS NULL
          AND ix.indexprs IS NULL
        ORDER BY n.nspname, cls.relname, ix.indexrelid
        "#,
    )
    .await?;
    let triggers = involved(
        client,
        schema,
        table,
        r#"
        SELECT n.nspname::text AS schema_name,
               cls.relname::text AS table_name,
               tg.tgname::text AS name,
               tg.tgtype::int2 AS tgtype,
               tg.tgenabled::text AS enabled_state,
               proc.proname::text AS function_name,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(tg.tgattr) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = tg.tgrelid AND att.attnum = u.attnum
               ) AS columns
        FROM pg_trigger tg
        JOIN involved i ON i.oid = tg.tgrelid
        JOIN pg_class cls ON cls.oid = tg.tgrelid
        JOIN pg_namespace n ON n.oid = cls.relnamespace
        JOIN pg_proc proc ON proc.oid = tg.tgfoid
        WHERE NOT tg.tgisinternal
          AND tg.tgparentid = 0
        ORDER BY n.nspname, cls.relname, tg.tgname
        "#,
    )
    .await?;
    tx.commit().await.map_err(database_error)?;
    connection.close().await;
    RelationshipRows {
        tables: tables.into_iter().collect(),
        columns,
        foreign_keys,
        unique_indexes,
        triggers,
    }
    .decode()
}

/// Use exactly the same set of neighboring relations for columns, unique
/// keys and triggers. Only fixed query text is appended to this CTE.
async fn involved(
    client: &Client,
    schema: &str,
    table: &str,
    select: &'static str,
) -> Result<Vec<Row>, String> {
    const INVOLVED: &str = r#"
        WITH focus AS (
          SELECT c.oid
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1
            AND c.relname = $2
            AND c.relkind IN ('r', 'p')
        ),
        involved AS (
          SELECT oid FROM focus
          UNION
          SELECT con.conrelid
          FROM pg_constraint con
          WHERE con.contype = 'f'
            AND con.conparentid = 0
            AND con.confrelid IN (SELECT oid FROM focus)
          UNION
          SELECT con.confrelid
          FROM pg_constraint con
          WHERE con.contype = 'f'
            AND con.conparentid = 0
            AND con.conrelid IN (SELECT oid FROM focus)
        )
    "#;
    let sql = format!("{INVOLVED}{select}");
    client
        .query_typed(&sql, &[(&schema, Type::TEXT), (&table, Type::TEXT)])
        .await
        .map_err(database_error)
}
