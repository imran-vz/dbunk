//! Plan 031 step 4: redacted native connection records for every engine.
//! PostgreSQL keeps its dedicated form; MySQL, SQLite, ClickHouse and Redis
//! map onto the existing `StoredConnection` variants, storage rows and
//! credential journal. Secrets are separate inputs and never appear here.
use super::{
    environment_of, safe_mode_of, stored_environment, stored_safe_mode, tunnel_config,
    validate_text, validate_tunnel_fields, DevelopmentEnvironment, DevelopmentPostgresConnection,
    DevelopmentSafeMode, DevelopmentSshTunnel,
};
use crate::StoredConnection;
use serde::{Deserialize, Serialize};

const NAME_LIMIT: usize = 256;
const PATH_LIMIT: usize = 4096;
const URL_PATH_LIMIT: usize = 1024;

/// One editable connection record per engine. Internally tagged on `engine`
/// with the `DatabaseEngine` spellings; each variant rejects unknown fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "engine")]
pub enum DevelopmentEngineConnection {
    PostgreSQL(DevelopmentPostgresConnection),
    MySQL(DevelopmentMySqlConnection),
    SQLite(DevelopmentSqliteConnection),
    ClickHouse(DevelopmentClickHouseConnection),
    Redis(DevelopmentRedisConnection),
    #[serde(rename = "SQL Server")]
    SqlServer(DevelopmentRemoteConnection),
    Cassandra(DevelopmentRemoteConnection),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopmentMySqlConnection {
    #[serde(default)]
    pub options: crate::AdapterOptions,
    pub name: String,
    pub host: String,
    pub port: u16,
    /// Optional default schema; empty connects without one.
    pub database: String,
    pub user: String,
    pub environment: DevelopmentEnvironment,
    pub safe_mode: DevelopmentSafeMode,
    pub read_only: bool,
    /// Negotiate TLS when the server offers it (`ssl-mode=preferred`).
    pub ssl: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_tunnel: Option<DevelopmentSshTunnel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopmentSqliteConnection {
    #[serde(default)]
    pub options: crate::AdapterOptions,
    pub name: String,
    /// Absolute path or :memory:. Only the explicit create action creates a file.
    pub path: String,
    pub environment: DevelopmentEnvironment,
    pub safe_mode: DevelopmentSafeMode,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopmentClickHouseConnection {
    #[serde(default)]
    pub options: crate::AdapterOptions,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub environment: DevelopmentEnvironment,
    pub safe_mode: DevelopmentSafeMode,
    pub read_only: bool,
    /// HTTPS transport; the default port becomes 8443 instead of 8123.
    pub use_https: bool,
    /// Optional proxy path prefix such as `/clickhouse`. Empty = root.
    pub url_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_tunnel: Option<DevelopmentSshTunnel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopmentRedisConnection {
    #[serde(default)]
    pub options: crate::AdapterOptions,
    pub name: String,
    pub host: String,
    pub port: u16,
    /// Logical database selected after connect.
    pub db_number: u8,
    /// ACL user; empty uses the default user.
    pub user: String,
    pub environment: DevelopmentEnvironment,
    pub safe_mode: DevelopmentSafeMode,
    pub read_only: bool,
    pub use_tls: bool,
    /// Only meaningful with `use_tls`.
    pub verify_tls_cert: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_tunnel: Option<DevelopmentSshTunnel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopmentRemoteConnection {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub environment: DevelopmentEnvironment,
    pub safe_mode: DevelopmentSafeMode,
    pub read_only: bool,
    pub use_tls: bool,
    pub verify_tls_cert: bool,
    #[serde(default)]
    pub options: crate::AdapterOptions,
    pub ssh_tunnel: Option<DevelopmentSshTunnel>,
}

/// Display summary shared by every engine. No secret or TLS material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevelopmentEndpoint {
    /// Network host; empty for SQLite.
    pub host: String,
    /// Effective port. None for local files or named-instance discovery.
    pub port: Option<u16>,
    /// Database name, SQLite file path, or Redis logical database number.
    pub database: String,
    pub user: String,
}

impl DevelopmentEndpoint {
    /// Compact single-line label for lists: `host:port/database` or the path.
    pub fn label(&self) -> String {
        match self.port {
            None if !self.host.is_empty() => {
                if self.database.is_empty() {
                    self.host.clone()
                } else {
                    format!("{}/{}", self.host, self.database)
                }
            }
            None => self.database.clone(),
            Some(port) if self.database.is_empty() => format!("{}:{port}", self.host),
            Some(port) => format!("{}:{port}/{}", self.host, self.database),
        }
    }
}

impl DevelopmentEngineConnection {
    /// The `DatabaseEngine` spelling, matching `DevelopmentConnection::engine`.
    pub fn engine(&self) -> &'static str {
        match self {
            Self::PostgreSQL(_) => "PostgreSQL",
            Self::MySQL(_) => "MySQL",
            Self::SQLite(_) => "SQLite",
            Self::ClickHouse(_) => "ClickHouse",
            Self::Redis(_) => "Redis",
            Self::SqlServer(_) => "SQL Server",
            Self::Cassandra(_) => "Cassandra",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::PostgreSQL(c) => &c.name,
            Self::MySQL(c) => &c.name,
            Self::SqlServer(c) | Self::Cassandra(c) => &c.name,
            Self::SQLite(c) => &c.name,
            Self::ClickHouse(c) => &c.name,
            Self::Redis(c) => &c.name,
        }
    }

    pub fn environment(&self) -> DevelopmentEnvironment {
        match self {
            Self::PostgreSQL(c) => c.environment,
            Self::MySQL(c) => c.environment,
            Self::SqlServer(c) | Self::Cassandra(c) => c.environment,
            Self::SQLite(c) => c.environment,
            Self::ClickHouse(c) => c.environment,
            Self::Redis(c) => c.environment,
        }
    }

    pub fn endpoint(&self) -> DevelopmentEndpoint {
        let network = |host: &str, port: u16, database: String, user: &str| DevelopmentEndpoint {
            host: host.into(),
            port: Some(port),
            database,
            user: user.into(),
        };
        match self {
            Self::PostgreSQL(c) => network(&c.host, c.port, c.database.clone(), &c.user),
            Self::MySQL(c) => network(&c.host, c.port, c.database.clone(), &c.user),
            Self::SqlServer(c) if c.host.contains('\\') => DevelopmentEndpoint {
                host: c.host.clone(),
                port: None,
                database: c.database.clone(),
                user: c.user.clone(),
            },
            Self::Cassandra(c) if c.options.cassandra_bundle.is_some() => DevelopmentEndpoint {
                host: "Secure connect bundle".into(),
                port: None,
                database: c.database.clone(),
                user: c.user.clone(),
            },
            Self::SqlServer(c) | Self::Cassandra(c) => {
                network(&c.host, c.port, c.database.clone(), &c.user)
            }
            Self::ClickHouse(c) => network(&c.host, c.port, c.database.clone(), &c.user),
            Self::Redis(c) => network(&c.host, c.port, c.db_number.to_string(), &c.user),
            Self::SQLite(c) => DevelopmentEndpoint {
                host: String::new(),
                port: None,
                database: c.path.clone(),
                user: String::new(),
            },
        }
    }

    pub(super) fn from_stored(connection: &StoredConnection) -> Self {
        let port = connection.effective_port();
        match connection {
            StoredConnection::PostgreSQL(pg) => {
                Self::PostgreSQL(DevelopmentPostgresConnection::from_stored(pg))
            }
            StoredConnection::MySQL(c) => Self::MySQL(DevelopmentMySqlConnection {
                options: c.options.clone(),
                name: c.name.clone(),
                host: c.host.clone(),
                port,
                database: c.database.clone(),
                user: c.user.clone(),
                environment: environment_of(c.environment),
                safe_mode: safe_mode_of(c.safe_mode),
                read_only: c.read_only,
                ssl: c.ssl,
                ssh_tunnel: DevelopmentSshTunnel::from_config(&c.ssh_tunnel),
            }),
            StoredConnection::SQLite(c) => Self::SQLite(DevelopmentSqliteConnection {
                options: c.options.clone(),
                name: c.name.clone(),
                path: c.database.clone(),
                environment: environment_of(c.environment),
                safe_mode: safe_mode_of(c.safe_mode),
                read_only: c.read_only,
            }),
            StoredConnection::ClickHouse(c) => Self::ClickHouse(DevelopmentClickHouseConnection {
                options: c.options.clone(),
                name: c.name.clone(),
                host: c.host.clone(),
                port,
                database: c.database.clone(),
                user: c.user.clone(),
                environment: environment_of(c.environment),
                safe_mode: safe_mode_of(c.safe_mode),
                read_only: c.read_only,
                use_https: c.use_https,
                url_path: c.url_path.clone(),
                ssh_tunnel: DevelopmentSshTunnel::from_config(&c.ssh_tunnel),
            }),
            StoredConnection::SqlServer(c) | StoredConnection::Cassandra(c) => {
                let settings = DevelopmentRemoteConnection {
                    name: c.name.clone(),
                    host: c.host.clone(),
                    port,
                    database: c.database.clone(),
                    user: c.user.clone(),
                    environment: environment_of(c.environment),
                    safe_mode: safe_mode_of(c.safe_mode),
                    read_only: c.read_only,
                    use_tls: c.use_tls,
                    verify_tls_cert: c.verify_tls_cert,
                    options: c.options.clone(),
                    ssh_tunnel: DevelopmentSshTunnel::from_config(&c.ssh_tunnel),
                };
                if matches!(connection, StoredConnection::SqlServer(_)) {
                    Self::SqlServer(settings)
                } else {
                    Self::Cassandra(settings)
                }
            }
            StoredConnection::Redis(c) => Self::Redis(DevelopmentRedisConnection {
                options: c.options.clone(),
                name: c.name.clone(),
                host: c.host.clone(),
                port,
                db_number: c.db_number,
                user: c.user.clone(),
                environment: environment_of(c.environment),
                safe_mode: safe_mode_of(c.safe_mode),
                read_only: c.read_only,
                use_tls: c.use_tls,
                verify_tls_cert: c.verify_tls_cert,
                ssh_tunnel: DevelopmentSshTunnel::from_config(&c.ssh_tunnel),
            }),
        }
    }

    /// Validates the form and builds the stored record. `previous` supplies
    /// columns the form does not edit (role, activity, organization, disabled
    /// route options and SQLite sentinel columns). A saved record keeps its
    /// engine; switching engines means creating a new connection.
    pub(in crate::backend) fn into_stored(
        self,
        id: String,
        previous: Option<&StoredConnection>,
    ) -> Result<StoredConnection, String> {
        if let Some(previous) = previous {
            if previous.engine().as_str() != self.engine() {
                return Err(
                    "A saved connection cannot change engine; create a new connection instead"
                        .into(),
                );
            }
        }
        let role = previous
            .map_or("read/write", StoredConnection::role)
            .to_owned();
        let last_activity_at = previous
            .and_then(StoredConnection::last_activity_at)
            .map(str::to_owned);
        let organization = previous
            .map(|value| value.organization().clone())
            .unwrap_or_default();
        let sql_server = matches!(&self, Self::SqlServer(_));
        let connection = match self {
            Self::SqlServer(form) | Self::Cassandra(form) => {
                validate_network(&form.name, &form.host, form.port)?;
                validate_text(&form.user, NAME_LIMIT)?;
                validate_text(&form.database, NAME_LIMIT)?;
                let remote = crate::RemoteStoredConnection {
                    id,
                    name: form.name.trim().into(),
                    host: form.host.trim().into(),
                    database: form.database.trim().into(),
                    port: form.port,
                    user: form.user,
                    sql_keystore_password: String::new(),
                    password: String::new(),
                    role,
                    environment: stored_environment(form.environment),
                    safe_mode: stored_safe_mode(form.safe_mode),
                    read_only: form.read_only,
                    last_activity_at,
                    organization,
                    options: form.options,
                    use_tls: form.use_tls,
                    verify_tls_cert: form.verify_tls_cert,
                    ssh_tunnel: tunnel_config(form.ssh_tunnel, previous)?,
                };
                if sql_server {
                    StoredConnection::SqlServer(remote)
                } else {
                    StoredConnection::Cassandra(remote)
                }
            }
            Self::PostgreSQL(form) => form.into_stored(id, previous)?,
            Self::MySQL(form) => {
                validate_network(&form.name, &form.host, form.port)?;
                validate_required(&form.user, "MySQL user is required")?;
                validate_text(&form.database, NAME_LIMIT)?;
                let ssh_tunnel = tunnel_config(form.ssh_tunnel, previous)?;
                StoredConnection::MySQL(crate::MySqlStoredConnection {
                    id,
                    name: form.name.trim().into(),
                    database: form.database.trim().into(),
                    host: form.host.trim().into(),
                    port: form.port,
                    user: form.user,
                    password: String::new(),
                    role,
                    environment: stored_environment(form.environment),
                    safe_mode: stored_safe_mode(form.safe_mode),
                    read_only: form.read_only,
                    last_activity_at,
                    organization,
                    ssl: form
                        .options
                        .mysql_tls
                        .map_or(form.ssl, |mode| mode != crate::MySqlTlsMode::Disabled),
                    options: form.options,
                    ssh_tunnel,
                })
            }
            Self::SQLite(form) => {
                validate_required(&form.name, "Connection name is required")?;
                validate_text(&form.name, NAME_LIMIT)?;
                // A legacy location (relative path or `sqlite:` URI) may be
                // kept as stored. New locations are absolute paths or private :memory: sessions.
                let unchanged = matches!(
                    previous,
                    Some(StoredConnection::SQLite(stored)) if stored.database == form.path
                );
                if unchanged || form.path == ":memory:" {
                    validate_text(&form.path, PATH_LIMIT)?;
                } else {
                    validate_sqlite_path(&form.path)?;
                }
                // SQLite keeps the flat row's unused network columns as stored.
                let (host, port, user) = match previous {
                    Some(StoredConnection::SQLite(stored)) => {
                        (stored.host.clone(), stored.port, stored.user.clone())
                    }
                    _ => (String::new(), 0, String::new()),
                };
                StoredConnection::SQLite(crate::SqliteStoredConnection {
                    options: form.options,
                    id,
                    name: form.name.trim().into(),
                    database: form.path,
                    host,
                    port,
                    user,
                    password: String::new(),
                    role,
                    environment: stored_environment(form.environment),
                    safe_mode: stored_safe_mode(form.safe_mode),
                    read_only: form.read_only,
                    last_activity_at,
                    organization,
                })
            }
            Self::ClickHouse(form) => {
                validate_network(&form.name, &form.host, form.port)?;
                validate_text(&form.user, NAME_LIMIT)?;
                validate_text(&form.database, NAME_LIMIT)?;
                validate_url_path(&form.url_path)?;
                let ssh_tunnel = tunnel_config(form.ssh_tunnel, previous)?;
                StoredConnection::ClickHouse(crate::ClickHouseStoredConnection {
                    options: form.options,
                    id,
                    name: form.name.trim().into(),
                    database: form.database.trim().into(),
                    host: form.host.trim().into(),
                    port: form.port,
                    user: form.user,
                    password: String::new(),
                    role,
                    environment: stored_environment(form.environment),
                    safe_mode: stored_safe_mode(form.safe_mode),
                    read_only: form.read_only,
                    last_activity_at,
                    organization,
                    use_https: form.use_https,
                    url_path: form.url_path.trim().into(),
                    ssh_tunnel,
                })
            }
            Self::Redis(form) => {
                validate_network(&form.name, &form.host, form.port)?;
                validate_text(&form.user, NAME_LIMIT)?;
                let ssh_tunnel = tunnel_config(form.ssh_tunnel, previous)?;
                // The flat row's unused `database` column is kept as stored.
                let database = match previous {
                    Some(StoredConnection::Redis(stored)) => stored.database.clone(),
                    _ => String::new(),
                };
                StoredConnection::Redis(crate::RedisStoredConnection {
                    sentinel_password: String::new(),
                    options: form.options,
                    id,
                    name: form.name.trim().into(),
                    database,
                    host: form.host.trim().into(),
                    port: form.port,
                    user: form.user,
                    password: String::new(),
                    role,
                    environment: stored_environment(form.environment),
                    safe_mode: stored_safe_mode(form.safe_mode),
                    last_activity_at,
                    organization,
                    db_number: form.db_number,
                    use_tls: form.use_tls,
                    verify_tls_cert: form.verify_tls_cert,
                    read_only: form.read_only,
                    ssh_tunnel,
                })
            }
        };
        validate_options(&connection)?;
        Ok(connection)
    }
}

fn validate_options(connection: &StoredConnection) -> Result<(), String> {
    use crate::{dispatch::transport, DatabaseEngine as E};
    let Some(o) = connection.adapter_options() else {
        return Ok(());
    };
    let engine = connection.engine();
    super::validate_tls_fields(
        [
            o.ca_path.as_deref(),
            o.client_cert.as_deref(),
            o.client_key.as_deref(),
        ],
        o.server_name.as_deref(),
    )?;
    for text in [
        &o.local_dc,
        &o.cassandra_rack,
        &o.consistency,
        &o.serial_consistency,
        &o.compression,
    ]
    .into_iter()
    .flatten()
    {
        validate_required(text, "Driver options cannot be blank")?;
    }
    if (engine != E::Redis
        && (o.redis_sentinel.is_some()
            || o.redis_peers.is_some()
            || o.redis_connect_timeout_ms.is_some()
            || o.redis_command_timeout_ms.is_some()
            || o.redis_client_name.is_some()
            || o.redis_cluster
            || o.redis_sentinel_user.is_some()
            || o.redis_resp3))
        || (engine != E::SQLite
            && (o.sqlcipher
                || o.cipher_compatibility.is_some()
                || o.cipher_raw_key
                || o.cipher_page_size.is_some()
                || o.cipher_plaintext_header_size.is_some()
                || o.cipher_salt.is_some()
                || o.cipher_use_hmac.is_some()
                || o.cipher_kdf_iter.is_some()
                || o.cipher_kdf_hash.is_some()
                || o.cipher_hmac_hash.is_some()
                || !o.sqlite_attachments.is_empty()
                || !o.sqlite_extensions.is_empty()
                || o.busy_timeout_ms.is_some()
                || o.foreign_keys.is_some()
                || o.sqlite_pragmas.is_some()
                || o.sqlite_cache_kib.is_some()
                || o.sqlite_mmap_bytes.is_some()))
        || (engine != E::ClickHouse
            && (o.clickhouse_native
                || o.clickhouse_connect_timeout_ms.is_some()
                || o.clickhouse_query_timeout_ms.is_some()
                || o.clickhouse_browse_timeout_ms.is_some()
                || o.clickhouse_compression.is_some()
                || o.clickhouse_aggregate_output.is_some()
                || o.clickhouse_session
                || o.clickhouse_settings.is_some()
                || o.max_threads.is_some()
                || o.max_execution_time.is_some()
                || o.max_memory_usage.is_some()))
        || (engine != E::MySQL
            && (o.mysql_hosts.is_some()
                || o.mysql_balance_hosts
                || o.mysql_clear_password
                || o.mysql_no_key_retrieval
                || o.mysql_server_key.is_some()
                || o.mysql_server_key_sha256.is_some()
                || o.mysql_target.is_some()
                || o.mysql_tls.is_some()
                || o.mysql_socket.is_some()
                || o.mysql_charset.is_some()
                || o.mysql_collation.is_some()
                || o.mysql_time_zone.is_some()
                || o.mysql_sql_mode.is_some()
                || o.mysql_connect_timeout_ms.is_some()
                || o.mysql_statement_timeout_ms.is_some()
                || o.mysql_wait_timeout_secs.is_some()
                || o.mysql_net_read_timeout_secs.is_some()
                || o.mysql_net_write_timeout_secs.is_some()
                || o.mysql_lock_wait_secs.is_some()))
        || (!matches!(engine, E::MySQL | E::SqlServer) && o.transaction_isolation.is_some())
        || (engine != E::Cassandra
            && (o.local_dc.is_some()
                || o.cassandra_peers.is_some()
                || o.cassandra_seeds_only
                || o.cassandra_bundle.is_some()
                || o.cassandra_bundle_sha256.is_some()
                || o.cassandra_rack.is_some()
                || o.cassandra_page_size.is_some()
                || o.cassandra_keepalive_secs.is_some()
                || o.cassandra_pool_size.is_some()
                || o.cassandra_connect_timeout_ms.is_some()
                || o.cassandra_request_timeout_ms.is_some()
                || o.cassandra_schema_agreement_ms.is_some()
                || o.cassandra_schema_metadata.is_some()
                || o.cassandra_read_policy.is_some()
                || o.cassandra_routing.is_some()
                || o.consistency.is_some()
                || o.serial_consistency.is_some()
                || o.compression.is_some()))
        || (engine != E::SqlServer
            && (o.aad_token
                || o.sql_connect_timeout_ms.is_some()
                || o.sql_query_timeout_ms.is_some()
                || o.sql_packet_size.is_some()
                || o.sql_workstation_id.is_some()
                || o.sql_azure_cli
                || o.sql_managed_identity
                || o.sql_strict
                || o.sql_vault_key.is_some()
                || o.sql_vault_tenant.is_some()
                || o.sql_vault_identity.is_some()
                || o.sql_enclave_hgs.is_some()
                || o.sql_keystore.is_some()
                || o.sql_key_alias.is_some()
                || o.sql_keystore_sha256.is_some()
                || o.sql_kerberos
                || o.sql_azure_redirect
                || o.sql_application_name.is_some()
                || o.sql_language.is_some()
                || o.sql_date_format.is_some()
                || o.sql_lock_timeout_ms.is_some()))
        || (engine == E::SqlServer && (o.client_cert.is_some() || o.client_key.is_some()))
        || (engine == E::SQLite && (o.tls_min_version.is_some() || o.tls_max_version.is_some()))
        || (engine == E::SQLite && transport::has_material(o))
        || o.tunnel_server_name.is_some()
    {
        return Err("A driver option does not apply to this engine".into());
    }
    for ms in [o.redis_connect_timeout_ms, o.clickhouse_connect_timeout_ms]
        .into_iter()
        .flatten()
    {
        if !(100..=120_000).contains(&ms) {
            return Err("Connect timeout must be 100 to 120000 ms".into());
        }
    }
    for ms in [
        o.redis_command_timeout_ms,
        o.clickhouse_query_timeout_ms,
        o.clickhouse_browse_timeout_ms,
    ]
    .into_iter()
    .flatten()
    {
        if !(100..=3_600_000).contains(&ms) {
            return Err("Command, query and browse timeouts must be 100 to 3600000 ms".into());
        }
    }
    if o.redis_client_name.as_deref().is_some_and(|name| {
        name.is_empty() || name.len() > 128 || !name.bytes().all(|b| b.is_ascii_graphic())
    }) {
        return Err(
            "Use 1 to 128 printable ASCII characters without spaces for the Redis client name"
                .into(),
        );
    }
    if let Some(codec) = &o.clickhouse_compression {
        let allowed = if o.clickhouse_native {
            &["none", "lz4", "zstd"][..]
        } else {
            &["none", "gzip"][..]
        };
        if !allowed.iter().any(|v| codec.eq_ignore_ascii_case(v)) {
            return Err(
                "Choose gzip for ClickHouse HTTP, lz4 or zstd for native TCP, or none".into(),
            );
        }
    }
    if let StoredConnection::SqlServer(server) = connection {
        crate::backend::remote::validate_sql_transport(o, server.use_tls)?;
    }
    if let Some(name) = &o.server_name {
        if name.trim().is_empty()
            || !matches!(
                connection,
                StoredConnection::MySQL(_)
                    | StoredConnection::ClickHouse(crate::ClickHouseStoredConnection {
                        use_https: true,
                        ..
                    })
                    | StoredConnection::Redis(crate::RedisStoredConnection {
                        use_tls: true,
                        verify_tls_cert: true,
                        ..
                    })
                    | StoredConnection::SqlServer(crate::RemoteStoredConnection {
                        use_tls: true,
                        verify_tls_cert: true,
                        ..
                    })
                    | StoredConnection::Cassandra(crate::RemoteStoredConnection {
                        use_tls: true,
                        verify_tls_cert: true,
                        ..
                    })
            )
        {
            return Err("Server name requires verified TLS on a supported engine".into());
        }
    }
    match connection {
        StoredConnection::PostgreSQL(_) => Ok(()),
        StoredConnection::MySQL(c) => {
            transport::mysql_mode(c)?;
            crate::backend::session_settings::mysql(o).map(|_| ())
        }
        StoredConnection::SQLite(c) => {
            if c.database == ":memory:" && (c.read_only || o.sqlcipher) {
                return Err(
                    "An in-memory database needs a writable session without a file passphrase"
                        .into(),
                );
            }
            crate::backend::sqlite_files::validate(o)
        }
        StoredConnection::ClickHouse(c) => {
            crate::clickhouse::validate_options(c)?;
            transport::validate_material(o, c.use_https, true)
        }
        StoredConnection::Redis(c) => {
            if let Some(user) = &o.redis_sentinel_user {
                validate_required(user, "Sentinel user cannot be empty")?;
                if o.redis_sentinel.is_none() {
                    return Err("Enter the Sentinel service for these credentials".into());
                }
            }
            if let Some(service) = o.redis_sentinel.as_deref() {
                validate_required(service, "Sentinel service name is required")?;
            }
            crate::redis::validate_topology(c)?;
            transport::validate_material(o, c.use_tls, c.verify_tls_cert)
        }
        StoredConnection::SqlServer(c) | StoredConnection::Cassandra(c) => {
            transport::validate_material(o, c.use_tls, c.verify_tls_cert)?;
            crate::backend::remote::validate(connection)
        }
    }
}

fn validate_required(value: &str, message: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(message.into());
    }
    validate_text(value, NAME_LIMIT)
}

fn validate_network(name: &str, host: &str, port: u16) -> Result<(), String> {
    validate_required(name, "Connection name is required")?;
    validate_required(host, "Host is required")?;
    if port == 0 {
        return Err("Port must be between 1 and 65535".into());
    }
    Ok(())
}

fn validate_url_path(path: &str) -> Result<(), String> {
    validate_text(path, URL_PATH_LIMIT)?;
    if path
        .chars()
        .any(|c| c.is_whitespace() || c == '?' || c == '#')
    {
        return Err("ClickHouse URL path must not contain spaces, ? or #".into());
    }
    Ok(())
}

/// The SQLite driver parses its location as a URL: `%` is decoded and `?`
/// starts options (including `mode=rwc`, which creates files). Refuse those
/// characters so the probed file is exactly the stored path.
pub(in crate::backend) fn validate_sqlite_path(path: &str) -> Result<(), String> {
    validate_text(path, PATH_LIMIT)?;
    if path.trim().is_empty() {
        return Err("SQLite database file path is required".into());
    }
    if !std::path::Path::new(path).is_absolute() {
        return Err("SQLite database file path must be absolute".into());
    }
    Ok(())
}

/// Requires an existing, readable regular file. Never creates or writes it.
pub(in crate::backend) async fn check_sqlite_file(path: &str) -> Result<(), String> {
    validate_sqlite_path(path)?;
    const UNREADABLE: &str = "SQLite database file does not exist or is not readable";
    let metadata = tokio::fs::metadata(path).await.map_err(|_| UNREADABLE)?;
    if !metadata.is_file() {
        return Err("SQLite database path is not a regular file".into());
    }
    tokio::fs::File::open(path).await.map_err(|_| UNREADABLE)?;
    Ok(())
}

/// Loaded-record bounds for non-PostgreSQL engines. Loose enough for legacy
/// rows (port 0 = engine default, legacy SQLite URIs) yet bounded. No file,
/// DNS or credential access.
pub(super) fn supported_engine_fields(connection: &StoredConnection) -> bool {
    if validate_options(connection).is_err() {
        return false;
    }
    let bounded = |value: &str| validate_text(value, NAME_LIMIT).is_ok();
    let present = |value: &str| !value.trim().is_empty() && bounded(value);
    let tunnel = |config| validate_tunnel_fields(config).is_ok();
    match connection {
        StoredConnection::PostgreSQL(_) => false,
        StoredConnection::MySQL(c) => {
            present(&c.name)
                && present(&c.host)
                && present(&c.user)
                && bounded(&c.database)
                && tunnel(&c.ssh_tunnel)
        }
        StoredConnection::SQLite(c) => {
            present(&c.name)
                && !c.database.trim().is_empty()
                && validate_text(&c.database, PATH_LIMIT).is_ok()
                && bounded(&c.host)
                && bounded(&c.user)
        }
        StoredConnection::ClickHouse(c) => {
            present(&c.name)
                && present(&c.host)
                && bounded(&c.user)
                && bounded(&c.database)
                && validate_text(&c.url_path, URL_PATH_LIMIT).is_ok()
                && tunnel(&c.ssh_tunnel)
        }
        StoredConnection::SqlServer(c) | StoredConnection::Cassandra(c) => {
            present(&c.name)
                && present(&c.host)
                && bounded(&c.user)
                && bounded(&c.database)
                && tunnel(&c.ssh_tunnel)
        }
        StoredConnection::Redis(c) => {
            present(&c.name)
                && present(&c.host)
                && bounded(&c.user)
                && bounded(&c.database)
                && tunnel(&c.ssh_tunnel)
        }
    }
}

/// Maps a dispatch ping error to a redacted failure class. The server text
/// itself is never returned to the caller.
pub(super) fn classify_engine_error(error: &str) -> super::DevelopmentConnectionFailure {
    use super::DevelopmentConnectionFailure as Failure;
    let lower = error.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if any(&["timed out", "timeout", "deadline"]) {
        Failure::Timeout
    } else if any(&[
        "authentication",
        "access denied",
        "noauth",
        "wrongpass",
        "wrong password",
        "password",
        "unauthorized",
        "401 ",
    ]) {
        Failure::Authentication
    } else if any(&["tls", "ssl", "certificate", "handshake"]) {
        Failure::Tls(crate::types::TlsFailureKind::HandshakeFailed)
    } else if any(&[
        "refused",
        "unreachable",
        "reset",
        "aborted",
        "resolve",
        "lookup",
        "network",
        "could not connect",
        "error trying to connect",
        "error sending request",
        "broken pipe",
        "connection closed",
    ]) {
        Failure::ConnectionLost
    } else {
        Failure::Database
    }
}

#[cfg(test)]
#[path = "engine_connection_tests.rs"]
mod tests;
