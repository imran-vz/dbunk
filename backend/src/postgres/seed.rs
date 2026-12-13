//! Table Seeding orchestration for PostgreSQL (ADR-0014).
//!
//! Builds a [`SeedPlan`](crate::seed::SeedPlan) from introspected table
//! structure plus sampling queries (FK parent pools, unique-integer
//! MAX), generates rows with the pure generator in `crate::seed`, and
//! inserts everything inside a single transaction. A rejected batch
//! rolls back the entire run.

use std::time::Instant;

use futures_util::TryStreamExt;
use tokio_postgres::{IsolationLevel, Transaction};

use crate::seed::{
    analyze_plan, check_capacity, finalize_plan, generate_rows_from, insert_columns, rows_within,
    SeedDialect, SeedRng, BATCH_VALUE_BYTES,
};
use crate::{quote_double, SeedColumnSpec, SeedTableResult, StoredConnection};

use super::{
    mutations::{batch_limit, commit, insert_batch},
    query::{database_error, field, write_session},
    schema::fetch_table_structure_on,
};

/// How many distinct parent rows to sample per foreign key.
const FK_POOL_LIMIT: usize = 1_000;

#[cfg(test)]
pub async fn seed_table<F>(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    row_count: u32,
    seed: u64,
    specs: &[SeedColumnSpec],
    report_progress: F,
) -> Result<SeedTableResult, String>
where
    F: Fn(u64) + Send + Sync,
{
    seed_table_with(
        connection,
        schema,
        table,
        row_count,
        seed,
        specs,
        &crate::SeedOptions::default(),
        report_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn seed_table_with<F>(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    row_count: u32,
    seed: u64,
    specs: &[SeedColumnSpec],
    options: &crate::SeedOptions,
    report_progress: F,
) -> Result<SeedTableResult, String>
where
    F: Fn(u64) + Send + Sync,
{
    if row_count == 0 {
        return Err("row count must be at least 1".to_string());
    }

    // Keep discovery, sampling and every batch on the same backend even
    // when the connection selects among hosts or uses a transaction pooler.
    let mut conn = write_session(connection).await?;
    let tx = conn
        .client_mut()?
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(database_error)?;
    let structure = fetch_table_structure_on(tx.client(), schema, table).await?;
    let start = Instant::now();

    let draft = analyze_plan(SeedDialect::Postgres, &structure, specs)?;
    check_capacity(&draft, row_count, options)?;

    // Only the foreign keys the plan actually draws from get sampled.
    let mut fk_pools: Vec<Option<Vec<Vec<String>>>> = vec![None; structure.foreign_keys.len()];
    let mut pool_budget = BATCH_VALUE_BYTES;
    for fk_index in &draft.needed_pools {
        fk_pools[*fk_index] = Some(
            sample_fk_pool(&tx, &structure.foreign_keys[*fk_index], &mut pool_budget).await?,
        );
    }
    let mut maxes: Vec<(String, i64)> = Vec::with_capacity(draft.needed_maxes.len());
    for column in &draft.needed_maxes {
        maxes.push((
            column.clone(),
            fetch_integer_max(&tx, schema, table, column).await?,
        ));
    }

    let mut plan = finalize_plan(
        &structure,
        draft,
        fk_pools,
        &maxes,
        chrono::Utc::now().timestamp(),
    )?;
    plan.options = options.clone();

    let columns = insert_columns(&plan);
    if columns.is_empty() {
        return Err("nothing to seed: every column is skipped".to_string());
    }
    let mut rng = SeedRng::new(seed);
    let chunk_size = batch_limit(columns.len())?.min(rows_within(&plan, BATCH_VALUE_BYTES));
    let mut rows_inserted: u64 = 0;
    let mut rows_generated: u32 = 0;
    while rows_generated < row_count {
        let batch_size = (row_count - rows_generated).min(chunk_size as u32);
        let rows = generate_rows_from(&plan, rows_generated, batch_size, &mut rng);
        rows_inserted += insert_batch(&tx, schema, table, &columns, &rows).await?;
        rows_generated += batch_size;
        report_progress(u64::from(rows_generated));
    }
    commit(tx).await?;
    conn.close().await;

    Ok(SeedTableResult {
        rows_inserted,
        seed_used: seed,
        runtime_ms: start.elapsed().as_millis() as u64,
    })
}

/// Preserve PostgreSQL's textual representation of parent values, including
/// UUIDs and exact decimals, for the matching text-format INSERT parameters.
async fn sample_fk_pool(
    tx: &Transaction<'_>,
    fk: &crate::ForeignKeyInfo,
    pool_budget: &mut usize,
) -> Result<Vec<Vec<String>>, String> {
    let columns = fk
        .referenced_columns
        .iter()
        .map(|c| {
            let name = quote_double(c);
            format!("CASE WHEN pg_catalog.octet_length({name}::pg_catalog.text) <= 8192 THEN {name}::pg_catalog.text END")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let not_null = fk
        .referenced_columns
        .iter()
        .map(|c| format!("{} IS NOT NULL", quote_double(c)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!(
        "SELECT DISTINCT {} FROM {}.{} WHERE {} LIMIT {}",
        columns,
        quote_double(&fk.referenced_schema),
        quote_double(&fk.referenced_table),
        not_null,
        FK_POOL_LIMIT
    );
    let stream = tx
        .query_raw(
            &sql,
            std::iter::empty::<&(dyn tokio_postgres::types::ToSql + Sync)>(),
        )
        .await
        .map_err(database_error)?;
    tokio::pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await.map_err(database_error)? {
        let mut values = Vec::with_capacity(fk.referenced_columns.len());
        for i in 0..fk.referenced_columns.len() {
            let value = row
                .try_get::<_, Option<String>>(i)
                .map_err(database_error)?
                .ok_or("Foreign key sample exceeds 8192 bytes")?;
            *pool_budget = pool_budget
                .checked_sub(value.capacity() + std::mem::size_of::<String>())
                .ok_or("Foreign key samples exceed the seed memory limit")?;
            values.push(value);
        }
        rows.push(values);
    }
    Ok(rows)
}

/// Current MAX of an integer column, so unique sequences start above
/// existing data.
async fn fetch_integer_max(
    tx: &Transaction<'_>,
    schema: &str,
    table: &str,
    column: &str,
) -> Result<i64, String> {
    let sql = format!(
        "SELECT COALESCE(pg_catalog.max({}), 0)::bigint AS current_max FROM {}.{}",
        quote_double(column),
        quote_double(schema),
        quote_double(table)
    );
    let row = tx.query_one(&sql, &[]).await.map_err(database_error)?;
    field(&row, "current_max")
}

#[cfg(test)]
mod live_tests {
    //! End-to-end tests against the compose Postgres
    //! (`infrastructure/test-db`, `just test-db-up postgres`).
    //! Ignored by default; run with:
    //! `cargo test --manifest-path backend/Cargo.toml seed_live -- --ignored`

    use super::*;
    use crate::postgres::connect;
    use crate::{PgStoredConnection, SshTunnelConfig, StoredConnection};

    fn test_connection() -> StoredConnection {
        StoredConnection::PostgreSQL(PgStoredConnection {
            organization: Default::default(),
            id: "seed-live-test".into(),
            name: "seed live test".into(),
            database: "dbunk_demo".into(),
            host: "localhost".into(),
            port: 15432,
            user: "dbunk".into(),
            password: "dbunk".into(),
            role: "read/write".into(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            read_only: false,
            last_activity_at: None,
            ssl: false,
            tls_options: None,
            driver_options: None,
            ssh_tunnel: SshTunnelConfig::default(),
        })
    }

    async fn exec(connection: &StoredConnection, sql: &str) {
        let mut conn = connect(connection).await.expect("connect");
        sqlx::raw_sql(sql).execute(&mut *conn).await.expect(sql);
    }

    async fn count(connection: &StoredConnection, table: &str) -> i64 {
        let mut conn = connect(connection).await.expect("connect");
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM seed_live.{table}"))
            .fetch_one(&mut *conn)
            .await
            .expect("count")
    }

    #[tokio::test]
    #[ignore = "requires the infrastructure/test-db postgres container"]
    async fn seed_live_end_to_end() {
        let connection = test_connection();
        exec(&connection, "DROP SCHEMA IF EXISTS seed_live CASCADE").await;
        exec(
            &connection,
            "CREATE SCHEMA seed_live;
             CREATE TABLE seed_live.customers (
               id serial PRIMARY KEY,
               email varchar(120) NOT NULL UNIQUE,
               full_name text NOT NULL,
               city text,
               age integer CHECK (age >= 0),
               created_at timestamptz NOT NULL
             );
             CREATE TABLE seed_live.orders (
               id serial PRIMARY KEY,
               customer_id integer NOT NULL REFERENCES seed_live.customers(id),
               total_amount numeric(10,2) NOT NULL,
               note varchar(24),
               placed_on date
             );",
        )
        .await;

        // Child first must fail fast: parent is empty.
        let err = seed_table(&connection, "seed_live", "orders", 10, 42, &[], |_| {})
            .await
            .expect_err("empty parent must fail fast");
        assert!(err.contains("customers"), "unexpected error: {err}");
        assert_eq!(
            count(&connection, "orders").await,
            0,
            "must not partially apply"
        );

        // Parent seeds: unique emails, serial PK skipped, NULLs in city.
        let result = seed_table(&connection, "seed_live", "customers", 200, 42, &[], |_| {})
            .await
            .expect("seed customers");
        assert_eq!(result.rows_inserted, 200);
        assert_eq!(result.seed_used, 42);
        assert_eq!(count(&connection, "customers").await, 200);

        // Child now seeds, FK values sampled from real parent rows.
        let result = seed_table(&connection, "seed_live", "orders", 500, 7, &[], |_| {})
            .await
            .expect("seed orders");
        assert_eq!(result.rows_inserted, 500);
        let mut conn = connect(&connection).await.expect("connect");
        let orphans: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seed_live.orders o
             LEFT JOIN seed_live.customers c ON c.id = o.customer_id
             WHERE c.id IS NULL",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("orphan check");
        assert_eq!(orphans, 0);

        // Same seed on a fresh table yields identical data (determinism
        // across the full SQL round trip).
        exec(&connection, "TRUNCATE seed_live.customers CASCADE").await;
        seed_table(&connection, "seed_live", "customers", 50, 99, &[], |_| {})
            .await
            .expect("seed run 1");
        let emails_a: Vec<String> =
            sqlx::query_scalar("SELECT email FROM seed_live.customers ORDER BY email")
                .fetch_all(&mut *conn)
                .await
                .expect("emails");
        exec(&connection, "TRUNCATE seed_live.customers CASCADE").await;
        seed_table(&connection, "seed_live", "customers", 50, 99, &[], |_| {})
            .await
            .expect("seed run 2");
        let emails_b: Vec<String> =
            sqlx::query_scalar("SELECT email FROM seed_live.customers ORDER BY email")
                .fetch_all(&mut *conn)
                .await
                .expect("emails");
        assert_eq!(emails_a, emails_b);

        // Per-column spec: constant + value list + forced NULL rate.
        exec(&connection, "TRUNCATE seed_live.customers CASCADE").await;
        let specs = vec![
            SeedColumnSpec {
                column: "city".into(),
                skip: false,
                constant: None,
                values: Some(vec!["Berlin".into(), "Oslo".into()]),
                generator: None,
                min: None,
                max: None,
                min_length: None,
                max_length: None,
                null_rate: Some(0.0),
            },
            SeedColumnSpec {
                column: "age".into(),
                skip: false,
                constant: Some("30".into()),
                values: None,
                generator: None,
                min: None,
                max: None,
                min_length: None,
                max_length: None,
                null_rate: Some(0.0),
            },
        ];
        seed_table(&connection, "seed_live", "customers", 40, 1, &specs, |_| {})
            .await
            .expect("seed with specs");
        let off_spec: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seed_live.customers
             WHERE city NOT IN ('Berlin','Oslo') OR city IS NULL OR age <> 30",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("spec check");
        assert_eq!(off_spec, 0);

        exec(&connection, "DROP SCHEMA seed_live CASCADE").await;
    }
}
