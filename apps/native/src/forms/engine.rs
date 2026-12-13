//! Plan 031 step 4: engine picker and per-engine field sets for the native
//! connection form. Pure logic only; rendering stays in `forms.rs`.
use dbunk_lib::backend::{
    AdapterOptions, DevelopmentClickHouseConnection, DevelopmentEngineConnection,
    DevelopmentEnvironment, DevelopmentMySqlConnection, DevelopmentRedisConnection,
    DevelopmentRemoteConnection, DevelopmentSafeMode, DevelopmentSqliteConnection,
    DevelopmentSshTunnel, MySqlTlsMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Engine {
    Postgres,
    MySql,
    Sqlite,
    ClickHouse,
    Redis,
    SqlServer,
    Cassandra,
}

/// Engine-specific switches that are not text fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Toggle {
    Https,
    RedisTls,
    RedisVerify,
    RedisResp3,
    PgTicket,
    PgGssEncryption,
    PgPassfile,
    BalanceMySql,
    ClearPasswordMySql,
    NoKeyRetrieval,
    SqlStrict,
    AlwaysEncrypted,
    CqlBundle,
    SqlServerTls,
    SqlServerVerify,
    EntraToken,
    Kerberos,
    AzureCli,
    ManagedIdentity,
    AzureRedirect,
    SeedsOnly,
    CassandraTls,
    CassandraVerify,
    SqlCipher,
    CipherRawKey,
    CreateFile,
    RedisCluster,
    ChNative,
    ChSession,
    ForeignKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Toggles {
    pub(super) mysql_balance: bool,
    pub(super) mysql_clear_password: bool,
    pub(super) mysql_no_key_retrieval: bool,
    pub(super) mysql_tls: Option<MySqlTlsMode>,
    mysql_ssl: bool,
    pub(super) https: bool,
    pub(super) redis_tls: bool,
    pub(super) redis_verify: bool,
    redis_resp3: bool,
    pub(super) pg_ticket: bool,
    pub(super) pg_gss_encryption: bool,
    pub(super) pg_passfile: bool,
    pub(super) sql_strict: bool,
    pub(super) always_encrypted: bool,
    pub(super) cql_bundle: bool,
    pub(super) sql_tls: bool,
    pub(super) sql_verify: bool,
    pub(super) aad_token: bool,
    pub(super) kerberos: bool,
    pub(super) azure_cli: bool,
    pub(super) managed_identity: bool,
    pub(super) azure_redirect: bool,
    pub(super) seeds_only: bool,
    pub(super) cassandra_tls: bool,
    pub(super) cassandra_verify: bool,
    pub(super) sqlcipher: bool,
    pub(super) cipher_raw_key: bool,
    pub(super) create_file: bool,
    pub(super) redis_cluster: bool,
    pub(super) clickhouse_native: bool,
    pub(super) clickhouse_session: bool,
    foreign_keys: Option<bool>,
}

impl Default for Toggles {
    fn default() -> Self {
        Self {
            mysql_balance: false,
            mysql_clear_password: false,
            mysql_no_key_retrieval: false,
            mysql_tls: None,
            mysql_ssl: true,
            https: false,
            redis_tls: false,
            redis_verify: true,
            redis_resp3: false,
            pg_ticket: false,
            pg_gss_encryption: false,
            pg_passfile: false,
            sql_strict: false,
            always_encrypted: false,
            cql_bundle: false,
            sql_tls: true,
            sql_verify: true,
            aad_token: false,
            kerberos: false,
            azure_cli: false,
            managed_identity: false,
            azure_redirect: false,
            seeds_only: false,
            cassandra_tls: true,
            cassandra_verify: true,
            sqlcipher: false,
            cipher_raw_key: false,
            create_file: false,
            redis_cluster: false,
            clickhouse_native: false,
            clickhouse_session: false,
            foreign_keys: None,
        }
    }
}

impl Toggles {
    pub(super) fn from_settings(settings: &DevelopmentEngineConnection) -> Self {
        let mut toggles = Self::default();
        match settings {
            DevelopmentEngineConnection::MySQL(c) => {
                toggles.mysql_balance = c.options.mysql_balance_hosts;
                toggles.mysql_clear_password = c.options.mysql_clear_password;
                toggles.mysql_no_key_retrieval = c.options.mysql_no_key_retrieval;
                toggles.mysql_tls = c.options.mysql_tls;
                toggles.mysql_ssl = c.ssl;
            }
            DevelopmentEngineConnection::ClickHouse(c) => {
                toggles.https = c.use_https;
                toggles.clickhouse_native = c.options.clickhouse_native;
                toggles.clickhouse_session = c.options.clickhouse_session;
            }
            DevelopmentEngineConnection::Redis(c) => {
                toggles.redis_cluster = c.options.redis_cluster;
                toggles.redis_tls = c.use_tls;
                toggles.redis_resp3 = c.options.redis_resp3;
                toggles.redis_verify = c.verify_tls_cert;
            }
            DevelopmentEngineConnection::SqlServer(c) => {
                toggles.sql_strict = c.options.sql_strict;
                toggles.always_encrypted =
                    c.options.sql_keystore.is_some() || c.options.sql_vault_key.is_some();
                toggles.sql_tls = c.use_tls;
                toggles.sql_verify = c.verify_tls_cert;
                toggles.aad_token = c.options.aad_token;
                toggles.kerberos = c.options.sql_kerberos;
                toggles.azure_cli = c.options.sql_azure_cli;
                toggles.managed_identity = c.options.sql_managed_identity;
                toggles.azure_redirect = c.options.sql_azure_redirect;
            }
            DevelopmentEngineConnection::Cassandra(c) => {
                toggles.cql_bundle = c.options.cassandra_bundle.is_some();
                toggles.cassandra_tls = c.use_tls;
                toggles.seeds_only = c.options.cassandra_seeds_only;
                toggles.cassandra_verify = c.verify_tls_cert;
            }
            DevelopmentEngineConnection::SQLite(c) => {
                toggles.foreign_keys = c.options.foreign_keys;
                toggles.sqlcipher = c.options.sqlcipher;
                toggles.cipher_raw_key = c.options.cipher_raw_key;
            }
            DevelopmentEngineConnection::PostgreSQL(pg) => {
                toggles.pg_passfile = pg.driver_options.passfile.is_some();
                toggles.pg_gss_encryption = pg.driver_options.gss_encryption;
                toggles.pg_ticket = pg.driver_options.kerberos_service.is_some()
            }
        }
        toggles
    }

    pub(super) fn clickhouse_port(self) -> &'static str {
        match (self.clickhouse_native, self.https) {
            (true, true) => "9440",
            (true, false) => "9000",
            (false, true) => "8443",
            (false, false) => "8123",
        }
    }
    pub(super) fn mysql_mode(self) -> MySqlTlsMode {
        self.mysql_tls.unwrap_or(if self.mysql_ssl {
            MySqlTlsMode::Preferred
        } else {
            MySqlTlsMode::Disabled
        })
    }

    pub(super) fn get(self, toggle: Toggle) -> bool {
        match toggle {
            Toggle::Https => self.https,
            Toggle::RedisTls => self.redis_tls,
            Toggle::RedisVerify => self.redis_verify,
            Toggle::RedisResp3 => self.redis_resp3,
            Toggle::BalanceMySql => self.mysql_balance,
            Toggle::ClearPasswordMySql => self.mysql_clear_password,
            Toggle::NoKeyRetrieval => self.mysql_no_key_retrieval,
            Toggle::PgTicket => self.pg_ticket,
            Toggle::PgGssEncryption => self.pg_gss_encryption,
            Toggle::PgPassfile => self.pg_passfile,
            Toggle::AlwaysEncrypted => self.always_encrypted,
            Toggle::SqlStrict => self.sql_strict,
            Toggle::CqlBundle => self.cql_bundle,
            Toggle::SqlServerTls => self.sql_tls,
            Toggle::SqlServerVerify => self.sql_verify,
            Toggle::EntraToken => self.aad_token,
            Toggle::Kerberos => self.kerberos,
            Toggle::AzureCli => self.azure_cli,
            Toggle::ManagedIdentity => self.managed_identity,
            Toggle::AzureRedirect => self.azure_redirect,
            Toggle::SeedsOnly => self.seeds_only,
            Toggle::CassandraTls => self.cassandra_tls,
            Toggle::CassandraVerify => self.cassandra_verify,
            Toggle::SqlCipher => self.sqlcipher,
            Toggle::CipherRawKey => self.cipher_raw_key,
            Toggle::CreateFile => self.create_file,
            Toggle::RedisCluster => self.redis_cluster,
            Toggle::ChNative => self.clickhouse_native,
            Toggle::ChSession => self.clickhouse_session,
            Toggle::ForeignKeys => self.foreign_keys.unwrap_or(false),
        }
    }

    pub(super) fn flip(&mut self, toggle: Toggle) {
        let value = !self.get(toggle);
        match toggle {
            Toggle::Https => self.https = value,
            Toggle::RedisTls => self.redis_tls = value,
            Toggle::RedisVerify => self.redis_verify = value,
            Toggle::RedisResp3 => self.redis_resp3 = value,
            Toggle::BalanceMySql => self.mysql_balance = value,
            Toggle::NoKeyRetrieval => self.mysql_no_key_retrieval = value,
            Toggle::ClearPasswordMySql => {
                self.mysql_clear_password =
                    value && self.mysql_mode() == MySqlTlsMode::VerifyIdentity
            }
            Toggle::PgGssEncryption => self.pg_gss_encryption = self.pg_ticket && value,
            Toggle::PgTicket => {
                self.pg_gss_encryption = false;
                self.pg_ticket = value;
                if value {
                    self.pg_passfile = false;
                }
            }
            Toggle::PgPassfile => {
                self.pg_passfile = value;
                if value {
                    self.pg_ticket = false;
                    self.pg_gss_encryption = false;
                }
            }
            Toggle::AlwaysEncrypted => {
                self.always_encrypted = value;
                if value {
                    self.sql_tls = true;
                    self.sql_verify = true;
                    self.azure_redirect = false;
                }
            }
            Toggle::SqlStrict => {
                self.sql_strict = value;
                if value {
                    self.sql_tls = true;
                    self.sql_verify = true;
                }
            }
            Toggle::CqlBundle => {
                self.cql_bundle = value;
                if value {
                    self.cassandra_tls = true;
                    self.cassandra_verify = true;
                    self.seeds_only = false;
                }
            }
            Toggle::SqlServerTls => self.sql_tls = value,
            Toggle::SqlServerVerify => self.sql_verify = value,
            Toggle::EntraToken | Toggle::AzureCli | Toggle::ManagedIdentity | Toggle::Kerberos => {
                self.aad_token = value && toggle == Toggle::EntraToken;
                self.azure_cli = value && toggle == Toggle::AzureCli;
                self.managed_identity = value && toggle == Toggle::ManagedIdentity;
                self.kerberos = value && toggle == Toggle::Kerberos;
                if self.kerberos {
                    self.azure_redirect = false;
                }
                if value {
                    self.sql_tls = true;
                    self.sql_verify = true;
                }
            }
            Toggle::SeedsOnly => self.seeds_only = value,
            Toggle::AzureRedirect => {
                self.azure_redirect = value;
                if value {
                    self.kerberos = false;
                    self.sql_tls = true;
                    self.sql_verify = true;
                }
            }
            Toggle::CassandraTls => self.cassandra_tls = value,
            Toggle::CassandraVerify => self.cassandra_verify = value,
            Toggle::SqlCipher => {
                self.sqlcipher = value;
                if !value {
                    self.cipher_raw_key = false;
                }
            }
            Toggle::CipherRawKey => self.cipher_raw_key = value,
            Toggle::CreateFile => self.create_file = value,
            Toggle::RedisCluster => self.redis_cluster = value,
            Toggle::ChNative => self.clickhouse_native = value,
            Toggle::ChSession => self.clickhouse_session = value,
            Toggle::ForeignKeys => self.foreign_keys = Some(value),
        }
    }

    pub(super) fn passwordless_sql(self) -> bool {
        self.kerberos || self.azure_cli || self.managed_identity
    }

    /// Saving and rendering use the same filter. Hidden certificate paths must
    /// not get attached to a different transport after an engine or mode change.
    pub(super) fn shows(self, engine: Engine, key: &str) -> bool {
        if !engine.shows(key) {
            return false;
        }
        match key {
            "sql-keystore" | "sql-key-alias" | "sql-key-password" | "sql-vault-key"
            | "sql-vault-tenant" | "sql-vault-identity" | "sql-enclave-hgs" => {
                self.always_encrypted
            }
            "tls-min-version" | "tls-max-version" => match engine {
                Engine::MySql => matches!(
                    self.mysql_mode(),
                    MySqlTlsMode::VerifyCa | MySqlTlsMode::VerifyIdentity
                ),
                Engine::ClickHouse => self.https,
                Engine::Redis => self.redis_tls && self.redis_verify,
                Engine::Cassandra => {
                    self.cql_bundle || (self.cassandra_tls && self.cassandra_verify)
                }
                Engine::SqlServer => self.sql_tls && self.sql_verify,
                _ => false,
            },
            "pg-kerberos" => self.pg_ticket,
            "pg-negotiation" | "pg-min-protocol" | "pg-max-protocol" | "channel-binding"
            | "root-cert"
                if engine == Engine::Postgres && self.pg_gss_encryption =>
            {
                false
            }
            "pg-passfile" => !self.pg_ticket,
            "password" if engine == Engine::Postgres && self.pg_passfile => false,
            "cql-bundle" => self.cql_bundle,
            "host" | "port" | "local-dc" | "peers" | "rack"
                if engine == Engine::Cassandra && self.cql_bundle =>
            {
                false
            }
            "root-cert" | "server-name" | "client-cert" | "client-key"
                if engine == Engine::Cassandra && self.cql_bundle =>
            {
                false
            }
            "password" | "pg-hosts" | "client-cert" | "client-key" | "server-name"
                if engine == Engine::Postgres && self.pg_ticket =>
            {
                false
            }
            "copy-source" | "copy-key" | "copy-cipher" => self.create_file,
            "cipher-iter" => self.sqlcipher && !self.cipher_raw_key,
            "password"
            | "cipher-compatibility"
            | "cipher-page"
            | "cipher-header"
            | "cipher-salt"
            | "cipher-use-hmac"
            | "cipher-kdf"
            | "cipher-hmac"
                if engine == Engine::Sqlite =>
            {
                self.sqlcipher
            }
            "redis-sentinel" | "sentinel-user" | "sentinel-password" => !self.redis_cluster,
            "url-path" => !self.clickhouse_native,
            "password" if engine == Engine::SqlServer => !self.passwordless_sql(),
            "user" => {
                engine != Engine::SqlServer
                    || (!self.aad_token && !self.kerberos && !self.azure_cli)
            }
            "root-cert" | "server-name" | "client-cert" | "client-key" => {
                let identity = matches!(key, "client-cert" | "client-key");
                match engine {
                    Engine::Postgres => true,
                    Engine::MySql => match self.mysql_mode() {
                        MySqlTlsMode::Disabled | MySqlTlsMode::Preferred => false,
                        MySqlTlsMode::Required => identity,
                        MySqlTlsMode::VerifyCa => key != "server-name",
                        MySqlTlsMode::VerifyIdentity => true,
                    },
                    Engine::Redis => self.redis_tls && (identity || self.redis_verify),
                    Engine::ClickHouse => self.https,
                    Engine::Cassandra => self.cassandra_tls && self.cassandra_verify,
                    Engine::SqlServer => {
                        self.sql_tls && self.sql_verify && !self.azure_cli && !self.managed_identity
                    }
                    Engine::Sqlite => false,
                }
            }
            _ => true,
        }
    }
}

