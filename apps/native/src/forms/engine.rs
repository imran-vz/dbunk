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
    SqlServerTls,
    SqlServerVerify,
    EntraToken,
    CassandraTls,
    CassandraVerify,
    ForeignKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Toggles {
    pub(super) mysql_tls: Option<MySqlTlsMode>,
    mysql_ssl: bool,
    pub(super) https: bool,
    pub(super) redis_tls: bool,
    pub(super) redis_verify: bool,
    redis_resp3: bool,
    pub(super) sql_tls: bool,
    pub(super) sql_verify: bool,
    pub(super) aad_token: bool,
    pub(super) cassandra_tls: bool,
    pub(super) cassandra_verify: bool,
    foreign_keys: Option<bool>,
}

impl Default for Toggles {
    fn default() -> Self {
        Self {
            mysql_tls: None,
            mysql_ssl: true,
            https: false,
            redis_tls: false,
            redis_verify: true,
            redis_resp3: false,
            sql_tls: true,
            sql_verify: true,
            aad_token: false,
            cassandra_tls: true,
            cassandra_verify: true,
            foreign_keys: None,
        }
    }
}

impl Toggles {
    pub(super) fn from_settings(settings: &DevelopmentEngineConnection) -> Self {
        let mut toggles = Self::default();
        match settings {
            DevelopmentEngineConnection::MySQL(c) => {
                toggles.mysql_tls = c.options.mysql_tls;
                toggles.mysql_ssl = c.ssl;
            }
            DevelopmentEngineConnection::ClickHouse(c) => toggles.https = c.use_https,
            DevelopmentEngineConnection::Redis(c) => {
                toggles.redis_tls = c.use_tls;
                toggles.redis_resp3 = c.options.redis_resp3;
                toggles.redis_verify = c.verify_tls_cert;
            }
            DevelopmentEngineConnection::SqlServer(c) => {
                toggles.sql_tls = c.use_tls;
                toggles.sql_verify = c.verify_tls_cert;
                toggles.aad_token = c.options.aad_token;
            }
            DevelopmentEngineConnection::Cassandra(c) => {
                toggles.cassandra_tls = c.use_tls;
                toggles.cassandra_verify = c.verify_tls_cert;
            }
            DevelopmentEngineConnection::SQLite(c) => toggles.foreign_keys = c.options.foreign_keys,
            DevelopmentEngineConnection::PostgreSQL(_) => {}
        }
        toggles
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
            Toggle::SqlServerTls => self.sql_tls,
            Toggle::SqlServerVerify => self.sql_verify,
            Toggle::EntraToken => self.aad_token,
            Toggle::CassandraTls => self.cassandra_tls,
            Toggle::CassandraVerify => self.cassandra_verify,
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
            Toggle::SqlServerTls => self.sql_tls = value,
            Toggle::SqlServerVerify => self.sql_verify = value,
            Toggle::EntraToken => {
                self.aad_token = value;
                if value {
                    self.sql_tls = true;
                    self.sql_verify = true;
                }
            }
            Toggle::CassandraTls => self.cassandra_tls = value,
            Toggle::CassandraVerify => self.cassandra_verify = value,
            Toggle::ForeignKeys => self.foreign_keys = Some(value),
        }
    }

    /// Saving and rendering use the same filter. Hidden certificate paths must
    /// not get attached to a different transport after an engine or mode change.
    pub(super) fn shows(self, engine: Engine, key: &str) -> bool {
        if !engine.shows(key) {
            return false;
        }
        match key {
            "user" => engine != Engine::SqlServer || !self.aad_token,
            "root-cert" | "server-name" | "client-cert" | "client-key" => {
                let identity = matches!(key, "client-cert" | "client-key");
                match engine {
                    Engine::Postgres => true,
                    Engine::MySql => match self.mysql_mode() {
                        MySqlTlsMode::Disabled | MySqlTlsMode::Preferred => false,
                        MySqlTlsMode::Required => identity,
                        MySqlTlsMode::VerifyCa | MySqlTlsMode::VerifyIdentity => true,
                    },
                    Engine::Redis => self.redis_tls && (identity || self.redis_verify),
                    Engine::ClickHouse => self.https,
                    Engine::Cassandra => self.cassandra_tls && self.cassandra_verify,
                    Engine::SqlServer => self.sql_tls && self.sql_verify,
                    Engine::Sqlite => false,
                }
            }
            _ => true,
        }
    }
}

