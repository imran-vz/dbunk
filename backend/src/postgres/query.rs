//! Ad-hoc query execution against PostgreSQL.

use std::time::Instant;

use sqlx::{Column, Executor, Row};

use crate::{dispatch::should_fetch_rows, QueryResult, StoredConnection};

use super::{
    connect,
    connect_spec::{self, ResolvedPostgresConnectSpec},
    dedicated::{self, DedicatedConnection, DedicatedError, NoticeSink},
    row_budget, row_to_strings,
};
use futures_util::TryStreamExt;
use tokio::time::timeout;
use tokio_postgres::SimpleQueryMessage;

async fn open(pg: &crate::PgStoredConnection) -> Result<DedicatedConnection, String> {
    connect_spec::validate_connection(pg)?;
    let spec = ResolvedPostgresConnectSpec::from_postgres(pg);
    let duration = spec
        .connect_timeout
        .unwrap_or(connect_spec::DEFAULT_CONNECT_TIMEOUT);
    timeout(
        duration,
        dedicated::connect_tracked(&spec, NoticeSink::Ignore, None),
    )
    .await
    .map_err(|_| "PostgreSQL connection timed out")?
    .map_err(|error| match error {
        DedicatedError::Database { message, .. } | DedicatedError::Tls { message, .. } => message,
        DedicatedError::Timeout { .. } => "PostgreSQL connection timed out".into(),
        DedicatedError::ConnectionLost => "PostgreSQL connection lost".into(),
    })
}

/// Use the same authenticated transport as the query editor. These operations
/// can make several dependent requests, so a pooler must never silently drop
/// a configured role or other session-level settings.
pub(crate) async fn session(connection: &StoredConnection) -> Result<DedicatedConnection, String> {
    let StoredConnection::PostgreSQL(pg) = connection else {
        return Err("PostgreSQL connection required".into());
    };
    let session = open(pg).await?;
    if session.pooling.pools_transactions()
        && pg
            .driver_options
            .as_ref()
            .is_some_and(|options| !super::options::driver_option_sql(options, false).is_empty())
    {
        session.close().await;
        return Err(
            "Use a session-bound PostgreSQL endpoint for the configured session settings".into(),
        );
    }
    Ok(session)
}

/// Keep related catalog reads on one backend and one catalog version,
/// including through transaction-mode poolers.
pub(super) async fn snapshot(
    session: &mut DedicatedConnection,
) -> Result<tokio_postgres::Transaction<'_>, String> {
    session
        .client_mut()?
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(database_error)
}

pub(crate) async fn write_session(
    connection: &StoredConnection,
) -> Result<DedicatedConnection, String> {
    if matches!(connection, StoredConnection::PostgreSQL(pg) if pg.read_only) {
        return Err("This PostgreSQL connection is read-only".into());
    }
    session(connection).await
}

pub(crate) fn database_error(error: tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |db| db.message().to_owned())
}

pub(super) fn field<T: tokio_postgres::types::FromSqlOwned>(
    row: &tokio_postgres::Row,
    name: &str,
) -> Result<T, String> {
    row.try_get(name)
        .map_err(|e| format!("Could not decode PostgreSQL field {name}: {e}"))
}

/// Ping must authenticate again. Otherwise a warm pool can mask a changed
/// password file, invalid certificate or a host that's no longer a primary.
pub(crate) async fn ping(connection: &StoredConnection) -> Result<(), String> {
    let StoredConnection::PostgreSQL(pg) = connection else {
        return Err("PostgreSQL connection required".into());
    };
    let session = open(pg).await?;
    let result = timeout(
        connect_spec::DEFAULT_CONNECT_TIMEOUT,
        session.client.batch_execute("SELECT 1"),
    )
    .await
    .map_err(|_| "PostgreSQL probe timed out")?
    .map_err(|e| e.to_string());
    session.close().await;
    result
}

/// Run an ad-hoc query against PG using the native driver.
///
/// Selects (and other row-returning statements) come back with column
/// metadata + row strings; everything else returns `rows_affected`. Routing
/// SELECT vs DML lives in `should_fetch_rows`.
pub async fn run_query(connection: &StoredConnection, query: &str) -> Result<QueryResult, String> {
    if let StoredConnection::PostgreSQL(pg) = connection {
        // Decide before opening a socket. Never replay SQL after a failed
        // login or after an operation has reached a server.
        if connect_spec::validate_pool(pg).is_err()
            || pg
                .driver_options
                .as_ref()
                .and_then(|o| o.keepalive_seconds)
                .is_some_and(|seconds| seconds > 0)
        {
            return run_dedicated(pg, query).await;
        }
    }
    let mut conn = connect(connection).await?;
    let start = Instant::now();

    if should_fetch_rows(query) {
        let rows = sqlx::query(query)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| error.to_string())?;
        let columns = if let Some(row) = rows.first() {
            row.columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect::<Vec<_>>()
        } else {
            let describe = (&mut *conn)
                .describe(query)
                .await
                .map_err(|error| error.to_string())?;
            describe
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect::<Vec<_>>()
        };
        let values = rows.iter().map(row_to_strings).collect::<Vec<_>>();
        let runtime_ms = start.elapsed().as_millis() as u64;
        Ok(QueryResult {
            columns,
            rows: values,
            runtime_ms,
            row_count: rows.len() as u64,
        })
    } else {
        let result = sqlx::query(query)
            .execute(&mut *conn)
            .await
            .map_err(|error| error.to_string())?;
        let runtime_ms = start.elapsed().as_millis() as u64;
        Ok(QueryResult {
            columns: vec![],
            rows: vec![],
            runtime_ms,
            row_count: result.rows_affected(),
        })
    }
}