pub(super) const POSTGRES_ONLY: &[&str] = &[
    "pg-kerberos",
    "pg-passfile",
    "pg-hosts",
    "channel-binding",
    "pg-negotiation",
    "pg-min-protocol",
    "pg-max-protocol",
    "pg-target",
    "pg-balance",
    "application-name",
    "time-zone",
    "lock-timeout",
    "statement-timeout",
    "idle-timeout",
    "connect-timeout",
    "keepalive",
    "pg-keepalives",
    "pg-keepalive-interval",
    "pg-keepalive-count",
    "search-path",
    "role",
];

impl Engine {
    pub(super) const ALL: [Engine; 7] = [
        Engine::Postgres,
        Engine::MySql,
        Engine::Sqlite,
        Engine::ClickHouse,
        Engine::Redis,
        Engine::SqlServer,
        Engine::Cassandra,
    ];

    /// Matches `DevelopmentConnection::engine`.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::Sqlite => "SQLite",
            Self::ClickHouse => "ClickHouse",
            Self::Redis => "Redis",
            Self::SqlServer => "SQL Server",
            Self::Cassandra => "Cassandra",
        }
    }

    pub(super) fn of(settings: &DevelopmentEngineConnection) -> Self {
        match settings {
            DevelopmentEngineConnection::PostgreSQL(_) => Self::Postgres,
            DevelopmentEngineConnection::MySQL(_) => Self::MySql,
            DevelopmentEngineConnection::SQLite(_) => Self::Sqlite,
            DevelopmentEngineConnection::ClickHouse(_) => Self::ClickHouse,
            DevelopmentEngineConnection::Redis(_) => Self::Redis,
            DevelopmentEngineConnection::SqlServer(_) => Self::SqlServer,
            DevelopmentEngineConnection::Cassandra(_) => Self::Cassandra,
        }
    }

    pub(super) fn tunnels(self) -> bool {
        self != Self::Sqlite
    }

    pub(super) fn shows(self, key: &str) -> bool {
        if key.starts_with("tunnel-") {
            return self.tunnels();
        }
        if POSTGRES_ONLY.contains(&key) {
            return self == Self::Postgres;
        }
        match key {
            "host" | "port" | "user" => self != Self::Sqlite,
            "password" => true,
            "cipher-compatibility"
            | "cipher-page"
            | "cipher-header"
            | "cipher-salt"
            | "cipher-use-hmac"
            | "cipher-iter"
            | "cipher-kdf"
            | "cipher-hmac"
            | "sqlite-extensions"
            | "attachments"
            | "attachment-keys"
            | "copy-source"
            | "copy-key"
            | "copy-cipher" => self == Self::Sqlite,
            "mysql-target" | "mysql-hosts" | "mysql-mode" | "mysql-lock-wait" | "mysql-connect"
            | "mysql-statement" | "mysql-idle" | "mysql-read" | "mysql-write" => {
                self == Self::MySql
            }
            "transaction-isolation" => matches!(self, Self::MySql | Self::SqlServer),
            "sql-keystore" | "sql-key-alias" | "sql-key-password" | "sql-vault-key"
            | "sql-vault-tenant" | "sql-vault-identity" | "sql-enclave-hgs" | "sql-app"
            | "sql-language" | "sql-date-format" | "sql-connect" | "sql-query" | "sql-packet"
            | "sql-workstation" | "sql-lock-timeout" => self == Self::SqlServer,
            "ch-connect" | "ch-query" | "ch-browse" | "ch-compression" | "ch-aggregates"
            | "ch-settings" => self == Self::ClickHouse,
            "sentinel-password" | "sentinel-user" => self == Self::Redis,
            "database" => !matches!(self, Self::Sqlite | Self::Redis),
            "path" | "busy-timeout" | "sqlite-cache" | "sqlite-mmap" | "sqlite-pragmas" => {
                self == Self::Sqlite
            }
            "mysql-socket" | "mysql-server-key" | "mysql-charset" | "mysql-collation"
            | "mysql-time-zone" => self == Self::MySql,
            "ch-threads" | "ch-time" | "ch-memory" => self == Self::ClickHouse,
            "cql-bundle" | "local-dc" | "peers" | "rack" | "cql-page-size" | "cql-keepalive"
            | "cql-pool" | "cql-connect" | "cql-request" | "cql-agreement" | "cql-metadata"
            | "cql-read-policy" | "cql-routing" | "consistency" | "serial-consistency"
            | "compression" => self == Self::Cassandra,
            "tls-min-version" | "tls-max-version" => !matches!(self, Self::Postgres | Self::Sqlite),
            "root-cert" => self != Self::Sqlite,
            "client-cert" | "client-key" => !matches!(self, Self::Sqlite | Self::SqlServer),
            "server-name" => matches!(
                self,
                Self::Postgres
                    | Self::Redis
                    | Self::SqlServer
                    | Self::Cassandra
                    | Self::MySql
                    | Self::ClickHouse
            ),
            "url-path" => self == Self::ClickHouse,
            "redis-peers" | "redis-connect" | "redis-command" | "redis-client" | "db-number"
            | "redis-sentinel" => self == Self::Redis,
            _ => true,
        }
    }

    /// Defaults offered for a new connection: name, port, database, user.
    fn defaults(self, toggles: Toggles) -> [(&'static str, &'static str); 4] {
        let (name, port, database, user) = match self {
            Self::Postgres => ("Local PostgreSQL", "5432", "postgres", "postgres"),
            Self::MySql => ("Local MySQL", "3306", "", "root"),
            Self::Sqlite => ("Local SQLite", "", "", ""),
            Self::ClickHouse => (
                "Local ClickHouse",
                toggles.clickhouse_port(),
                "default",
                "default",
            ),
            Self::Redis => ("Local Redis", "6379", "", ""),
            Self::SqlServer => ("Local SQL Server", "1433", "", ""),
            Self::Cassandra => ("Local Cassandra", "9042", "", ""),
        };
        [
            ("name", name),
            ("port", port),
            ("database", database),
            ("user", user),
        ]
    }
}

