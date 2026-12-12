//! Relational-class dispatch (PG / MySQL / SQLite / CH).
//!
//! Was the entirety of `dispatch.rs` before the StorageClass fork
//! (ADR-0002). The public-facing dispatcher in `dispatch.rs` now
//! routes by `engine.storage_class()` and calls into this module
//! when the active engine is relational.
//!
//! Every match here is exhaustive over `DatabaseEngine` — no `_ =>`
//! wildcards. The `Redis` arm is `unreachable!()` because the router
//! contract guarantees Redis never reaches here; this is an explicit
//! invariant assertion, not a fallback.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Once;
use std::time::Instant;

use sqlx::any::{AnyConnectOptions, AnyRow};
use sqlx::{Any, AnyConnection, Column, Connection, Executor, Row};

use super::{introspect, seed};
use crate::{
    bytes_to_hex, clickhouse, postgres, CellEdit, CellEditKeyValue, ColumnInfo,
    CommitCellEditsResult, ConnectResult, CopyTableResult, DatabaseEngine, DatabaseOverviewStats,
    DeleteRowsResult, ExecuteDdlResult, ExportDdlResult, ImportRowsResult, InsertRowResult,
    MutationStatus, PgAdminSnapshot, PgBackendActionResult, QueryResult, RelationInfo,
    SchemaExplorer, SchemaRelationships, ServerDetails, StoredConnection, StructureCapabilities,
    TableStructure,
};

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

pub(crate) fn engine_name(engine: &DatabaseEngine) -> &'static str {
    engine.as_str()
}

/// "We will support this on this engine — it just hasn't been
/// implemented yet." Used for engines in the SQL family that haven't
/// caught up on a feature (e.g. MySQL DDL today).
fn not_implemented_yet(engine: &DatabaseEngine, operation: &str) -> String {
    format!(
        "{operation} is not yet implemented for {} (PostgreSQL only). \
         Per-engine coverage is tracked in ROADMAP.md.",
        engine_name(engine)
    )
}

/// Translate a `sqlx::Error` from a connect attempt into a message
/// the user can act on. The default `Display` for `sqlx::Error::Io`
/// surfaces raw OS-error text like `Connection refused (os error 61)`,
/// which leaks platform detail and offers no guidance — this maps
/// the common failure modes (refused / DNS / timeout / TLS / auth)
/// to plain-English explanations.
pub(crate) fn friendly_sqlx_error(error: sqlx::Error, host: &str, port: u16) -> String {
    use std::io::ErrorKind;

    let endpoint = if port == 0 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };

    match &error {
        sqlx::Error::Io(io_err) => match io_err.kind() {
            ErrorKind::ConnectionRefused => format!(
                "Could not connect to {endpoint}: connection refused. \
                 Check that the database server is running and listening on this port."
            ),
            ErrorKind::TimedOut => format!(
                "Connection to {endpoint} timed out. \
                 The host may be unreachable or blocked by a firewall."
            ),
            ErrorKind::ConnectionReset => {
                format!("Connection to {endpoint} was reset by the server.")
            }
            ErrorKind::ConnectionAborted => {
                format!("Connection to {endpoint} was aborted by the server.")
            }
            ErrorKind::HostUnreachable => {
                format!("Host \"{host}\" is unreachable from this network.")
            }
            ErrorKind::NetworkUnreachable | ErrorKind::NetworkDown => {
                format!("Network is unreachable while connecting to {endpoint}.")
            }
            _ => {
                // DNS failures don't have a dedicated `ErrorKind` and vary
                // by platform, so sniff the message text as a fallback.
                let text = io_err.to_string();
                let lower = text.to_lowercase();
                if lower.contains("nodename nor servname")
                    || lower.contains("name or service not known")
                    || lower.contains("no such host")
                    || lower.contains("failed to lookup address")
                    || lower.contains("temporary failure in name resolution")
                {
                    format!(
                        "Could not resolve hostname \"{host}\". \
                         Check the address and your DNS settings."
                    )
                } else {
                    format!("Network error connecting to {endpoint}: {text}")
                }
            }
        },
        sqlx::Error::Tls(err) => {
            format!("TLS handshake with {endpoint} failed: {err}")
        }
        sqlx::Error::Database(err) => err.message().to_string(),
        sqlx::Error::PoolTimedOut => {
            format!("Timed out waiting for a connection to {endpoint}.")
        }
        sqlx::Error::PoolClosed => "Connection pool is closed.".to_string(),
        _ => error.to_string(),
    }
}

// ---------------------------------------------------------------------------
// sqlx-Any internals (private to this module)
// ---------------------------------------------------------------------------

static SQLX_DRIVER_INIT: Once = Once::new();

/// Install the sqlx-Any drivers once for the process. Called eagerly
/// from the Tauri app boot path so the first query doesn't pay the
/// init cost; also called defensively from every sqlx-Any code path.
pub(crate) fn ensure_sqlx_drivers() {
    SQLX_DRIVER_INIT.call_once(|| {
        sqlx::any::install_default_drivers();
    });
}

/// Distinguish row-returning queries (SELECT / WITH / SHOW / etc.) from
/// row-affected statements (INSERT / UPDATE / DELETE / DDL). Used by
/// every engine's `run_query` to pick between `fetch_all` and
/// `execute`. Public to the crate so engine modules
/// (`postgres::run_query`) can reuse the classifier.
pub(crate) fn should_fetch_rows(query: &str) -> bool {
    let trimmed = query.trim_start().to_lowercase();
    trimmed.starts_with("select")
        || trimmed.starts_with("with")
        || trimmed.starts_with("show")
        || trimmed.starts_with("describe")
        || trimmed.starts_with("pragma")
        || trimmed.starts_with("explain")
}

fn sqlite_dsn(database: &str) -> Result<String, String> {
    if database.trim().is_empty() {
        return Err("SQLite database path is required".to_string());
    }
    if database.starts_with("sqlite:") || database.starts_with("file:") {
        return Ok(database.to_string());
    }
    if database == ":memory:" {
        return Ok("sqlite::memory:".to_string());
    }
    // SQLx parses a URL and decodes its path once. A literal question
    // mark in a selected filename must never become a connection option.
    let path = database
        .split('/')
        .map(percent_encode_url_component)
        .collect::<Vec<_>>()
        .join("/");
    Ok(format!("sqlite://{path}"))
}

