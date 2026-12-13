//! Server details, overview stats, relation stats, admin snapshots, and maintenance.

use std::time::Instant;

use tokio_postgres::types::Type;

use crate::{
    quote_double, DatabaseOverviewStats, ExecuteDdlResult, PgAdminSnapshot, PgAdminStats,
    PgBackendActionResult, PgLockInfo, PgPendingTransactionInfo, PgSessionInfo, StoredConnection,
};

use super::query::{database_error, field, session, write_session};

pub async fn load_database_overview_stats(
    connection: &StoredConnection,
) -> Result<DatabaseOverviewStats, String> {
    let conn = session(connection).await?;

    let row = conn.client.query_typed_one(
        r#"
        WITH user_relations AS (
            SELECT c.oid, c.relkind, c.reltuples, n.nspname
            FROM pg_catalog.pg_class c
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
              AND n.nspname NOT LIKE 'pg_toast%'
        )
        SELECT
            pg_catalog.pg_database_size(pg_catalog.current_database())::bigint AS database_size_bytes,
            COALESCE(SUM(pg_catalog.pg_table_size(oid)) FILTER (WHERE relkind IN ('r', 'p')), 0)::bigint AS table_size_bytes,
            COALESCE(SUM(pg_catalog.pg_indexes_size(oid)) FILTER (WHERE relkind IN ('r', 'p')), 0)::bigint AS index_size_bytes,
            COUNT(*) FILTER (WHERE relkind IN ('r', 'p'))::bigint AS table_count,
            COUNT(DISTINCT nspname)::bigint AS schema_count,
            COALESCE(SUM(GREATEST(reltuples, 0)::bigint) FILTER (WHERE relkind IN ('r', 'p')), 0)::bigint AS row_count_estimate,
            COUNT(*) FILTER (WHERE relkind = 'i')::bigint AS index_count,
            (SELECT COUNT(*) FROM pg_catalog.pg_stat_activity WHERE datname = pg_catalog.current_database())::bigint AS connection_count
        FROM user_relations
        "#,
        &[],
    )
    .await
    .map_err(database_error)?;

    conn.close().await;
    Ok(DatabaseOverviewStats {
        database_size_bytes: field(&row, "database_size_bytes")?,
        table_size_bytes: field(&row, "table_size_bytes")?,
        index_size_bytes: field(&row, "index_size_bytes")?,
        table_count: field(&row, "table_count")?,
        schema_count: field(&row, "schema_count")?,
        row_count_estimate: field(&row, "row_count_estimate")?,
        index_count: field(&row, "index_count")?,
        connection_count: field(&row, "connection_count")?,
    })
}

pub async fn load_relation_stats(
    connection: &StoredConnection,
) -> Result<Vec<crate::RelationInfo>, String> {
    let conn = session(connection).await?;

    let rows = conn
        .client
        .query_typed(
            r#"
        SELECT
            n.nspname AS schema,
            c.relname AS name,
            CASE c.relkind
                WHEN 'r' THEN 'table'
                WHEN 'p' THEN 'table'
                WHEN 'v' THEN 'view'
                WHEN 'm' THEN 'materialized view'
                ELSE c.relkind::text
            END AS kind,
            CASE
                WHEN c.relkind IN ('r', 'p', 'm')
                    THEN GREATEST(c.reltuples, 0)::bigint
                ELSE 0::bigint
            END AS row_count_estimate,
            CASE
                WHEN c.relkind IN ('r', 'p', 'm')
                    THEN pg_catalog.pg_total_relation_size(c.oid)::bigint
                ELSE 0::bigint
            END AS total_size_bytes
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'v', 'm')
          AND c.relispartition IS NOT TRUE
          AND n.nspname NOT IN ('pg_catalog', 'information_schema')
          AND n.nspname NOT LIKE 'pg_toast%'
        ORDER BY n.nspname, c.relname
        "#,
            &[],
        )
        .await
        .map_err(database_error)?;

    conn.close().await;
    rows.into_iter()
        .map(|row| {
            Ok(crate::RelationInfo {
                schema: field(&row, "schema")?,
                name: field(&row, "name")?,
                kind: field(&row, "kind")?,
                row_count_estimate: field(&row, "row_count_estimate")?,
                total_size_bytes: field(&row, "total_size_bytes")?,
            })
        })
        .collect()
}