/// Switching engines on a new connection replaces only values still equal
/// to the previous engine's default. Secret fields are cleared separately.
pub(super) fn switch_defaults(
    from: Engine,
    to: Engine,
    toggles: Toggles,
    current: impl Fn(&str) -> String,
) -> Vec<(&'static str, String)> {
    from.defaults(toggles)
        .into_iter()
        .zip(to.defaults(toggles))
        .filter(|((key, old), _)| current(key).trim() == *old)
        .map(|(_, (key, new))| (key, new.to_owned()))
        .collect()
}

/// Initial text for engine-specific fields when editing a saved record.
pub(super) fn initial_values(
    settings: &DevelopmentEngineConnection,
) -> Vec<(&'static str, String)> {
    use DevelopmentEngineConnection::*;
    let endpoint = settings.endpoint();
    let mut values = vec![("name", settings.name().to_owned())];
    let options = match settings {
        PostgreSQL(_) => return Vec::new(),
        SQLite(c) => {
            values.push(("path", c.path.clone()));
            if let Some(version) = c.options.cipher_compatibility {
                values.push(("cipher-compatibility", version.to_string()));
            }
            for (name, hash) in [
                ("cipher-kdf", c.options.cipher_kdf_hash),
                ("cipher-hmac", c.options.cipher_hmac_hash),
            ] {
                if let Some(hash) = hash {
                    values.push((name, hash.name().into()));
                }
            }
            if let Some(salt) = &c.options.cipher_salt {
                values.push(("cipher-salt", salt.clone()));
            }
            if let Some(on) = c.options.cipher_use_hmac {
                values.push(("cipher-use-hmac", if on { "on" } else { "off" }.into()));
            }
            if !c.options.sqlite_extensions.is_empty() {
                values.push((
                    "sqlite-extensions",
                    serde_json::to_string(&c.options.sqlite_extensions)
                        .expect("extension metadata serializes"),
                ));
            }
            if !c.options.sqlite_attachments.is_empty() {
                values.push((
                    "attachments",
                    serde_json::to_string(&c.options.sqlite_attachments)
                        .expect("string fields serialize"),
                ));
            }
            if let Some(settings) = &c.options.sqlite_pragmas {
                values.push(("sqlite-pragmas", settings.clone()));
            }
            for (key, number) in [
                ("cipher-page", c.options.cipher_page_size),
                ("cipher-header", c.options.cipher_plaintext_header_size),
                ("cipher-iter", c.options.cipher_kdf_iter),
                ("sqlite-cache", c.options.sqlite_cache_kib),
                ("sqlite-mmap", c.options.sqlite_mmap_bytes),
            ] {
                if let Some(n) = number {
                    values.push((key, n.to_string()));
                }
            }
            values.push((
                "busy-timeout",
                c.options
                    .busy_timeout_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_default(),
            ));
            return values;
        }
        MySQL(c) => &c.options,
        ClickHouse(c) => {
            values.push(("url-path", c.url_path.clone()));
            for (key, number) in [
                ("ch-threads", c.options.max_threads.map(u64::from)),
                ("ch-time", c.options.max_execution_time.map(u64::from)),
                ("ch-memory", c.options.max_memory_usage),
            ] {
                if let Some(n) = number {
                    values.push((key, n.to_string()));
                }
            }
            &c.options
        }
        Redis(c) => &c.options,
        SqlServer(c) | Cassandra(c) => &c.options,
    };
    for (key, n) in [
        ("mysql-lock-wait", options.mysql_lock_wait_secs),
        ("redis-connect", options.redis_connect_timeout_ms),
        ("redis-command", options.redis_command_timeout_ms),
        ("ch-connect", options.clickhouse_connect_timeout_ms),
        ("ch-query", options.clickhouse_query_timeout_ms),
        ("ch-browse", options.clickhouse_browse_timeout_ms),
        ("sql-connect", options.sql_connect_timeout_ms),
        ("sql-query", options.sql_query_timeout_ms),
        ("sql-packet", options.sql_packet_size),
        ("mysql-connect", options.mysql_connect_timeout_ms),
        ("mysql-statement", options.mysql_statement_timeout_ms),
        ("mysql-idle", options.mysql_wait_timeout_secs),
        ("mysql-read", options.mysql_net_read_timeout_secs),
        ("mysql-write", options.mysql_net_write_timeout_secs),
        ("sql-lock-timeout", options.sql_lock_timeout_ms),
        ("cql-page-size", options.cassandra_page_size),
        ("cql-keepalive", options.cassandra_keepalive_secs),
        ("cql-pool", options.cassandra_pool_size),
        ("cql-connect", options.cassandra_connect_timeout_ms),
        ("cql-request", options.cassandra_request_timeout_ms),
        ("cql-agreement", options.cassandra_schema_agreement_ms),
    ] {
        if let Some(n) = n {
            values.push((key, n.to_string()));
        }
    }
    for (key, bound) in [
        ("tls-min-version", options.tls_min_version),
        ("tls-max-version", options.tls_max_version),
    ] {
        if let Some(version) = bound {
            values.push((key, version.as_str().to_owned()));
        }
    }
    let database_key = if matches!(settings, Redis(_)) {
        "db-number"
    } else {
        "database"
    };
    let port = if matches!(settings, SqlServer(_)) && endpoint.host.contains('\\') {
        String::new()
    } else {
        endpoint.port.unwrap_or_default().to_string()
    };
    values.extend([
        ("host", endpoint.host),
        ("port", port),
        (database_key, endpoint.database),
        ("user", endpoint.user),
    ]);
    for (key, option) in [
        ("root-cert", &options.ca_path),
        ("client-cert", &options.client_cert),
        ("client-key", &options.client_key),
        ("server-name", &options.server_name),
        ("redis-sentinel", &options.redis_sentinel),
        ("redis-peers", &options.redis_peers),
        ("cql-metadata", &options.cassandra_schema_metadata),
        ("cql-routing", &options.cassandra_routing),
        ("cql-read-policy", &options.cassandra_read_policy),
        ("mysql-mode", &options.mysql_sql_mode),
        ("transaction-isolation", &options.transaction_isolation),
        ("sql-vault-key", &options.sql_vault_key),
        ("sql-vault-tenant", &options.sql_vault_tenant),
        ("sql-vault-identity", &options.sql_vault_identity),
        ("sql-enclave-hgs", &options.sql_enclave_hgs),
        ("sql-keystore", &options.sql_keystore),
        ("sql-key-alias", &options.sql_key_alias),
        ("sql-app", &options.sql_application_name),
        ("sql-language", &options.sql_language),
        ("sql-date-format", &options.sql_date_format),
        ("mysql-hosts", &options.mysql_hosts),
        ("mysql-target", &options.mysql_target),
        ("sentinel-user", &options.redis_sentinel_user),
        ("redis-client", &options.redis_client_name),
        ("ch-compression", &options.clickhouse_compression),
        ("ch-aggregates", &options.clickhouse_aggregate_output),
        ("sql-workstation", &options.sql_workstation_id),
        ("ch-settings", &options.clickhouse_settings),
        ("mysql-socket", &options.mysql_socket),
        ("mysql-server-key", &options.mysql_server_key),
        ("mysql-charset", &options.mysql_charset),
        ("mysql-collation", &options.mysql_collation),
        ("mysql-time-zone", &options.mysql_time_zone),
        ("cql-bundle", &options.cassandra_bundle),
        ("local-dc", &options.local_dc),
        ("peers", &options.cassandra_peers),
        ("rack", &options.cassandra_rack),
        ("consistency", &options.consistency),
        ("serial-consistency", &options.serial_consistency),
        ("compression", &options.compression),
    ] {
        if let Some(text) = option {
            values.push((key, text.clone()));
        }
    }
    values
}