pub(super) fn sqlx_dsn(connection: &StoredConnection) -> Result<String, String> {
    match connection {
        StoredConnection::PostgreSQL(c) => {
            crate::postgres::connect_spec::validate_sqlx(c)?;
            if c.host.is_empty() || c.user.is_empty() {
                return Err("PostgreSQL host and user are required".to_string());
            }
            let port = c.effective_port();
            // ADR-0006: the DSN carries the same resolved TLS mode and
            // certificate paths as every other PG connect site. The
            // canonical PG sqlx path is `postgres::pool` which builds
            // `PgConnectOptions` directly; this string only serves the
            // sqlx-Any fallback below.
            let tls = crate::postgres::tls::ResolvedTls::from_postgres(c);
            let host = if c.host.starts_with('/') {
                percent_encode_url_component(&c.host)
            } else if let Ok(ip) = c.host.parse::<std::net::Ipv6Addr>() {
                format!("[{ip}]")
            } else if c.host.contains(['@', '?', '#', '/', '\\']) {
                return Err("Invalid PostgreSQL host".into());
            } else {
                c.host.clone()
            };

            Ok(format!(
                "postgres://{}@{}:{}/{}?{}&password={}",
                percent_encode_url_component(&c.user),
                host,
                port,
                percent_encode_url_component(&c.database),
                crate::postgres::tls::dsn_query(&tls, &c.host, percent_encode_url_component),
                // SQLx's URL parser treats `user:@host` as no password and
                // then consults `.pgpass`, whereas the `password` query key
                // is applied verbatim — so it alone carries the stored
                // value, including an intentionally empty one.
                percent_encode_url_component(&c.password)
            ))
        }
        StoredConnection::MySQL(c) => {
            if c.host.is_empty() || c.user.is_empty() {
                return Err("MySQL host and user are required".to_string());
            }
            let port = if c.port == 0 { 3306 } else { c.port };
            let mode = super::transport::mysql_mode(c)?;
            if c.options.tls_min_version.is_some() || c.options.tls_max_version.is_some() {
                return Err("Use the native MySQL session for TLS version bounds".into());
            }
            if c.options.mysql_server_key.is_some() || c.options.mysql_no_key_retrieval {
                return Err("Use the native MySQL session for RSA key options".into());
            }
            if c.options.mysql_clear_password {
                return Err("Use the native MySQL session for mysql_clear_password".into());
            }
            if c.options.mysql_hosts.is_some()
                || super::transport::mysql_selects_peer(&c.options)?
                || c.options
                    .server_name
                    .as_deref()
                    .is_some_and(|name| name != c.host)
                || (mode == "verify_identity" && c.options.tunnel_server_name.is_some())
            {
                return Err("Use the native MySQL session for server identity and routing".into());
            }
            let super::transport::MySqlEncoding::Utf8(charset, collation) =
                super::transport::mysql_encoding(&c.options)?
            else {
                return Err("Use the native MySQL session for legacy expression collations".into());
            };
            let host = if let Ok(ip) = c.host.parse::<std::net::Ipv6Addr>() {
                format!("[{ip}]")
            } else if c.host.contains(['/', '?', '#', '@', ':', '\\']) {
                return Err("Enter a MySQL host without a protocol, port or parameters".into());
            } else {
                c.host.clone()
            };
            let mut dsn = format!(
                "mysql://{}:{}@{host}:{port}/{}?ssl-mode={mode}",
                percent_encode_url_component(&c.user),
                percent_encode_url_component(&c.password),
                percent_encode_url_component(&c.database),
            );
            for (key, value) in [
                ("ssl-ca", &c.options.ca_path),
                ("ssl-cert", &c.options.client_cert),
                ("ssl-key", &c.options.client_key),
                ("socket", &c.options.mysql_socket),
                ("charset", &charset),
                ("collation", &collation),
                ("timezone", &c.options.mysql_time_zone),
            ] {
                if let Some(value) = value {
                    dsn.push('&');
                    dsn.push_str(key);
                    dsn.push('=');
                    dsn.push_str(&percent_encode_url_component(value));
                }
            }
            Ok(dsn)
        }
        StoredConnection::SQLite(c)
            if c.options.sqlcipher
                || !c.options.sqlite_attachments.is_empty()
                || !c.options.sqlite_extensions.is_empty() =>
        {
            Err("Use a native session for SQLCipher, attachments or extensions".into())
        }
        StoredConnection::SQLite(c) => sqlite_dsn(&c.database),
        StoredConnection::ClickHouse(_) => Err("ClickHouse uses HTTP client".to_string()),
        StoredConnection::Redis(_)
        | StoredConnection::SqlServer(_)
        | StoredConnection::Cassandra(_) => {
            unreachable!(
                "BUG: non-SQLx engine reached relational dispatch — router contract violated"
            )
        }
    }
}

fn percent_encode_url_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX[(byte >> 4) as usize] as char);
                encoded.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    encoded
}

fn stable_order_columns(structure: &TableStructure) -> Vec<String> {
    if let Some(primary_key) = &structure.primary_key {
        if !primary_key.is_empty() {
            return primary_key.clone();
        }
    }

    let non_nullable_columns = structure
        .columns
        .iter()
        .filter(|column| !column.nullable)
        .map(|column| column.name.as_str())
        .collect::<HashSet<_>>();

    let mut candidates = structure
        .indexes
        .iter()
        .filter(|index| {
            index.is_unique
                && !index.is_primary
                && !index.columns.is_empty()
                && index
                    .columns
                    .iter()
                    .all(|column| non_nullable_columns.contains(column.as_str()))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.columns
            .len()
            .cmp(&right.columns.len())
            .then_with(|| left.name.cmp(&right.name))
    });

    candidates
        .first()
        .map(|index| index.columns.clone())
        .unwrap_or_default()
}