pub(super) const POSTGRES_ONLY: [&str; 9] = [
    "application-name",
    "time-zone",
    "lock-timeout",
    "statement-timeout",
    "idle-timeout",
    "connect-timeout",
    "keepalive",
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
        !matches!(self, Self::Sqlite | Self::Cassandra)
    }

    pub(super) fn shows(self, key: &str) -> bool {
        if key.starts_with("tunnel-") {
            return self.tunnels();
        }
        if POSTGRES_ONLY.contains(&key) {
            return self == Self::Postgres;
        }
        match key {
            "host" | "port" | "user" | "password" => self != Self::Sqlite,
            "database" => !matches!(self, Self::Sqlite | Self::Redis),
            "path" | "busy-timeout" | "sqlite-cache" | "sqlite-mmap" => self == Self::Sqlite,
            "mysql-socket" | "mysql-charset" | "mysql-collation" | "mysql-time-zone" => {
                self == Self::MySql
            }
            "ch-threads" | "ch-time" | "ch-memory" => self == Self::ClickHouse,
            "local-dc" | "consistency" | "serial-consistency" | "compression" => {
                self == Self::Cassandra
            }
            "root-cert" => self != Self::Sqlite,
            "client-cert" | "client-key" => !matches!(self, Self::Sqlite | Self::SqlServer),
            "server-name" => matches!(
                self,
                Self::Postgres | Self::Redis | Self::SqlServer | Self::Cassandra
            ),
            "url-path" => self == Self::ClickHouse,
            "db-number" | "redis-sentinel" => self == Self::Redis,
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
                if toggles.https { "8443" } else { "8123" },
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
            for (key, number) in [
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
        ("mysql-socket", &options.mysql_socket),
        ("mysql-charset", &options.mysql_charset),
        ("mysql-collation", &options.mysql_collation),
        ("mysql-time-zone", &options.mysql_time_zone),
        ("local-dc", &options.local_dc),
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
        DevelopmentEngineConnection::SQLite(_) | DevelopmentEngineConnection::Cassandra(_) => None,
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
    let port = || {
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
        mysql_socket: optional("mysql-socket"),
        mysql_charset: optional("mysql-charset"),
        mysql_collation: optional("mysql-collation"),
        mysql_time_zone: optional("mysql-time-zone"),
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
        ca_path: optional("root-cert"),
        client_cert: optional("client-cert"),
        client_key: optional("client-key"),
        server_name: optional("server-name"),
        redis_sentinel: optional("redis-sentinel"),
        redis_resp3: engine == Engine::Redis && toggles.redis_resp3,
        local_dc: optional("local-dc"),
        consistency: optional("consistency"),
        serial_consistency: optional("serial-consistency"),
        compression: optional("compression"),
        aad_token: engine == Engine::SqlServer && toggles.aad_token,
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
                url_path: value("url-path").trim().into(),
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
                host: value("host").trim().into(),
                port: port()?,
                database: value("database").trim().into(),
                user: if options.aad_token {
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
                ssh_tunnel: if sql { ssh_tunnel } else { None },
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
            assert!(!Engine::Sqlite.shows(key), "{key}");
        }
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
            foreign_keys: Some(true),
            ..Toggles::default()
        };
        let pairs = [
            ("name", "Example"),
            ("path", "/tmp/f.db"),
            ("host", "db.example"),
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
            ("sqlite-mmap", "0"),
            ("ch-time", "10"),
            ("ch-memory", "8589934592"),
            ("ch-threads", "2"),
            ("mysql-charset", "utf8mb4"),
            ("mysql-time-zone", "+00:00"),
            ("mysql-collation", "utf8mb4_bin"),
            ("redis-sentinel", "orders"),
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
            assert_eq!(options.mysql_charset.is_some(), engine == Engine::MySql);
            assert_eq!(
                options.max_memory_usage.is_some(),
                engine == Engine::ClickHouse
            );
            assert_eq!(
                options.sqlite_mmap_bytes.is_some(),
                engine == Engine::Sqlite
            );
            assert_eq!(options.redis_sentinel.is_some(), engine == Engine::Redis);
            assert_eq!(
                options.client_key.is_some(),
                !matches!(engine, Engine::SqlServer | Engine::Sqlite)
            );
        }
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
        assert!(!toggles.shows(Engine::Cassandra, "tunnel-jump"));
        toggles.flip(Toggle::CassandraVerify);
        assert!(!toggles.shows(Engine::Cassandra, "client-key"));
        toggles.mysql_tls = Some(MySqlTlsMode::Required);
        assert!(toggles.shows(Engine::MySql, "client-cert"));
        assert!(!toggles.shows(Engine::MySql, "root-cert"));
        toggles.mysql_tls = Some(MySqlTlsMode::Disabled);
        assert!(!toggles.shows(Engine::MySql, "client-key"));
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
            ssl: false,
            options: AdapterOptions::default(),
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