/// Saved route of a non-PostgreSQL record, for the shared tunnel editor.
pub(super) fn stored_tunnel(
    settings: &DevelopmentEngineConnection,
) -> Option<DevelopmentSshTunnel> {
    match settings {
        DevelopmentEngineConnection::MySQL(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::ClickHouse(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::Redis(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::PostgreSQL(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::SqlServer(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::Cassandra(c) => c.ssh_tunnel.clone(),
        DevelopmentEngineConnection::SQLite(_) => None,
    }
}

pub(super) struct Policy {
    pub(super) environment: DevelopmentEnvironment,
    pub(super) safe_mode: DevelopmentSafeMode,
    pub(super) read_only: bool,
}

impl Policy {
    pub(super) fn of(settings: &DevelopmentEngineConnection) -> Self {
        let (environment, safe_mode, read_only) = match settings {
            DevelopmentEngineConnection::PostgreSQL(c) => (c.environment, c.safe_mode, c.read_only),
            DevelopmentEngineConnection::MySQL(c) => (c.environment, c.safe_mode, c.read_only),
            DevelopmentEngineConnection::SQLite(c) => (c.environment, c.safe_mode, c.read_only),
            DevelopmentEngineConnection::ClickHouse(c) => (c.environment, c.safe_mode, c.read_only),
            DevelopmentEngineConnection::Redis(c) => (c.environment, c.safe_mode, c.read_only),
            DevelopmentEngineConnection::SqlServer(c)
            | DevelopmentEngineConnection::Cassandra(c) => {
                (c.environment, c.safe_mode, c.read_only)
            }
        };
        Self {
            environment,
            safe_mode,
            read_only,
        }
    }
}

/// Builds a non-PostgreSQL record from form text. Field limits are enforced
/// again by the backend; this only parses numbers and trims paths.
pub(super) fn input(
    engine: Engine,
    value: impl Fn(&str) -> String,
    policy: Policy,
    toggles: Toggles,
    ssh_tunnel: Option<DevelopmentSshTunnel>,
) -> Result<DevelopmentEngineConnection, String> {
    if engine == Engine::SqlServer && toggles.managed_identity && ssh_tunnel.is_some() {
        return Err("Turn off SSH to use an Azure VM managed identity".into());
    }
    if engine == Engine::SqlServer && toggles.always_encrypted {
        let vault = !value("sql-vault-key").trim().is_empty()
            || !value("sql-vault-tenant").trim().is_empty()
            || !value("sql-vault-identity").trim().is_empty();
        if vault {
            if ssh_tunnel.is_some() {
                return Err("Use a direct connection for Azure Key Vault".into());
            }
            if !value("sql-keystore").trim().is_empty()
                || !value("sql-key-alias").trim().is_empty()
                || !value("sql-key-password").is_empty()
            {
                return Err("Clear the local keystore fields before using Azure Key Vault".into());
            }
            if value("sql-vault-key").trim().is_empty()
                || value("sql-vault-tenant").trim().is_empty()
            {
                return Err("Enter both the versioned key URL and the Azure tenant ID".into());
            }
        } else if value("sql-keystore").trim().is_empty()
            || value("sql-key-alias").trim().is_empty()
        {
            return Err("Select a local keystore and alias or enter an Azure Key Vault key".into());
        }
    }
    let bundle = engine == Engine::Cassandra && toggles.cql_bundle;
    if bundle && ssh_tunnel.is_some() {
        return Err("Turn off SSH to use a Cassandra bundle".into());
    }
    if bundle && value("cql-bundle").trim().is_empty() {
        return Err("Choose a secure connect bundle".into());
    }
    let port = || {
        if engine == Engine::Redis && value("host").trim().starts_with('/') {
            return Ok(6379);
        }
        if engine == Engine::SqlServer && value("host").contains('\\') {
            if !value("port").trim().is_empty() {
                return Err("Clear Port to look up a named SQL Server instance".into());
            }
            // The instance suffix selects discovery. The stored port remains
            // the engine default and is never used as a fallback target.
            return Ok(1433);
        }
        value("port")
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| "Port must be between 1 and 65535".to_string())
    };
    let Policy {
        environment,
        safe_mode,
        read_only,
    } = policy;
    let optional = |key: &str| {
        if !toggles.shows(engine, key) {
            return None;
        }
        let text = value(key).trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    let number = |key: &str| {
        optional(key)
            .map(|v| {
                v.parse::<u32>()
                    .map_err(|_| format!("Enter a non-negative whole number for {key}"))
            })
            .transpose()
    };
    let options = AdapterOptions {
        mysql_sql_mode: optional("mysql-mode"),
        mysql_lock_wait_secs: number("mysql-lock-wait")?,
        redis_connect_timeout_ms: number("redis-connect")?,
        redis_command_timeout_ms: number("redis-command")?,
        redis_client_name: optional("redis-client"),
        clickhouse_connect_timeout_ms: number("ch-connect")?,
        clickhouse_query_timeout_ms: number("ch-query")?,
        clickhouse_browse_timeout_ms: number("ch-browse")?,
        clickhouse_compression: optional("ch-compression"),
        clickhouse_aggregate_output: optional("ch-aggregates").map(|v| v.to_ascii_lowercase()),
        sql_connect_timeout_ms: number("sql-connect")?,
        sql_query_timeout_ms: number("sql-query")?,
        sql_packet_size: number("sql-packet")?,
        sql_workstation_id: optional("sql-workstation"),
        mysql_connect_timeout_ms: number("mysql-connect")?,
        mysql_statement_timeout_ms: number("mysql-statement")?,
        mysql_wait_timeout_secs: number("mysql-idle")?,
        mysql_net_read_timeout_secs: number("mysql-read")?,
        mysql_net_write_timeout_secs: number("mysql-write")?,
        transaction_isolation: optional("transaction-isolation"),
        sql_application_name: optional("sql-app"),
        sql_language: optional("sql-language"),
        sql_date_format: optional("sql-date-format"),
        sql_lock_timeout_ms: number("sql-lock-timeout")?,
        mysql_hosts: optional("mysql-hosts"),
        mysql_target: optional("mysql-target"),
        mysql_balance_hosts: engine == Engine::MySql && toggles.mysql_balance,
        mysql_clear_password: engine == Engine::MySql && toggles.mysql_clear_password,
        redis_cluster: engine == Engine::Redis && toggles.redis_cluster,
        redis_sentinel_user: optional("sentinel-user"),
        clickhouse_native: engine == Engine::ClickHouse && toggles.clickhouse_native,
        clickhouse_session: engine == Engine::ClickHouse
            && !toggles.clickhouse_native
            && toggles.clickhouse_session,
        clickhouse_settings: optional("ch-settings"),
        sqlcipher: engine == Engine::Sqlite && toggles.sqlcipher,
        cipher_raw_key: engine == Engine::Sqlite && toggles.sqlcipher && toggles.cipher_raw_key,
        cipher_page_size: number("cipher-page")?,
        cipher_plaintext_header_size: number("cipher-header")?,
        cipher_salt: optional("cipher-salt"),
        cipher_use_hmac: optional("cipher-use-hmac")
            .map(|v| match v.to_ascii_lowercase().as_str() {
                "on" | "1" => Ok(true),
                "off" | "0" => Ok(false),
                _ => Err("Use on or off for page HMAC"),
            })
            .transpose()?,
        cipher_kdf_iter: number("cipher-iter")?,
        cipher_kdf_hash: optional("cipher-kdf")
            .map(|v| v.parse::<dbunk_lib::backend::CipherHash>())
            .transpose()?,
        cipher_hmac_hash: optional("cipher-hmac")
            .map(|v| v.parse::<dbunk_lib::backend::CipherHash>())
            .transpose()?,
        cipher_compatibility: optional("cipher-compatibility")
            .map(|v| v.parse::<u8>().map_err(|_| "Use SQLCipher 1 through 4"))
            .transpose()?,
        sqlite_extensions: optional("sqlite-extensions")
            .map(|v| {
                serde_json::from_str(&v)
                    .map_err(|_| "Enter trusted extensions as a JSON array with path and sha256")
            })
            .transpose()?
            .unwrap_or_default(),
        sqlite_attachments: optional("attachments")
            .map(|v| {
                serde_json::from_str(&v)
                    .map_err(|_| "Enter attachments with schema, path and optional key mode")
            })
            .transpose()?
            .unwrap_or_default(),
        mysql_socket: optional("mysql-socket"),
        mysql_no_key_retrieval: engine == Engine::MySql && toggles.mysql_no_key_retrieval,
        mysql_server_key: optional("mysql-server-key"),
        mysql_charset: optional("mysql-charset"),
        mysql_collation: optional("mysql-collation"),
        mysql_time_zone: optional("mysql-time-zone"),
        sqlite_pragmas: optional("sqlite-pragmas"),
        sqlite_cache_kib: number("sqlite-cache")?,
        sqlite_mmap_bytes: number("sqlite-mmap")?,
        max_threads: number("ch-threads")?,
        max_execution_time: number("ch-time")?,
        max_memory_usage: optional("ch-memory")
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| "Enter a memory limit in bytes")
            })
            .transpose()?,
        tls_min_version: optional("tls-min-version")
            .map(|v| v.parse::<dbunk_lib::backend::TlsVersion>())
            .transpose()?,
        tls_max_version: optional("tls-max-version")
            .map(|v| v.parse::<dbunk_lib::backend::TlsVersion>())
            .transpose()?,
        ca_path: optional("root-cert"),
        client_cert: optional("client-cert"),
        client_key: optional("client-key"),
        server_name: optional("server-name"),
        redis_sentinel: optional("redis-sentinel"),
        redis_peers: optional("redis-peers"),
        redis_resp3: engine == Engine::Redis && toggles.redis_resp3,
        local_dc: optional("local-dc"),
        cassandra_bundle: optional("cql-bundle"),
        cassandra_peers: optional("peers"),
        cassandra_rack: optional("rack"),
        cassandra_page_size: number("cql-page-size")?,
        cassandra_keepalive_secs: number("cql-keepalive")?,
        cassandra_pool_size: number("cql-pool")?,
        cassandra_connect_timeout_ms: number("cql-connect")?,
        cassandra_request_timeout_ms: number("cql-request")?,
        cassandra_schema_agreement_ms: number("cql-agreement")?,
        cassandra_schema_metadata: optional("cql-metadata"),
        cassandra_routing: optional("cql-routing"),
        cassandra_read_policy: optional("cql-read-policy"),
        cassandra_seeds_only: engine == Engine::Cassandra && toggles.seeds_only,
        consistency: optional("consistency"),
        serial_consistency: optional("serial-consistency"),
        compression: optional("compression"),
        aad_token: engine == Engine::SqlServer && toggles.aad_token,
        sql_vault_key: optional("sql-vault-key"),
        sql_vault_tenant: optional("sql-vault-tenant"),
        sql_vault_identity: optional("sql-vault-identity"),
        sql_enclave_hgs: optional("sql-enclave-hgs"),
        sql_keystore: optional("sql-keystore"),
        sql_key_alias: optional("sql-key-alias"),
        sql_strict: engine == Engine::SqlServer && toggles.sql_strict,
        sql_kerberos: engine == Engine::SqlServer && toggles.kerberos,
        sql_azure_cli: engine == Engine::SqlServer && toggles.azure_cli,
        sql_managed_identity: engine == Engine::SqlServer && toggles.managed_identity,
        sql_azure_redirect: engine == Engine::SqlServer && toggles.azure_redirect,
        mysql_tls: if engine == Engine::MySql {
            toggles.mysql_tls
        } else {
            None
        },
        foreign_keys: if engine == Engine::Sqlite {
            toggles.foreign_keys
        } else {
            None
        },
        busy_timeout_ms: optional("busy-timeout")
            .map(|v| {
                v.parse::<u32>()
                    .ok()
                    .filter(|ms| *ms <= i32::MAX as u32)
                    .ok_or("Busy timeout must be between 0 and 2147483647 ms")
            })
            .transpose()?,
        ..AdapterOptions::default()
    };
    Ok(match engine {
        Engine::Postgres => return Err("PostgreSQL uses its dedicated form input".into()),
        Engine::MySql => DevelopmentEngineConnection::MySQL(DevelopmentMySqlConnection {
            name: value("name"),
            host: value("host").trim().into(),
            port: port()?,
            database: value("database").trim().into(),
            user: value("user"),
            environment,
            safe_mode,
            read_only,
            ssl: toggles.mysql_mode() != MySqlTlsMode::Disabled,
            options,
            ssh_tunnel,
        }),
        Engine::Sqlite => DevelopmentEngineConnection::SQLite(DevelopmentSqliteConnection {
            name: value("name"),
            path: value("path").trim().into(),
            options,
            environment,
            safe_mode,
            read_only,
        }),
        Engine::ClickHouse => {
            DevelopmentEngineConnection::ClickHouse(DevelopmentClickHouseConnection {
                name: value("name"),
                host: value("host").trim().into(),
                port: port()?,
                database: value("database").trim().into(),
                user: value("user"),
                environment,
                safe_mode,
                read_only,
                use_https: toggles.https,
                options,
                url_path: optional("url-path").unwrap_or_default(),
                ssh_tunnel,
            })
        }
        Engine::Redis => DevelopmentEngineConnection::Redis(DevelopmentRedisConnection {
            name: value("name"),
            host: value("host").trim().into(),
            port: port()?,
            db_number: value("db-number")
                .trim()
                .parse()
                .map_err(|_| "Redis database number must be between 0 and 255")?,
            user: value("user"),
            environment,
            safe_mode,
            read_only,
            use_tls: toggles.redis_tls,
            verify_tls_cert: toggles.redis_verify,
            options,
            ssh_tunnel,
        }),
        Engine::SqlServer | Engine::Cassandra => {
            let sql = engine == Engine::SqlServer;
            let remote = DevelopmentRemoteConnection {
                name: value("name"),
                // Bundle discovery supplies all addresses. Never use a prior host as fallback.
                host: if bundle {
                    "bundle.invalid".into()
                } else {
                    value("host").trim().into()
                },
                port: if bundle { 9042 } else { port()? },
                database: value("database").trim().into(),
                user: if options.sql_managed_identity {
                    value("user").trim().to_owned()
                } else if options.aad_token || options.sql_kerberos || options.sql_azure_cli {
                    String::new()
                } else {
                    value("user")
                },
                environment,
                safe_mode,
                read_only,
                use_tls: if sql {
                    toggles.sql_tls
                } else {
                    toggles.cassandra_tls
                },
                verify_tls_cert: if sql {
                    toggles.sql_verify
                } else {
                    toggles.cassandra_verify
                },
                ssh_tunnel,
                options,
            };
            if sql {
                DevelopmentEngineConnection::SqlServer(remote)
            } else {
                DevelopmentEngineConnection::Cassandra(remote)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn policy() -> Policy {
        Policy {
            environment: DevelopmentEnvironment::Production,
            safe_mode: DevelopmentSafeMode::Strict,
            read_only: true,
        }
    }

    fn values(pairs: &[(&str, &str)]) -> impl Fn(&str) -> String {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned().unwrap_or_default()
    }

    #[test]
    fn field_sets_follow_the_selected_engine() {
        assert!(Engine::Postgres.shows("root-cert"));
        assert!(!Toggles::default().shows(Engine::MySql, "root-cert"));
        assert!(Engine::Sqlite.shows("path"));
        for key in [
            "host",
            "port",
            "user",
            "password",
            "database",
            "tunnel-jump",
        ] {
            assert!(!Toggles::default().shows(Engine::Sqlite, key), "{key}");
        }
        let mut encrypted = Toggles::default();
        encrypted.flip(Toggle::SqlCipher);
        assert!(encrypted.shows(Engine::Sqlite, "password"));
        assert!(encrypted.shows(Engine::Sqlite, "cipher-compatibility"));
        assert!(!encrypted.shows(Engine::Sqlite, "host"));
        assert!(Engine::Redis.shows("db-number"));
        assert!(!Engine::Redis.shows("database"));
        assert!(Engine::ClickHouse.shows("url-path"));
        assert!(!Engine::MySql.shows("url-path"));
        for engine in Engine::ALL {
            for key in ["name", "project", "folder", "color"] {
                assert!(engine.shows(key), "{engine:?} {key}");
            }
        }
    }

    #[test]
    fn switching_engines_replaces_only_untouched_defaults() {
        let current = values(&[
            ("name", "Local PostgreSQL"),
            ("port", "5432"),
            ("database", "billing"),
            ("user", "postgres"),
        ]);
        let changes = switch_defaults(Engine::Postgres, Engine::MySql, Toggles::default(), current);
        assert_eq!(
            changes,
            [
                ("name", "Local MySQL".to_owned()),
                ("port", "3306".to_owned()),
                ("user", "root".to_owned()),
            ]
        );
    }

    #[test]
    fn inputs_parse_per_engine_and_carry_policy_toggles_and_route() {
        let toggles = Toggles {
            mysql_tls: Some(MySqlTlsMode::Disabled),
            https: true,
            redis_tls: true,
            redis_verify: false,
            ..Toggles::default()
        };
        let redis = input(
            Engine::Redis,
            values(&[
                ("name", "Cache"),
                ("host", " cache.local "),
                ("port", "6380"),
                ("db-number", "4"),
            ]),
            policy(),
            toggles,
            Some(DevelopmentSshTunnel::new("edge")),
        )
        .unwrap();
        let DevelopmentEngineConnection::Redis(redis) = redis else {
            panic!("Redis input")
        };
        assert_eq!(
            (redis.host.as_str(), redis.port, redis.db_number),
            ("cache.local", 6380, 4)
        );
        assert!(redis.use_tls && !redis.verify_tls_cert && redis.read_only);
        assert_eq!(redis.ssh_tunnel.as_ref().unwrap().bastion_id, "edge");
        assert_eq!(
            Toggles::from_settings(&DevelopmentEngineConnection::Redis(redis.clone())),
            Toggles {
                redis_tls: true,
                redis_verify: false,
                ..Toggles::default()
            }
        );
        let clickhouse = input(
            Engine::ClickHouse,
            values(&[
                ("name", "Events"),
                ("host", "ch"),
                ("port", "8443"),
                ("url-path", " /ch "),
            ]),
            policy(),
            toggles,
            None,
        )
        .unwrap();
        let DevelopmentEngineConnection::ClickHouse(clickhouse) = clickhouse else {
            panic!("ClickHouse input")
        };
        assert!(clickhouse.use_https);
        assert_eq!(clickhouse.url_path, "/ch");
        let sqlite = input(
            Engine::Sqlite,
            values(&[("name", "File"), ("path", " /data/app.db ")]),
            policy(),
            toggles,
            Some(DevelopmentSshTunnel::new("ignored")),
        )
        .unwrap();
        let DevelopmentEngineConnection::SQLite(sqlite) = sqlite else {
            panic!("SQLite input")
        };
        assert_eq!(sqlite.path, "/data/app.db");
        for (engine, pairs) in [
            (Engine::MySql, vec![("port", "0")]),
            (Engine::ClickHouse, vec![("port", "x")]),
            (Engine::Redis, vec![("port", "6379"), ("db-number", "256")]),
        ] {
            assert!(input(engine, values(&pairs), policy(), toggles, None).is_err());
        }
        assert!(input(Engine::Postgres, values(&[]), policy(), toggles, None).is_err());
    }

    #[test]
    fn driver_fields_survive_edits_without_attaching_to_other_engines() {
        let toggles = Toggles {
            https: true,
            redis_tls: true,
            mysql_tls: Some(MySqlTlsMode::VerifyIdentity),
            mysql_clear_password: true,
            mysql_no_key_retrieval: true,
            foreign_keys: Some(true),
            ..Toggles::default()
        };
        let pairs = [
            ("name", "Example"),
            ("path", "/tmp/f.db"),
            ("host", "db.example"),
            ("mysql-server-key", "/tmp/public.pem"),
            ("database", "inventory"),
            ("user", "reader"),
            ("db-number", "12"),
            ("root-cert", " /certs/root.pem "),
            ("client-cert", "/certs/user.pem"),
            ("client-key", "/certs/user.key"),
            ("server-name", "db.example"),
            ("local-dc", "dc1"),
            ("consistency", "ONE"),
            ("serial-consistency", "SERIAL"),
            ("compression", "lz4"),
            ("busy-timeout", "0"),
            ("sqlite-cache", "16384"),
            ("sqlite-pragmas", "recursive_triggers=on"),
            ("sqlite-mmap", "0"),
            ("ch-time", "10"),
            ("ch-memory", "8589934592"),
            ("ch-threads", "2"),
            ("mysql-charset", "utf8mb4"),
            ("mysql-time-zone", "+00:00"),
            ("mysql-collation", "utf8mb4_bin"),
            ("redis-sentinel", "orders"),
            ("redis-peers", "db:6379=localhost:8000"),
            ("redis-connect", "20000"),
            ("redis-command", "12345"),
            ("redis-client", "studio"),
            ("sql-connect", "22000"),
            ("sql-query", "23456"),
            ("sql-packet", "8192"),
            ("sql-workstation", "dbunk"),
            ("ch-connect", "24000"),
            ("ch-query", "34567"),
            ("ch-browse", "45678"),
            ("ch-compression", "gzip"),
            ("ch-aggregates", "final"),
        ];
        for engine in Engine::ALL.into_iter().filter(|e| *e != Engine::Postgres) {
            let mut fields = pairs.to_vec();
            fields.push(engine.defaults(toggles)[1]);
            let saved = input(engine, values(&fields), policy(), toggles, None).unwrap();
            let initial = initial_values(&saved);
            let fields = initial
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>();
            let rebuilt = input(
                engine,
                values(&fields),
                Policy::of(&saved),
                Toggles::from_settings(&saved),
                None,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&rebuilt).unwrap(),
                serde_json::to_value(&saved).unwrap()
            );
            let options = match &rebuilt {
                DevelopmentEngineConnection::MySQL(c) => &c.options,
                DevelopmentEngineConnection::Redis(c) => &c.options,
                DevelopmentEngineConnection::SqlServer(c)
                | DevelopmentEngineConnection::Cassandra(c) => &c.options,
                DevelopmentEngineConnection::SQLite(c) => &c.options,
                DevelopmentEngineConnection::ClickHouse(c) => &c.options,
                _ => unreachable!(),
            };
            assert_eq!(
                options.ca_path.as_deref(),
                (engine != Engine::Sqlite).then_some("/certs/root.pem")
            );
            assert_eq!(options.local_dc.is_some(), engine == Engine::Cassandra);
            assert_eq!(
                options.busy_timeout_ms,
                (engine == Engine::Sqlite).then_some(0)
            );
            assert_eq!(options.mysql_tls.is_some(), engine == Engine::MySql);
            assert_eq!(
                options.redis_peers.as_deref(),
                (engine == Engine::Redis).then_some("db:6379=localhost:8000")
            );
            assert_eq!(options.mysql_clear_password, engine == Engine::MySql);
            assert_eq!(options.mysql_no_key_retrieval, engine == Engine::MySql);
            assert_eq!(
                options.mysql_server_key.as_deref(),
                (engine == Engine::MySql).then_some("/tmp/public.pem")
            );
            assert_eq!(options.mysql_charset.is_some(), engine == Engine::MySql);
            assert_eq!(
                options.max_memory_usage.is_some(),
                engine == Engine::ClickHouse
            );
            assert_eq!(
                options.sqlite_mmap_bytes.is_some(),
                engine == Engine::Sqlite
            );
            assert_eq!(options.sqlite_pragmas.is_some(), engine == Engine::Sqlite);
            assert_eq!(options.redis_sentinel.is_some(), engine == Engine::Redis);
            for (selected, connect, query) in [
                (
                    Engine::Redis,
                    options.redis_connect_timeout_ms,
                    options.redis_command_timeout_ms,
                ),
                (
                    Engine::SqlServer,
                    options.sql_connect_timeout_ms,
                    options.sql_query_timeout_ms,
                ),
                (
                    Engine::ClickHouse,
                    options.clickhouse_connect_timeout_ms,
                    options.clickhouse_query_timeout_ms,
                ),
            ] {
                assert_eq!(
                    (connect.is_some(), query.is_some()),
                    (selected == engine, selected == engine)
                );
            }
            assert_eq!(
                options.redis_client_name.as_deref(),
                (engine == Engine::Redis).then_some("studio")
            );
            assert_eq!(
                options.sql_workstation_id.as_deref(),
                (engine == Engine::SqlServer).then_some("dbunk")
            );
            assert_eq!(
                options.sql_packet_size,
                (engine == Engine::SqlServer).then_some(8192)
            );
            assert_eq!(
                options.clickhouse_aggregate_output.as_deref(),
                (engine == Engine::ClickHouse).then_some("final")
            );
            assert_eq!(
                options.clickhouse_compression.as_deref(),
                (engine == Engine::ClickHouse).then_some("gzip")
            );
            assert_eq!(
                options.clickhouse_browse_timeout_ms,
                (engine == Engine::ClickHouse).then_some(45678)
            );
            assert_eq!(
                options.client_key.is_some(),
                !matches!(engine, Engine::SqlServer | Engine::Sqlite)
            );
        }
    }

    #[test]
    fn encrypted_columns_preserve_ticket_or_entra_login_in_either_order() {
        for method in [
            Toggle::Kerberos,
            Toggle::AzureCli,
            Toggle::EntraToken,
            Toggle::ManagedIdentity,
        ] {
            for order in [
                [method, Toggle::AlwaysEncrypted],
                [Toggle::AlwaysEncrypted, method],
            ] {
                let mut toggles = Toggles::default();
                toggles.flip(Toggle::AzureRedirect);
                for toggle in order {
                    toggles.flip(toggle);
                }
                assert!(toggles.always_encrypted && toggles.get(method));
                assert!(toggles.sql_tls && toggles.sql_verify);
                assert!(!toggles.azure_redirect);
                assert_eq!(
                    toggles.shows(Engine::SqlServer, "password"),
                    method == Toggle::EntraToken
                );
                assert_eq!(
                    toggles.shows(Engine::SqlServer, "user"),
                    method == Toggle::ManagedIdentity
                );
            }
        }
    }

    #[test]
    fn gss_requires_ticket_and_clears_when_switching_credentials() {
        let mut toggles = Toggles::default();
        toggles.flip(Toggle::PgGssEncryption);
        assert!(!toggles.pg_gss_encryption);
        toggles.flip(Toggle::PgTicket);
        toggles.flip(Toggle::PgGssEncryption);
        assert!(toggles.pg_gss_encryption);
        for field in [
            "password",
            "root-cert",
            "pg-negotiation",
            "pg-min-protocol",
            "pg-max-protocol",
            "channel-binding",
            "pg-passfile",
        ] {
            assert!(!toggles.shows(Engine::Postgres, field));
        }
        toggles.flip(Toggle::PgPassfile);
        assert!(!toggles.pg_ticket && !toggles.pg_gss_encryption);
        assert!(toggles.shows(Engine::Postgres, "root-cert"));
    }

    #[test]
    fn vault_and_enclave_fields_round_trip_only_with_verified_always_encrypted() {
        let key = "https://workspace.vault.azure.net/keys/orders/0123456789abcdef0123456789abcdef";
        let hgs = "https://hgs.example.test/Attestation";
        let fields = [
            ("host", "db.example.test"),
            ("port", "1433"),
            ("user", "reader"),
            ("sql-vault-key", key),
            ("sql-vault-tenant", "86afdbe9-8ae1-43c7-a8da-d473791f7806"),
            ("sql-vault-identity", "system"),
            ("sql-enclave-hgs", hgs),
        ];
        let mut toggles = Toggles::default();
        toggles.flip(Toggle::AlwaysEncrypted);
        let saved = input(Engine::SqlServer, values(&fields), policy(), toggles, None).unwrap();
        assert!(Toggles::from_settings(&saved).always_encrypted);
        let restored = initial_values(&saved);
        assert!(restored.contains(&("sql-vault-identity", "system".to_owned())));
        assert!(restored.contains(&("sql-vault-key", key.to_owned())));
        assert!(restored.contains(&("sql-enclave-hgs", hgs.to_owned())));
        let mut conflict = fields.to_vec();
        conflict.push(("sql-key-password", "old secret"));
        assert!(
            input(
                Engine::SqlServer,
                values(&conflict),
                policy(),
                toggles,
                None
            )
            .is_err()
        );
        toggles.flip(Toggle::AlwaysEncrypted);
        let DevelopmentEngineConnection::SqlServer(off) =
            input(Engine::SqlServer, values(&fields), policy(), toggles, None).unwrap()
        else {
            panic!()
        };
        assert!(
            off.options.sql_vault_key.is_none()
                && off.options.sql_vault_tenant.is_none()
                && off.options.sql_vault_identity.is_none()
                && off.options.sql_enclave_hgs.is_none()
        );
    }

    #[test]
    fn sql_server_discovery_is_distinct_from_an_explicit_port() {
        let build = |port: &str| {
            input(
                Engine::SqlServer,
                values(&[("host", r"db\instance"), ("port", port), ("user", "reader")]),
                policy(),
                Toggles::default(),
                None,
            )
        };
        assert!(build("1433").is_err());
        assert!(build("50120").is_err());
        let saved = build("").unwrap();
        let fields = initial_values(&saved);
        assert!(fields.contains(&("host", r"db\instance".into())));
        assert!(fields.contains(&("port", String::new())));
    }

    #[test]
    fn credentials_and_identity_fields_follow_transport_policy() {
        let mut toggles = Toggles::default();
        for engine in [Engine::SqlServer, Engine::Cassandra] {
            assert!(toggles.shows(engine, "root-cert"));
            assert!(toggles.shows(engine, "server-name"));
        }
        toggles.flip(Toggle::SqlServerTls);
        toggles.flip(Toggle::SqlServerVerify);
        toggles.flip(Toggle::EntraToken);
        assert!(toggles.sql_tls && toggles.sql_verify);
        assert!(!toggles.shows(Engine::SqlServer, "user"));
        assert!(toggles.shows(Engine::SqlServer, "password"));
        assert!(toggles.shows(Engine::Cassandra, "tunnel-jump"));
        toggles.flip(Toggle::AzureCli);
        assert!(toggles.azure_cli && toggles.sql_tls && toggles.sql_verify);
        assert!(!toggles.aad_token && !toggles.kerberos);
        for key in ["password", "user", "root-cert", "server-name"] {
            assert!(!toggles.shows(Engine::SqlServer, key));
        }
        toggles.flip(Toggle::CassandraVerify);
        assert!(!toggles.shows(Engine::Cassandra, "client-key"));
        toggles.mysql_tls = Some(MySqlTlsMode::Required);
        assert!(toggles.shows(Engine::MySql, "client-cert"));
        assert!(!toggles.shows(Engine::MySql, "root-cert"));
        toggles.mysql_tls = Some(MySqlTlsMode::Disabled);
        assert!(!toggles.shows(Engine::MySql, "client-key"));
    }

    #[test]
    fn ticket_and_bundle_modes_do_not_reuse_hidden_password_or_transport_fields() {
        let mut toggles = Toggles::default();
        toggles.flip(Toggle::PgTicket);
        assert!(!toggles.shows(Engine::Postgres, "password"));
        assert!(toggles.shows(Engine::Postgres, "pg-kerberos"));
        assert!(toggles.shows(Engine::MySql, "password"));
        toggles.flip(Toggle::CassandraTls);
        toggles.flip(Toggle::SeedsOnly);
        toggles.flip(Toggle::CqlBundle);
        let fields = [
            ("name", "db"),
            ("host", "previous.invalid"),
            ("port", "bad"),
            ("user", "token"),
            ("cql-bundle", "/tmp/demo.zip"),
            ("local-dc", "old"),
            ("client-key", "/tmp/old"),
            ("peers", "bad"),
        ];
        let built = input(Engine::Cassandra, values(&fields), policy(), toggles, None).unwrap();
        assert!(Toggles::from_settings(&built).cql_bundle);
        let DevelopmentEngineConnection::Cassandra(c) = built else {
            unreachable!()
        };
        assert!(c.verify_tls_cert && c.use_tls && !c.options.cassandra_seeds_only);
        assert_eq!(c.host, "bundle.invalid");
        assert!(
            c.options.local_dc.is_none()
                && c.options.client_key.is_none()
                && c.options.cassandra_peers.is_none()
        );
        assert_eq!(c.options.cassandra_bundle.as_deref(), Some("/tmp/demo.zip"));
        assert!(input(Engine::Cassandra, values(&[]), policy(), toggles, None).is_err());
        toggles.flip(Toggle::SqlServerVerify);
        toggles.flip(Toggle::SqlServerTls);
        toggles.flip(Toggle::SqlStrict);
        assert!(toggles.sql_tls && toggles.sql_verify && toggles.sql_strict);
    }

    #[test]
    fn raw_keys_hide_passphrase_iterations_and_disabling_encryption_clears_overrides() {
        let mut toggles = Toggles::default();
        let fields = [
            ("path", "/tmp/demo.db"),
            ("name", "demo"),
            ("cipher-iter", "15000"),
            ("cipher-kdf", "sha256"),
            ("cipher-page", "4096"),
        ];
        let parsed = |toggles| {
            let DevelopmentEngineConnection::SQLite(c) =
                input(Engine::Sqlite, values(&fields), policy(), toggles, None).unwrap()
            else {
                unreachable!()
            };
            c.options
        };
        toggles.flip(Toggle::SqlCipher);
        assert_eq!(parsed(toggles).cipher_kdf_iter, Some(15000));
        toggles.flip(Toggle::CipherRawKey);
        let raw = parsed(toggles);
        assert!(raw.cipher_raw_key);
        assert_eq!(raw.cipher_kdf_iter, None);
        assert_eq!(raw.cipher_kdf_hash.unwrap().name(), "SHA256");
        assert_eq!(raw.cipher_page_size, Some(4096));
        toggles.flip(Toggle::SqlCipher);
        let plain = parsed(toggles);
        assert!(!plain.cipher_raw_key);
        assert!(plain.cipher_kdf_hash.is_none() && plain.cipher_page_size.is_none());
    }

    #[test]
    fn managed_identity_preserves_only_its_public_client_id_and_system_trust() {
        let mut toggles = Toggles::default();
        for mode in [Toggle::AzureCli, Toggle::Kerberos, Toggle::EntraToken] {
            toggles.flip(mode);
            assert!(!toggles.managed_identity);
            toggles.flip(Toggle::ManagedIdentity);
            assert!(toggles.managed_identity && toggles.sql_tls && toggles.sql_verify);
            assert!(!toggles.azure_cli && !toggles.kerberos && !toggles.aad_token);
        }
        assert!(toggles.shows(Engine::SqlServer, "user"));
        for hidden in ["password", "server-name", "root-cert"] {
            assert!(!toggles.shows(Engine::SqlServer, hidden));
        }
        for id in ["", "e15d7628-c847-423a-9cc7-52fde9677104"] {
            let record = input(
                Engine::SqlServer,
                values(&[
                    ("host", "app.database.windows.net"),
                    ("port", "1433"),
                    ("user", id),
                    ("server-name", "other"),
                    ("root-cert", "/old"),
                ]),
                policy(),
                toggles,
                None,
            )
            .unwrap();
            assert!(Toggles::from_settings(&record).managed_identity);
            assert!(initial_values(&record).contains(&("user", id.into())));
            let DevelopmentEngineConnection::SqlServer(saved) = record else {
                panic!()
            };
            assert!(saved.options.sql_managed_identity);
            assert!(saved.options.ca_path.is_none() && saved.options.server_name.is_none());
        }
    }

    #[test]
    fn edit_values_round_trip_through_input() {
        let saved = DevelopmentEngineConnection::MySQL(DevelopmentMySqlConnection {
            name: "Orders".into(),
            host: "db".into(),
            port: 3307,
            database: "orders".into(),
            user: "app".into(),
            environment: DevelopmentEnvironment::Production,
            safe_mode: DevelopmentSafeMode::Strict,
            read_only: true,
            ssl: true,
            options: AdapterOptions {
                mysql_tls: Some(MySqlTlsMode::VerifyIdentity),
                tls_min_version: Some(dbunk_lib::backend::TlsVersion::V12),
                tls_max_version: Some(dbunk_lib::backend::TlsVersion::V13),
                ..Default::default()
            },
            ssh_tunnel: None,
        });
        let initial = initial_values(&saved);
        let pairs = initial
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect::<Vec<_>>();
        let rebuilt = input(
            Engine::of(&saved),
            values(&pairs),
            policy(),
            Toggles::from_settings(&saved),
            stored_tunnel(&saved),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(rebuilt).unwrap(),
            serde_json::to_value(saved).unwrap()
        );
    }
}