fn quote_order_column(engine: &DatabaseEngine, column: &str) -> String {
    match engine {
        DatabaseEngine::PostgreSQL | DatabaseEngine::SQLite => crate::quote_double(column),
        DatabaseEngine::MySQL | DatabaseEngine::ClickHouse => crate::quote_backtick(column),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub(crate) fn build_paged_select_query(
    engine: &DatabaseEngine,
    select_columns: &str,
    qualified: &str,
    page_size: u32,
    offset: u64,
    structure: Option<&TableStructure>,
) -> String {
    let order_clause = structure
        .map(stable_order_columns)
        .filter(|columns| !columns.is_empty())
        .map(|columns| {
            let order_columns = columns
                .iter()
                .map(|column| quote_order_column(engine, column))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" ORDER BY {order_columns}")
        })
        .unwrap_or_default();

    format!(
        "SELECT {select_columns} FROM {qualified}{order_clause} LIMIT {page_size} OFFSET {offset}"
    )
}

fn value_to_string(row: &AnyRow, index: usize) -> String {
    use sqlx::TypeInfo;

    // Check the column type name to handle unsupported PostgreSQL types
    let column = &row.columns()[index];
    let type_name = column.type_info().name();

    // Handle PostgreSQL types not natively supported by the Any driver
    // by decoding them as text representation
    let unsupported_pg_types = [
        "BOOL",
        "TIMESTAMPTZ",
        "TIMESTAMP",
        "DATE",
        "TIME",
        "TIMETZ",
        "UUID",
        "JSON",
        "JSONB",
        "INTERVAL",
        "INET",
        "CIDR",
        "MACADDR",
    ];

    if unsupported_pg_types.contains(&type_name) {
        use sqlx::Row;
        use sqlx::ValueRef;
        if let Ok(raw_value) = row.try_get_raw(index) {
            if raw_value.is_null() {
                return "NULL".to_string();
            }
            if let Ok(s) = <&str as sqlx::Decode<sqlx::any::Any>>::decode(raw_value) {
                if type_name == "BOOL" {
                    return match s {
                        "t" | "true" | "1" => "true".to_string(),
                        "f" | "false" | "0" => "false".to_string(),
                        _ => s.to_string(),
                    };
                }
                return s.to_string();
            }
        }
        return "NULL".to_string();
    }

    if let Ok(value) = row.try_get::<Option<String>, _>(index) {
        return value.unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<i64>, _>(index) {
        return value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<i32>, _>(index) {
        return value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<i16>, _>(index) {
        return value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<f64>, _>(index) {
        return value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<bool>, _>(index) {
        return value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "NULL".to_string());
    }
    if let Ok(value) = row.try_get::<Option<Vec<u8>>, _>(index) {
        return value
            .map(|bytes| bytes_to_hex(&bytes))
            .unwrap_or_else(|| "NULL".to_string());
    }
    "NULL".to_string()
}

pub(super) fn row_to_strings(row: &AnyRow) -> Vec<String> {
    row.columns()
        .iter()
        .enumerate()
        .map(|(index, _)| value_to_string(row, index))
        .collect()
}

async fn fetch_rows(
    conn: &mut AnyConnection,
    query: &str,
    bind: Option<&str>,
) -> Result<Vec<Vec<String>>, String> {
    let mut builder = sqlx::query::<Any>(query);
    if let Some(value) = bind {
        builder = builder.bind(value);
    }
    let rows = builder
        .fetch_all(conn)
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows.iter().map(row_to_strings).collect())
}

async fn fetch_column(
    conn: &mut AnyConnection,
    query: &str,
    bind: Option<&str>,
) -> Result<Vec<String>, String> {
    Ok(fetch_rows(conn, query, bind)
        .await?
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .filter(|value| value != "NULL")
        .collect())
}

/// Open one sqlx-Any connection, mapping connect failures to the
/// actionable message shape. The shared entry point for every
/// MySQL / SQLite code path in this module and its siblings.
pub(super) async fn sqlx_connect(connection: &StoredConnection) -> Result<AnyConnection, String> {
    ensure_sqlx_drivers();
    let dsn = sqlx_dsn(connection)?;
    let options = AnyConnectOptions::from_str(&dsn).map_err(|error| error.to_string())?;
    let mut conn = AnyConnection::connect_with(&options)
        .await
        .map_err(|error| friendly_sqlx_error(error, connection.host(), connection.port()))?;
    if let StoredConnection::SQLite(sqlite) = connection {
        // SQLx Any only exposes SQLite options supported by its URL parser.
        // Apply explicit overrides before the first statement on each socket.
        let timeout = super::transport::busy_timeout(&sqlite.options)?.as_millis();
        if sqlite.options.busy_timeout_ms.is_some() {
            conn.execute(format!("PRAGMA busy_timeout = {timeout}").as_str())
                .await
                .map_err(|error| error.to_string())?;
        }
        for (name, value) in super::transport::sqlite::pragmas(&sqlite.options)? {
            conn.execute(format!("PRAGMA {name} = {value}").as_str())
                .await
                .map_err(|error| error.to_string())?;
        }
        if let Some(enabled) = sqlite.options.foreign_keys {
            conn.execute(if enabled {
                "PRAGMA foreign_keys = ON"
            } else {
                "PRAGMA foreign_keys = OFF"
            })
            .await
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(conn)
}

/// Run a query through sqlx-Any. The shared path for engines we don't
/// have a native driver for yet (MySQL, SQLite). PostgreSQL bypasses
/// this via the native `postgres::run_query` route in
/// [`run_query`] below; ClickHouse never reaches here.
async fn run_sqlx_any(connection: &StoredConnection, query: &str) -> Result<QueryResult, String> {
    let mut conn = sqlx_connect(connection).await?;
    let start = Instant::now();

    if should_fetch_rows(query) {
        let rows = sqlx::query::<Any>(query)
            .fetch_all(&mut conn)
            .await
            .map_err(|error| error.to_string())?;
        let columns = if let Some(row) = rows.first() {
            row.columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect::<Vec<_>>()
        } else {
            let describe = (&mut conn)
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
        let result = sqlx::query::<Any>(query)
            .execute(&mut conn)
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

async fn fetch_schema_explorer_sqlx(
    connection: &StoredConnection,
) -> Result<Vec<SchemaExplorer>, String> {
    if connection.engine() == DatabaseEngine::PostgreSQL {
        return Err(
            "PostgreSQL is unsupported by the legacy schema explorer; use load_pg_object_catalog"
                .to_string(),
        );
    }
    let mut conn = sqlx_connect(connection).await?;

    match connection.engine() {
        DatabaseEngine::PostgreSQL => unreachable!("handled before opening a legacy connection"),
        DatabaseEngine::MySQL => {
            if connection.database().trim().is_empty() {
                return Err("MySQL database is required".to_string());
            }
            let tables = fetch_column(
                &mut conn,
                "SELECT CAST(table_name AS CHAR) FROM information_schema.tables WHERE table_schema = ? AND table_type = 'BASE TABLE' ORDER BY table_name",
                Some(connection.database()),
            )
            .await?;
            let views = fetch_column(
                &mut conn,
                "SELECT CAST(table_name AS CHAR) FROM information_schema.views WHERE table_schema = ? ORDER BY table_name",
                Some(connection.database()),
            )
            .await?;
            Ok(vec![SchemaExplorer {
                name: connection.database().to_string(),
                tables,
                views,
                materialized_views: vec![],
                sequences: vec![],
                foreign_tables: vec![],
                functions: vec![],
                procedures: vec![],
                aggregate_functions: vec![],
                types: vec![],
                domains: vec![],
                extensions: vec![],
                event_triggers: vec![],
                roles: vec![],
                tablespaces: vec![],
            }])
        }
        DatabaseEngine::SQLite => {
            let rows = fetch_rows(
                &mut conn,
                "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
                None,
            )
            .await?;
            let mut tables = Vec::new();
            let mut views = Vec::new();
            for row in rows {
                let name = row.first().cloned().unwrap_or_default();
                let kind = row
                    .get(1)
                    .map(|value| value.to_lowercase())
                    .unwrap_or_default();
                if name.is_empty() || name == "NULL" {
                    continue;
                }
                if kind == "view" {
                    views.push(name);
                } else {
                    tables.push(name);
                }
            }
            Ok(vec![SchemaExplorer {
                name: "main".to_string(),
                tables,
                views,
                materialized_views: vec![],
                sequences: vec![],
                foreign_tables: vec![],
                functions: vec![],
                procedures: vec![],
                aggregate_functions: vec![],
                types: vec![],
                domains: vec![],
                extensions: vec![],
                event_triggers: vec![],
                roles: vec![],
                tablespaces: vec![],
            }])
        }
        DatabaseEngine::ClickHouse => {
            // Defensive: caller should have routed CH away before now.
            Err("ClickHouse does not use the sqlx-Any path".to_string())
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

/// Columns-only fallback for engines with no native introspection yet.
/// Probes the table with `SELECT * LIMIT 0` and reports column names with
/// empty type information. Capability flags surface the limitation to
/// the UI.
async fn fetch_table_structure_columns_only(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    let qualified = crate::qualified_table_name(&connection.engine(), schema, table);
    let probe = format!("SELECT * FROM {} LIMIT 0", qualified);
    let result = run_query(connection, &probe).await?;

    Ok(columns_only(result.columns))
}

pub(crate) fn columns_only(names: Vec<String>) -> TableStructure {
    let columns = names
        .into_iter()
        .enumerate()
        .map(|(index, name)| ColumnInfo {
            name,
            data_type: "unknown".to_string(),
            nullable: true,
            default_value: None,
            is_primary_key: false,
            ordinal_position: (index as i32) + 1,
            derivation_kind: None,
        })
        .collect();

    TableStructure {
        columns,
        primary_key: None,
        foreign_keys: Vec::new(),
        indexes: Vec::new(),
        constraints: Vec::new(),
        capabilities: StructureCapabilities {
            columns: true,
            primary_key: false,
            foreign_keys: false,
            indexes: false,
            constraints: false,
            can_insert_rows: false,
            can_update_rows: false,
            can_delete_rows: false,
            can_alter_schema: false,
            uniqueness_guarantee: "best-effort".to_string(),
            triggers: false,
            policies: false,
            privileges: false,
        },
        table_engine: None,
        partition_by: None,
        sample_by: None,
        triggers: Vec::new(),
        policies: Vec::new(),
        privileges: Vec::new(),
        row_security: None,
    }
}

// ---------------------------------------------------------------------------
// Public dispatch surface — relational only
// ---------------------------------------------------------------------------

/// Connect + `SELECT 1` to verify the connection is live and measure
/// latency. PostgreSQL must negotiate the configured route and transport
/// on a fresh connection even if the profile already has an idle pool.
pub async fn ping_connection(connection: &StoredConnection) -> Result<ConnectResult, String> {
    match connection.engine() {
        DatabaseEngine::ClickHouse => {
            let start = Instant::now();
            clickhouse::ping(connection).await?;
            Ok(ConnectResult {
                latency_ms: start.elapsed().as_millis() as u64,
                redis_capabilities: None,
            })
        }
        DatabaseEngine::PostgreSQL => {
            let start = Instant::now();
            postgres::ping(connection).await?;
            Ok(ConnectResult {
                latency_ms: start.elapsed().as_millis() as u64,
                redis_capabilities: None,
            })
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            let start = Instant::now();
            let _connection = sqlx_connect(connection).await?;
            Ok(ConnectResult {
                latency_ms: start.elapsed().as_millis() as u64,
                redis_capabilities: None,
            })
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

/// Run an ad-hoc query against the connection's engine. PostgreSQL uses
/// the native driver (for richer type coverage); ClickHouse uses HTTP;
/// MySQL/SQLite use sqlx-Any.
pub async fn run_query(connection: &StoredConnection, query: &str) -> Result<QueryResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::run_query(connection, query).await,
        DatabaseEngine::ClickHouse => clickhouse::run_query(connection, query).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => run_sqlx_any(connection, query).await,
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn load_schema_explorer(
    connection: &StoredConnection,
) -> Result<Vec<SchemaExplorer>, String> {
    match connection.engine() {
        DatabaseEngine::ClickHouse => clickhouse::fetch_schema_explorer(connection).await,
        DatabaseEngine::PostgreSQL | DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            fetch_schema_explorer_sqlx(connection).await
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn fetch_table_structure(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::fetch_table_structure(connection, schema, table).await
        }
        DatabaseEngine::ClickHouse => {
            clickhouse::fetch_table_structure(connection, schema, table).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            // Catalog introspection (columns, PK, FKs, indexes) — needed
            // by constraint-aware Table Seeding. Row-mutation
            // capabilities stay off; see `introspect::assemble`. Falls
            // back to the columns-only probe when the catalog is
            // unreadable (restricted grants, an unusual server build)
            // so the grid still renders.
            match introspect::fetch_table_structure(connection, schema, table).await {
                Ok(structure) => Ok(structure),
                Err(catalog_error) => fetch_table_structure_columns_only(connection, schema, table)
                    .await
                    .map_err(|_| {
                        format!(
                            "Structure inspection failed for {}: {}",
                            engine_name(&connection.engine()),
                            catalog_error
                        )
                    }),
            }
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn fetch_schema_relationships(
    connection: &StoredConnection,
    schema: &str,
) -> Result<SchemaRelationships, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::fetch_schema_relationships(connection, schema).await
        }
        DatabaseEngine::ClickHouse => {
            clickhouse::fetch_schema_relationships(connection, schema).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            // Empty rather than error — keeps the relationship-map panel
            // renderable on engines we haven't introspected yet.
            Ok(SchemaRelationships {
                tables: Vec::new(),
                foreign_keys: Vec::new(),
            })
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn fetch_table_schema_relationships(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<SchemaRelationships, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::fetch_table_schema_relationships(connection, schema, table).await
        }
        DatabaseEngine::ClickHouse | DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            Ok(SchemaRelationships {
                tables: Vec::new(),
                foreign_keys: Vec::new(),
            })
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn fetch_database_overview_stats(
    connection: &StoredConnection,
) -> Result<DatabaseOverviewStats, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::load_database_overview_stats(connection).await,
        DatabaseEngine::ClickHouse => clickhouse::fetch_database_overview_stats(connection).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => Err(not_implemented_yet(
            &connection.engine(),
            "Database overview stats",
        )),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

/// Per-relation stats for the Tables + Schemas sub-tabs. Postgres-only
/// in Phase 1; other relational engines return an empty list so the
/// Tables sub-tab on MySQL / SQLite / ClickHouse can still render
/// schema/name/kind columns from `schemaExplorer` without the call
/// surfacing an error to the user. The Schemas sub-tab is gated to
/// Postgres in the UI.
pub async fn fetch_relation_stats(
    connection: &StoredConnection,
) -> Result<Vec<RelationInfo>, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::load_relation_stats(connection).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            Ok(Vec::new())
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

/// Server-info snapshot for the Details sub-tab — pg_settings, pg_extension,
/// plus server version / encoding / locale / timezone. Postgres-only;
/// other relational engines return an explicit not-implemented error
/// since the UI gates the Details sub-tab to PG and never calls this.
pub async fn fetch_server_details(connection: &StoredConnection) -> Result<ServerDetails, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::load_server_details(connection).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            Err(not_implemented_yet(&connection.engine(), "Server details"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn fetch_admin_snapshot(
    connection: &StoredConnection,
) -> Result<PgAdminSnapshot, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::load_admin_snapshot(connection).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            Err(not_implemented_yet(&connection.engine(), "Admin tools"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn cancel_backend(
    connection: &StoredConnection,
    pid: i32,
) -> Result<PgBackendActionResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::cancel_backend(connection, pid).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            Err(not_implemented_yet(&connection.engine(), "Backend cancel"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn terminate_backend(
    connection: &StoredConnection,
    pid: i32,
) -> Result<PgBackendActionResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::terminate_backend(connection, pid).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => Err(
            not_implemented_yet(&connection.engine(), "Backend terminate"),
        ),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn execute_ddl(
    connection: &StoredConnection,
    sql: &str,
) -> Result<ExecuteDdlResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::execute_ddl(connection, sql).await,
        DatabaseEngine::ClickHouse => clickhouse::execute_ddl(connection, sql).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            Err(not_implemented_yet(&connection.engine(), "DDL execution"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn export_ddl(
    connection: &StoredConnection,
    scope: &str,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<ExportDdlResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::export_ddl(connection, scope, schema, table).await,
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            Err(not_implemented_yet(&connection.engine(), "DDL export"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn refresh_materialized_view(
    connection: &StoredConnection,
    schema: &str,
    view: &str,
    concurrently: bool,
) -> Result<ExecuteDdlResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::refresh_materialized_view(connection, schema, view, concurrently).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => Err(
            not_implemented_yet(&connection.engine(), "Materialized view refresh"),
        ),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn run_maintenance(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    action: &str,
) -> Result<ExecuteDdlResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::run_maintenance(connection, schema, table, action).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => Err(
            not_implemented_yet(&connection.engine(), "Table maintenance"),
        ),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn commit_cell_edits(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    edits: &[CellEdit],
) -> Result<CommitCellEditsResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::commit_cell_edits(connection, schema, table, edits).await
        }
        DatabaseEngine::ClickHouse => {
            clickhouse::commit_cell_edits(connection, schema, table, edits).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => Err(not_implemented_yet(
            &connection.engine(),
            "Cell edit commit",
        )),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn insert_row(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    values: &[CellEditKeyValue],
) -> Result<InsertRowResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::insert_row(connection, schema, table, values).await,
        DatabaseEngine::ClickHouse => {
            clickhouse::insert_row(connection, schema, table, values).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            Err(not_implemented_yet(&connection.engine(), "Row insert"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn seed_table_with<F>(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    row_count: u32,
    seed: u64,
    specs: &[crate::SeedColumnSpec],
    options: &crate::SeedOptions,
    report_progress: F,
) -> Result<crate::SeedTableResult, String>
where
    F: Fn(u64) + Send + Sync,
{
    match connection.engine() {
        DatabaseEngine::PostgreSQL => {
            postgres::seed_table_with(
                connection,
                schema,
                table,
                row_count,
                seed,
                specs,
                options,
                report_progress,
            )
            .await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            seed::seed_table_with(
                connection,
                schema,
                table,
                row_count,
                seed,
                specs,
                options,
                report_progress,
            )
            .await
        }
        DatabaseEngine::ClickHouse => {
            clickhouse::seed_table_with(
                connection,
                schema,
                table,
                row_count,
                seed,
                specs,
                options,
                report_progress,
            )
            .await
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn import_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Vec<Option<String>>],
    use_copy: bool,
) -> Result<ImportRowsResult, String> {
    if rows.is_empty() {
        return Ok(ImportRowsResult {
            runtime_ms: 0,
            rows_affected: 0,
        });
    }
    match connection.engine() {
        DatabaseEngine::PostgreSQL if use_copy => {
            postgres::copy_import_rows(connection, schema, table, columns, rows).await
        }
        DatabaseEngine::PostgreSQL => {
            postgres::import_rows(connection, schema, table, columns, rows).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite | DatabaseEngine::ClickHouse => {
            let start = Instant::now();
            let mut rows_affected = 0;
            for row in rows {
                let values = columns
                    .iter()
                    .zip(row.iter())
                    .map(|(column, value)| CellEditKeyValue {
                        column: column.clone(),
                        value: value.clone(),
                    })
                    .collect::<Vec<_>>();
                rows_affected += insert_row(connection, schema, table, &values)
                    .await?
                    .rows_affected;
            }
            Ok(ImportRowsResult {
                runtime_ms: start.elapsed().as_millis() as u64,
                rows_affected,
            })
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

pub async fn copy_table_rows(
    source: &StoredConnection,
    destination: &StoredConnection,
    source_schema: &str,
    source_table: &str,
    destination_schema: &str,
    destination_table: &str,
    page_size: u32,
) -> Result<CopyTableResult, String> {
    let start = Instant::now();
    let source_qualified =
        crate::qualified_table_name(&source.engine(), source_schema, source_table);
    let destination_structure =
        fetch_table_structure(destination, destination_schema, destination_table).await?;
    let source_structure = fetch_table_structure(source, source_schema, source_table)
        .await
        .ok();
    let columns = destination_structure
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect::<Vec<_>>();
    let select_columns = columns
        .iter()
        .map(|column| match source.engine() {
            DatabaseEngine::PostgreSQL | DatabaseEngine::SQLite => crate::quote_double(column),
            DatabaseEngine::MySQL | DatabaseEngine::ClickHouse => crate::quote_backtick(column),
            DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
                unreachable!("BUG: non-SQLx engine reached relational dispatch")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let page_size = page_size.clamp(1, 1000);
    let mut offset = 0_u64;
    let mut rows_copied = 0_u64;
    loop {
        let sql = build_paged_select_query(
            &source.engine(),
            &select_columns,
            &source_qualified,
            page_size,
            offset,
            source_structure.as_ref(),
        );
        let result = run_query(source, &sql).await?;
        if result.rows.is_empty() {
            break;
        }
        let rows = result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| {
                        if value == "NULL" {
                            None
                        } else {
                            Some(value.clone())
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        rows_copied += import_rows(
            destination,
            destination_schema,
            destination_table,
            &columns,
            &rows,
            false,
        )
        .await?
        .rows_affected;
        if result.rows.len() < page_size as usize {
            break;
        }
        offset += page_size as u64;
    }
    Ok(CopyTableResult {
        runtime_ms: start.elapsed().as_millis() as u64,
        rows_copied,
    })
}

pub async fn delete_rows(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
    rows: &[Vec<CellEditKeyValue>],
) -> Result<DeleteRowsResult, String> {
    match connection.engine() {
        DatabaseEngine::PostgreSQL => postgres::delete_rows(connection, schema, table, rows).await,
        DatabaseEngine::ClickHouse => {
            clickhouse::delete_rows(connection, schema, table, rows).await
        }
        DatabaseEngine::MySQL | DatabaseEngine::SQLite => {
            Err(not_implemented_yet(&connection.engine(), "Row delete"))
        }
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

/// Async mutation polling — ClickHouse-only today (PG mutations are
/// synchronous; MySQL/SQLite haven't grown async mutations).
pub async fn poll_mutation_status(
    connection: &StoredConnection,
    database: &str,
    table: &str,
    mutation_ids: &[String],
) -> Result<Vec<MutationStatus>, String> {
    match connection.engine() {
        DatabaseEngine::ClickHouse => {
            clickhouse::poll_mutations(connection, database, table, mutation_ids).await
        }
        DatabaseEngine::PostgreSQL | DatabaseEngine::MySQL | DatabaseEngine::SQLite => Err(
            not_implemented_yet(&connection.engine(), "Mutation polling"),
        ),
        DatabaseEngine::Redis | DatabaseEngine::SqlServer | DatabaseEngine::Cassandra => {
            unreachable!("BUG: non-SQLx engine reached relational dispatch")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::ConnectOptions as _;
    use std::io;
    use std::io::Write as _;

    fn sqlite_memory_connection() -> StoredConnection {
        StoredConnection::SQLite(crate::SqliteStoredConnection {
            options: Default::default(),
            organization: Default::default(),
            id: "sqlite".to_string(),
            name: "SQLite".to_string(),
            database: ":memory:".to_string(),
            host: String::new(),
            port: 0,
            user: String::new(),
            password: String::new(),
            role: "admin".to_string(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            read_only: false,
            last_activity_at: None,
        })
    }

    fn postgres_connection(user: &str, password: &str, database: &str) -> StoredConnection {
        StoredConnection::PostgreSQL(crate::PgStoredConnection {
            organization: Default::default(),
            id: "pg".to_string(),
            name: "Postgres".to_string(),
            database: database.to_string(),
            host: "db.example".to_string(),
            port: 0,
            user: user.to_string(),
            password: password.to_string(),
            role: "admin".to_string(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            read_only: false,
            last_activity_at: None,
            ssl: false,
            tls_options: None,
            driver_options: None,
            ssh_tunnel: crate::SshTunnelConfig::default(),
        })
    }

    fn mysql_connection(user: &str, password: &str, database: &str) -> StoredConnection {
        StoredConnection::MySQL(crate::MySqlStoredConnection {
            options: Default::default(),
            organization: Default::default(),
            id: "mysql".to_string(),
            name: "MySQL".to_string(),
            database: database.to_string(),
            host: "db.example".to_string(),
            port: 0,
            user: user.to_string(),
            password: password.to_string(),
            role: "admin".to_string(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            read_only: false,
            last_activity_at: None,
            ssl: true,
            ssh_tunnel: crate::SshTunnelConfig::default(),
        })
    }

    fn column(name: &str, nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: "text".to_string(),
            nullable,
            default_value: None,
            is_primary_key: false,
            ordinal_position: 1,
            derivation_kind: None,
        }
    }

    fn unique_index(name: &str, columns: Vec<&str>) -> crate::IndexInfo {
        crate::IndexInfo {
            name: name.to_string(),
            columns: columns.into_iter().map(str::to_string).collect(),
            is_unique: true,
            is_primary: false,
            method: None,
        }
    }

    fn structure(
        columns: Vec<ColumnInfo>,
        primary_key: Option<Vec<&str>>,
        indexes: Vec<crate::IndexInfo>,
    ) -> TableStructure {
        TableStructure {
            columns,
            primary_key: primary_key
                .map(|columns| columns.into_iter().map(str::to_string).collect()),
            foreign_keys: Vec::new(),
            indexes,
            constraints: Vec::new(),
            capabilities: StructureCapabilities {
                columns: true,
                primary_key: true,
                foreign_keys: true,
                indexes: true,
                constraints: true,
                can_insert_rows: true,
                can_update_rows: true,
                can_delete_rows: true,
                can_alter_schema: true,
                uniqueness_guarantee: "exact".to_string(),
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

    fn io_error(kind: io::ErrorKind, msg: &str) -> sqlx::Error {
        sqlx::Error::Io(io::Error::new(kind, msg))
    }

    #[tokio::test]
    async fn sqlite_filename_is_literal_even_if_it_looks_like_a_mode_parameter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("space # %3F 库?mode=memory");
        let direct = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut file = sqlx::ConnectOptions::connect(&direct).await.unwrap();
        sqlx::query("CREATE TABLE selected(id INTEGER)")
            .execute(&mut file)
            .await
            .unwrap();
        drop(file);
        let mut connection = sqlite_memory_connection();
        let StoredConnection::SQLite(c) = &mut connection else {
            unreachable!()
        };
        c.database = path.to_string_lossy().into_owned();
        let result = run_sqlx_any(&connection, "SELECT id FROM selected")
            .await
            .unwrap();
        assert_eq!(result.columns, vec!["id"]);
    }

    #[tokio::test]
    async fn sqlx_any_zero_row_query_preserves_column_names() {
        let result = run_sqlx_any(
            &sqlite_memory_connection(),
            "SELECT 1 AS id, 'Ada' AS name WHERE 0",
        )
        .await
        .expect("query should succeed");

        assert_eq!(result.columns, vec!["id".to_string(), "name".to_string()]);
        assert!(result.rows.is_empty());
        assert_eq!(result.row_count, 0);
    }

    #[test]
    fn postgres_dsn_percent_encodes_url_components() {
        let dsn = sqlx_dsn(&postgres_connection("user@name", "p:a/s%", "app/db"))
            .expect("dsn should build");

        assert_eq!(
            dsn,
            "postgres://user%40name@db.example:5432/app%2Fdb?sslmode=disable&password=p%3Aa%2Fs%25"
        );
    }

    #[test]
    fn postgres_dsn_refuses_to_weaken_tunneled_verify_full() {
        let mut connection = postgres_connection("user", "password", "database");
        let StoredConnection::PostgreSQL(pg) = &mut connection else {
            unreachable!()
        };
        pg.host = "127.0.0.1".into();
        pg.tls_options = Some(crate::PgTlsOptions {
            mode: crate::PgTlsMode::VerifyFull,
            server_name: Some("db.internal".into()),
            ..Default::default()
        });

        assert!(sqlx_dsn(&connection).unwrap_err().contains("TLS name"));
    }

    #[test]
    fn postgres_socket_directory_survives_url_parsing() {
        let mut connection = postgres_connection("user", "pw", "db");
        let StoredConnection::PostgreSQL(pg) = &mut connection else {
            unreachable!()
        };
        pg.host = "/tmp/pg test".into();
        pg.ssl = false;
        pg.tls_options = Some(crate::PgTlsOptions {
            mode: crate::PgTlsMode::Disable,
            ..Default::default()
        });
        let dsn = sqlx_dsn(&connection).unwrap();
        let options = sqlx::postgres::PgConnectOptions::from_str(&dsn).unwrap();
        assert_eq!(
            options.get_socket().map(|p| p.as_path()),
            Some(std::path::Path::new("/tmp/pg test"))
        );
    }

    #[test]
    fn postgres_dsn_options_do_not_inherit_credentials_tls_or_options() {
        const CHILD: &str = "DBUNK_TEST_AMBIENT_DSN_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut passfile = tempfile::NamedTempFile::new().expect("temporary pgpass");
            writeln!(
                passfile,
                "db.example:5432:database:user:ambient-pgpass-password"
            )
            .expect("write pgpass");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dispatch::relational::tests::postgres_dsn_options_do_not_inherit_credentials_tls_or_options",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PGPASSWORD", "ambient-password")
                .env("PGPASSFILE", passfile.path())
                .env("PGOPTIONS", "-c role=ambient_role")
                .env("PGSSLCERT", "/ambient/client.crt")
                .env("PGSSLKEY", "/ambient/client.key")
                .env("PGSSLROOTCERT", "/ambient/root.crt")
                .status()
                .expect("run isolated ambient-environment regression test");
            assert!(status.success(), "isolated regression test failed");
            return;
        }

        assert_eq!(
            std::env::var("PGPASSWORD").as_deref(),
            Ok("ambient-password")
        );
        // The app runs this once from `run()` before any worker thread; the
        // re-exec'd child for this test never enters `run()`.
        crate::postgres::tls::prepare_sqlx_environment();
        let dsn = sqlx_dsn(&postgres_connection("user", "", "database")).expect("dsn should build");
        for key in crate::postgres::tls::SQLX_INHERITED_OVERRIDES {
            assert!(
                std::env::var_os(key).is_none(),
                "{key} was not neutralized before option construction"
            );
        }
        let options = sqlx::postgres::PgConnectOptions::from_str(&dsn)
            .expect("PostgreSQL should parse the SQLx-Any DSN");
        let url = options.to_url_lossy();
        let debug = format!("{options:?}");

        assert_ne!(url.password(), Some("ambient-password"));
        assert!(debug.contains("password: Some(\"\")"), "{debug}");
        assert_eq!(options.get_options(), None);
        for ambient in [
            "ambient-password",
            "ambient-pgpass-password",
            "/ambient/pgpass",
            "ambient_role",
            "/ambient/client.crt",
            "/ambient/client.key",
            "/ambient/root.crt",
        ] {
            assert!(!debug.contains(ambient), "inherited {ambient}: {debug}");
        }
    }

    #[test]
    fn mysql_dsn_percent_encodes_url_components() {
        let dsn =
            sqlx_dsn(&mysql_connection("user@name", "p:a/s%", "app/db")).expect("dsn should build");

        assert_eq!(
            dsn,
            "mysql://user%40name:p%3Aa%2Fs%25@db.example:3306/app%2Fdb?ssl-mode=preferred"
        );
    }

    #[test]
    fn mysql_catalog_cannot_bypass_native_peer_selection() {
        let mut connection = mysql_connection("user", "", "app");
        for (balance, target) in [
            (true, None),
            (false, Some("read-write")),
            (false, Some("read-only")),
        ] {
            let StoredConnection::MySQL(mysql) = &mut connection else {
                unreachable!()
            };
            mysql.options.mysql_balance_hosts = balance;
            mysql.options.mysql_target = target.map(str::to_owned);
            assert!(sqlx_dsn(&connection).is_err());
        }
    }

    #[test]
    fn mysql_catalog_options_escape_socket_paths_and_signed_time_offsets() {
        let mut connection = mysql_connection("user", "", "app");
        let StoredConnection::MySQL(mysql) = &mut connection else {
            unreachable!()
        };
        mysql.options.mysql_socket = Some("/tmp/main & replica.sock".into());
        mysql.options.mysql_time_zone = Some("+05:30".into());
        mysql.options.mysql_collation = Some("utf8mb4_bin".into());
        let dsn = sqlx_dsn(&connection).unwrap();
        let options = sqlx::mysql::MySqlConnectOptions::from_str(&dsn).unwrap();
        assert_eq!(
            options.get_socket().unwrap().as_path(),
            std::path::Path::new("/tmp/main & replica.sock")
        );
        assert_eq!(options.get_collation(), Some("utf8mb4_bin"));
        assert!(dsn.contains("timezone=%2B05%3A30"));
    }

    #[test]
    fn mysql_legacy_dsn_preserves_verification_and_escapes_certificate_paths() {
        let mut connection = mysql_connection("user", "", "app");
        let StoredConnection::MySQL(mysql) = &mut connection else {
            unreachable!()
        };
        mysql.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyIdentity);
        mysql.options.ca_path = Some("/private/ca & roots.pem".into());
        mysql.options.client_cert = Some("/client.pem".into());
        mysql.options.client_key = Some("/key?ssl-mode=disabled".into());
        let dsn = sqlx_dsn(&connection).unwrap();
        let options = sqlx::mysql::MySqlConnectOptions::from_str(&dsn).unwrap();
        assert!(matches!(
            options.get_ssl_mode(),
            sqlx::mysql::MySqlSslMode::VerifyIdentity
        ));
        assert!(dsn.ends_with("ssl-ca=%2Fprivate%2Fca%20%26%20roots.pem&ssl-cert=%2Fclient.pem&ssl-key=%2Fkey%3Fssl-mode%3Ddisabled"));
    }

    #[test]
    fn paged_select_orders_by_primary_key() {
        let structure = structure(
            vec![column("tenant_id", false), column("user_id", false)],
            Some(vec!["tenant_id", "user_id"]),
            Vec::new(),
        );

        let query = build_paged_select_query(
            &DatabaseEngine::PostgreSQL,
            "*",
            "\"public\".\"users\"",
            50,
            100,
            Some(&structure),
        );

        assert_eq!(
            query,
            "SELECT * FROM \"public\".\"users\" ORDER BY \"tenant_id\", \"user_id\" LIMIT 50 OFFSET 100"
        );
    }

    #[test]
    fn paged_select_uses_smallest_non_nullable_unique_index() {
        let structure = structure(
            vec![
                column("id", true),
                column("email", false),
                column("tenant_id", false),
                column("slug", false),
            ],
            None,
            vec![
                unique_index("uniq_tenant_slug", vec!["tenant_id", "slug"]),
                unique_index("uniq_email", vec!["email"]),
            ],
        );

        let query = build_paged_select_query(
            &DatabaseEngine::MySQL,
            "*",
            "`accounts`",
            25,
            0,
            Some(&structure),
        );

        assert_eq!(
            query,
            "SELECT * FROM `accounts` ORDER BY `email` LIMIT 25 OFFSET 0"
        );
    }

    #[test]
    fn paged_select_skips_nullable_unique_index() {
        let structure = structure(
            vec![column("email", true)],
            None,
            vec![unique_index("uniq_email", vec!["email"])],
        );

        let query = build_paged_select_query(
            &DatabaseEngine::PostgreSQL,
            "*",
            "\"users\"",
            25,
            0,
            Some(&structure),
        );

        assert_eq!(query, "SELECT * FROM \"users\" LIMIT 25 OFFSET 0");
    }

    #[test]
    fn connection_refused_explains_what_to_check() {
        let msg = friendly_sqlx_error(
            io_error(io::ErrorKind::ConnectionRefused, "Connection refused"),
            "localhost",
            5433,
        );
        assert!(msg.contains("localhost:5433"));
        assert!(msg.contains("connection refused"));
        assert!(msg.contains("listening on this port"));
        assert!(!msg.contains("os error"));
    }

    #[test]
    fn timed_out_mentions_firewall() {
        let msg = friendly_sqlx_error(
            io_error(io::ErrorKind::TimedOut, "operation timed out"),
            "10.0.0.1",
            5432,
        );
        assert!(msg.contains("10.0.0.1:5432"));
        assert!(msg.contains("timed out"));
        assert!(msg.contains("firewall"));
    }

    #[test]
    fn dns_failure_text_is_recognised() {
        let msg = friendly_sqlx_error(
            io_error(
                io::ErrorKind::Other,
                "failed to lookup address information: nodename nor servname provided",
            ),
            "no-such-host.invalid",
            5432,
        );
        assert!(msg.contains("Could not resolve hostname"));
        assert!(msg.contains("no-such-host.invalid"));
    }

    #[test]
    fn port_zero_is_omitted_from_endpoint() {
        let msg = friendly_sqlx_error(
            io_error(io::ErrorKind::ConnectionRefused, "Connection refused"),
            "db.example.com",
            0,
        );
        assert!(msg.contains("db.example.com"));
        assert!(!msg.contains(":0"));
    }

    #[test]
    fn unknown_io_error_falls_back_with_endpoint_context() {
        let msg = friendly_sqlx_error(
            io_error(io::ErrorKind::PermissionDenied, "permission denied"),
            "host",
            1234,
        );
        assert!(msg.contains("host:1234"));
        assert!(msg.contains("permission denied"));
    }
}