pub async fn load_server_details(
    connection: &StoredConnection,
) -> Result<crate::ServerDetails, String> {
    let conn = session(connection).await?;

    let summary = conn
        .client
        .query_typed_one(
            r#"
        SELECT
            pg_catalog.version() AS server_version,
            pg_catalog.current_setting('server_encoding') AS encoding,
            d.datcollate AS locale,
            pg_catalog.current_setting('timezone') AS timezone
        FROM pg_catalog.pg_database d
        WHERE d.datname = pg_catalog.current_database()
        "#,
            &[],
        )
        .await
        .map_err(database_error)?;

    let settings_rows = conn.client.query_typed(
        r#"
        SELECT name, COALESCE(setting, '') AS setting, unit, category, short_desc, source, boot_val, reset_val
        FROM pg_catalog.pg_settings
        ORDER BY category, name
        "#,
        &[],
    )
    .await
    .map_err(database_error)?;

    let extension_rows = conn
        .client
        .query_typed(
            r#"
        SELECT
            e.extname AS name,
            e.extversion AS version,
            n.nspname AS schema,
            pg_catalog.obj_description(e.oid, 'pg_extension') AS description
        FROM pg_catalog.pg_extension e
        JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
        ORDER BY e.extname
        "#,
            &[],
        )
        .await
        .map_err(database_error)?;

    conn.close().await;
    let settings = settings_rows
        .into_iter()
        .map(|row| {
            Ok(crate::PgSetting {
                name: field(&row, "name")?,
                setting: field(&row, "setting")?,
                unit: field(&row, "unit")?,
                category: field(&row, "category")?,
                short_desc: field(&row, "short_desc")?,
                source: field(&row, "source")?,
                boot_val: field(&row, "boot_val")?,
                reset_val: field(&row, "reset_val")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let extensions = extension_rows
        .into_iter()
        .map(|row| {
            Ok(crate::PgExtension {
                name: field(&row, "name")?,
                version: field(&row, "version")?,
                schema: field(&row, "schema")?,
                description: field(&row, "description")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    Ok(crate::ServerDetails {
        server_version: field(&summary, "server_version")?,
        encoding: field(&summary, "encoding")?,
        locale: field(&summary, "locale")?,
        timezone: field(&summary, "timezone")?,
        settings,
        extensions,
    })
}

pub async fn load_admin_snapshot(connection: &StoredConnection) -> Result<PgAdminSnapshot, String> {
    let conn = session(connection).await?;
    let session_rows = conn
        .client
        .query_typed(
            r#"
        SELECT pid, COALESCE(usename::text, '') AS usename, datname,
               COALESCE(application_name, '') AS application_name, client_addr::text, state,
               wait_event_type, wait_event,
               EXTRACT(EPOCH FROM pg_catalog.now() - query_start)::bigint AS query_age_seconds,
               EXTRACT(EPOCH FROM pg_catalog.now() - xact_start)::bigint AS transaction_age_seconds,
               COALESCE(pg_catalog.left(query, 500), '') AS query
        FROM pg_catalog.pg_stat_activity
        WHERE datname = pg_catalog.current_database() OR datname IS NULL
        ORDER BY state NULLS LAST, query_start NULLS LAST
        "#,
            &[],
        )
        .await
        .map_err(database_error)?;
    let sessions = session_rows
        .into_iter()
        .map(|row| {
            Ok(PgSessionInfo {
                pid: field(&row, "pid")?,
                user: field(&row, "usename")?,
                database: field(&row, "datname")?,
                application_name: field(&row, "application_name")?,
                client_addr: field(&row, "client_addr")?,
                state: field(&row, "state")?,
                wait_event_type: field(&row, "wait_event_type")?,
                wait_event: field(&row, "wait_event")?,
                query_age_seconds: field(&row, "query_age_seconds")?,
                transaction_age_seconds: field(&row, "transaction_age_seconds")?,
                query: field(&row, "query")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let lock_rows = conn.client.query_typed(
        r#"
        SELECT COALESCE(l.pid, 0) AS pid, l.locktype,
               CASE WHEN l.database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())
                    THEN l.relation::regclass::text END AS relation,
               l.mode, l.granted, COALESCE(pg_catalog.pg_blocking_pids(l.pid), ARRAY[]::int[]) AS blocked_by,
               COALESCE(pg_catalog.left(a.query, 500), '') AS query
        FROM pg_catalog.pg_locks l
        LEFT JOIN pg_catalog.pg_stat_activity a ON a.pid = l.pid
        WHERE a.datname = pg_catalog.current_database() OR a.datname IS NULL
        ORDER BY l.granted ASC, l.pid, l.locktype
        "#,
        &[],
    )
    .await
    .map_err(database_error)?;
    let locks = lock_rows
        .into_iter()
        .map(|row| {
            Ok(PgLockInfo {
                pid: field(&row, "pid")?,
                lock_type: field(&row, "locktype")?,
                relation: field(&row, "relation")?,
                mode: field(&row, "mode")?,
                granted: field(&row, "granted")?,
                blocked_by: field(&row, "blocked_by")?,
                query: field(&row, "query")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let pending_transactions = sessions
        .iter()
        .filter(|session| session.transaction_age_seconds.unwrap_or(0) > 0)
        .map(|session| PgPendingTransactionInfo {
            pid: session.pid,
            user: session.user.clone(),
            state: session.state.clone(),
            transaction_age_seconds: session.transaction_age_seconds,
            query: session.query.clone(),
        })
        .collect::<Vec<_>>();

    let stats_row = conn.client.query_typed_one(
        r#"
        SELECT pg_catalog.pg_database_size(pg_catalog.current_database())::bigint AS database_size_bytes,
               CASE WHEN blks_hit::numeric + blks_read::numeric = 0 THEN NULL
                    ELSE blks_hit::float8 / (blks_hit::numeric + blks_read::numeric)::float8
               END AS cache_hit_ratio,
               (SELECT count(*)::bigint FROM pg_catalog.pg_stat_activity WHERE datname = pg_catalog.current_database() AND state = 'active') AS active_sessions,
               (SELECT count(*)::bigint FROM pg_catalog.pg_stat_activity WHERE datname = pg_catalog.current_database() AND state = 'idle in transaction') AS idle_in_transaction,
               (SELECT count(*)::bigint FROM pg_catalog.pg_locks WHERE NOT granted) AS blocked_locks
        FROM pg_catalog.pg_stat_database
        WHERE datname = pg_catalog.current_database()
        "#,
        &[],
    )
    .await
    .map_err(database_error)?;
    conn.close().await;
    let stats = PgAdminStats {
        database_size_bytes: field(&stats_row, "database_size_bytes")?,
        cache_hit_ratio: field(&stats_row, "cache_hit_ratio")?,
        active_sessions: field(&stats_row, "active_sessions")?,
        idle_in_transaction: field(&stats_row, "idle_in_transaction")?,
        blocked_locks: field(&stats_row, "blocked_locks")?,
    };
    Ok(PgAdminSnapshot {
        sessions,
        locks,
        pending_transactions,
        stats,
    })
}

pub async fn cancel_backend(
    connection: &StoredConnection,
    pid: i32,
) -> Result<PgBackendActionResult, String> {
    // The read-only policy permits cancelling a query but forbids termination.
    let conn = session(connection).await?;
    let row = conn
        .client
        .query_typed_one(
            "SELECT pg_catalog.pg_cancel_backend($1) AS ok",
            &[(&pid, Type::INT4)],
        )
        .await
        .map_err(database_error)?;
    conn.close().await;
    let ok = field(&row, "ok")?;
    Ok(PgBackendActionResult { ok })
}

pub async fn terminate_backend(
    connection: &StoredConnection,
    pid: i32,
) -> Result<PgBackendActionResult, String> {
    let conn = write_session(connection).await?;
    let row = conn
        .client
        .query_typed_one(
            "SELECT pg_catalog.pg_terminate_backend($1) AS ok",
            &[(&pid, Type::INT4)],
        )
        .await
        .map_err(database_error)?;
    conn.close().await;
    let ok = field(&row, "ok")?;
    Ok(PgBackendActionResult { ok })
}

pub async fn run_maintenance(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    action: &str,
) -> Result<ExecuteDdlResult, String> {
    let qualified = format!("{}.{}", quote_double(schema), quote_double(table));
    let sql = match action {
        "vacuum" => format!("VACUUM {qualified}"),
        "analyze" => format!("ANALYZE {qualified}"),
        "reindex" => format!("REINDEX TABLE {qualified}"),
        _ => return Err("maintenance action must be vacuum, analyze, or reindex".to_string()),
    };
    let conn = write_session(connection).await?;
    let start = Instant::now();
    conn.client
        .batch_execute(&sql)
        .await
        .map_err(database_error)?;
    let runtime_ms = start.elapsed().as_millis() as u64;
    conn.close().await;
    Ok(ExecuteDdlResult { runtime_ms })
}