/// Use the dedicated transport for protocols SQLx cannot negotiate. The
/// simple protocol preserves exact server text for unknown/domain types,
/// as well as the row description on empty results. This API owns one set.
async fn run_dedicated(pg: &crate::PgStoredConnection, query: &str) -> Result<QueryResult, String> {
    let single = "Use the query editor for scripts and bulk transfers";
    let statements = super::sql_class::describe_script(query).map_err(|_| single)?;
    let [statement] = statements.as_slice() else {
        return Err(single.into());
    };
    if statement.head.as_deref() == Some("COPY") {
        return Err(single.into());
    }
    let session = open(pg).await?;
    let started = Instant::now();
    // A semicolon inside a literal depends on the server lexer. Ask the
    // server to parse such a statement under the original protocol's
    // single-statement rule before sending it on the simple protocol.
    let sql = &query[statement.start..statement.end];
    if sql.contains(';') {
        let checked = session.client.prepare(sql).await.map_err(database_error)?;
        if !checked.params().is_empty() {
            return Err(single.into());
        }
    }
    let stream = session
        .client
        .simple_query_raw(sql)
        .await
        .map_err(database_error)?;
    tokio::pin!(stream);
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut affected = None;
    let limit = "PostgreSQL result exceeds the one-shot limit. Use the query editor or export";
    let mut budget = row_budget::MAX_RESPONSE_BYTES;
    while let Some(message) = stream.try_next().await.map_err(database_error)? {
        if affected.is_some() {
            return Err(single.into());
        }
        match message {
            SimpleQueryMessage::RowDescription(description) => {
                columns = description
                    .iter()
                    .map(|c| c.name().to_string())
                    .collect::<Vec<_>>();
                budget = budget
                    .checked_sub(row_budget::json_bytes(&columns))
                    .ok_or(limit)?;
            }
            SimpleQueryMessage::Row(row) => {
                if row.len() != columns.len() {
                    return Err("PostgreSQL result changed width".into());
                }
                let mut values = Vec::with_capacity(columns.len());
                let mut size = std::mem::size_of::<Vec<String>>();
                for i in 0..row.len() {
                    let text = row.try_get(i).map_err(database_error)?.unwrap_or("NULL");
                    size = size
                        .saturating_add(std::mem::size_of::<String>())
                        .saturating_add(text.len());
                    if text.len() > row_budget::MAX_CELL_BYTES
                        || size > row_budget::MAX_ROW_BYTES
                        || size > budget
                    {
                        return Err(limit.into());
                    }
                    values.push(text.to_owned());
                }
                budget -= size;
                rows.push(values);
            }
            SimpleQueryMessage::CommandComplete(count) => affected = Some(count),
            _ => return Err(single.into()),
        }
    }
    let runtime_ms = started.elapsed().as_millis() as u64;
    session.close().await;
    Ok(QueryResult {
        row_count: if columns.is_empty() {
            affected.unwrap_or(0)
        } else {
            rows.len() as u64
        },
        columns,
        rows,
        runtime_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::dedicated::routing_tests::{endpoint, profile};
    use crate::{PgDriverOptions, PgTlsMode, PgTlsOptions};

    #[tokio::test]
    async fn a_generic_query_with_plain_first_transport_uses_its_real_startup_and_result() {
        let (port, server) = endpoint("on").await;
        let mut pg = profile(port, port, "any");
        pg.driver_options = Some(PgDriverOptions {
            connect_timeout_ms: Some(2000),
            ..Default::default()
        });
        pg.tls_options = Some(PgTlsOptions {
            mode: PgTlsMode::Allow,
            ..Default::default()
        });
        let connection = StoredConnection::PostgreSQL(pg);
        assert!(run_query(&connection, "SELECT 1; SELECT 2").await.is_err());
        let result = run_query(&connection, "SHOW transaction_read_only")
            .await
            .unwrap();
        assert_eq!(result.columns, ["x"]);
        assert_eq!(result.rows, [["on"]]);
        assert_eq!(result.row_count, 1);
        server.await.unwrap();
    }
}
