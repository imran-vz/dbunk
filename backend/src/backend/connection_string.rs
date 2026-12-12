//! Offline connection prefill. A password never enters settings or diagnostics.
//! Unknown options are refused instead of silently changing transport policy.
use super::{
    connection_uri::{decode_component, MAX_URI_BYTES},
    AdapterOptions, DevelopmentClickHouseConnection, DevelopmentEngineConnection as Form,
    DevelopmentMySqlConnection, DevelopmentRedisConnection, DevelopmentRemoteConnection,
    DevelopmentSqliteConnection, MySqlTlsMode,
};
use std::collections::HashMap;

mod ado;

pub struct Imported {
    pub settings: Form,
    pub password: String,
    pub sentinel_password: String,
}

const INVALID: &str = "Invalid connection string. Check the scheme, host, port and escaping";
const CONFLICT: &str = "The connection string contains conflicting or repeated options";
const UNKNOWN: &str = "Unsupported connection option. Enter it manually in the connection form";

#[derive(Default)]
struct Params(HashMap<String, String>);
impl Params {
    fn query(&mut self, input: &str, clickhouse: bool) -> Result<(), String> {
        if input.is_empty() {
            return Ok(());
        }
        let mut settings = Vec::new();
        for (i, pair) in input.split('&').enumerate() {
            if i >= 64 {
                return Err(INVALID.into());
            }
            let (key, value) = pair.split_once('=').ok_or(INVALID)?;
            let key = decode(key)?;
            let value = decode(value)?;
            if clickhouse && !clickhouse_option(&key) {
                let key = clickhouse_setting_name(&key);
                settings.push(crate::clickhouse::settings::import_pair(&key, &value)?);
            } else {
                self.insert(&key, value)?;
            }
        }
        if !settings.is_empty() {
            if let Some(explicit) = self.take(&["settings"])? {
                settings.insert(0, explicit);
            }
            self.insert("settings", settings.join(","))?;
        }
        Ok(())
    }
    fn insert(&mut self, key: &str, value: String) -> Result<(), String> {
        let key = key.to_ascii_lowercase().replace([' ', '_', '-'], "");
        if key.is_empty()
            || key.len() > 128
            || self.0.len() >= 64
            || value.len() > 4096
            || value.chars().any(char::is_control)
        {
            return Err(INVALID.into());
        }
        if self.0.insert(key, value).is_some() {
            return Err(CONFLICT.into());
        }
        Ok(())
    }
    fn take(&mut self, names: &[&str]) -> Result<Option<String>, String> {
        let mut result = None;
        for name in names {
            if let Some(value) = self.0.remove(*name) {
                if result.replace(value).is_some() {
                    return Err(CONFLICT.into());
                }
            }
        }
        Ok(result)
    }
    fn flag(&mut self, names: &[&str]) -> Result<Option<bool>, String> {
        self.take(names)?
            .map(|v| match v.to_ascii_lowercase().as_str() {
                "yes" | "1" | "true" | "on" | "mandatory" | "required" => Ok(true),
                "no" | "0" | "false" | "off" | "optional" | "disabled" => Ok(false),
                _ => Err("Invalid switch or unsupported encryption mode".into()),
            })
            .transpose()
    }
    // JDBC and ADO.NET login and query timeouts are in seconds. Profile
    // fields and explicit *Ms URI keys are always milliseconds.
    fn duration_ms(&mut self, millis: &[&str], seconds: &[&str]) -> Result<Option<u32>, String> {
        let parse = |s: String| {
            s.parse::<u32>()
                .map_err(|_| "Expected a non-negative integer timeout".to_string())
        };
        match (self.take(millis)?, self.take(seconds)?) {
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Err(CONFLICT.into()),
            (Some(v), None) => parse(v).map(Some),
            (None, Some(v)) => parse(v)?
                .checked_mul(1000)
                .map(Some)
                .ok_or_else(|| "Timeout exceeds the supported range".into()),
        }
    }
    fn number<T: std::str::FromStr>(&mut self, key: &str) -> Result<Option<T>, String> {
        self.take(&[key])?
            .map(|s| {
                s.parse()
                    .map_err(|_| "Expected a non-negative integer option".into())
            })
            .transpose()
    }
}

// Match driver options before the shared parameter parser removes
// separators. In particular a misspelled credential or transport control
// must never be treated as an arbitrary server setting.
fn clickhouse_option(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    matches!(
        key.as_str(),
        "readonly"
            | "read_only"
            | "user"
            | "username"
            | "user_name"
            | "userid"
            | "user_id"
            | "uid"
            | "password"
            | "pwd"
            | "database"
            | "initialcatalog"
            | "initial_catalog"
            | "databasename"
            | "database_name"
            | "keyspace"
            | "db"
            | "sslca"
            | "ssl_ca"
            | "cacert"
            | "ca_cert"
            | "rootcert"
            | "root_cert"
            | "capath"
            | "ca_path"
            | "sslcert"
            | "ssl_cert"
            | "clientcert"
            | "client_cert"
            | "sslkey"
            | "ssl_key"
            | "clientkey"
            | "client_key"
            | "servername"
            | "server_name"
            | "hostnameincertificate"
            | "host_name_in_certificate"
            | "hostname_in_certificate"
            | "tlsservername"
            | "tls_server_name"
            | "tlsminversion"
            | "tls_min_version"
            | "tlsmaxversion"
            | "tls_max_version"
            | "sslminprotocolversion"
            | "ssl_min_protocol_version"
            | "sslmaxprotocolversion"
            | "ssl_max_protocol_version"
            | "tls"
            | "ssl"
            | "secure"
            | "encrypt"
            | "verify"
            | "verifytlscert"
            | "verify_tls_cert"
            | "connecttimeoutms"
            | "connect_timeout_ms"
            | "querytimeoutms"
            | "query_timeout_ms"
            | "browsetimeoutms"
            | "browse_timeout_ms"
            | "compression"
            | "clientcompression"
            | "client_compression"
            | "aggregateoutput"
            | "aggregate_output"
            | "maxthreads"
            | "max_threads"
            | "maxmemoryusage"
            | "max_memory_usage"
            | "maxexecutiontime"
            | "max_execution_time"
            | "session"
            | "settings"
            | "path"
            | "urlpath"
            | "url_path"
    )
}

// Accept snake_case, kebab-case and JDBC camelCase. Each individual
// decoded value must satisfy its own grammar before it can join a list.
fn clickhouse_setting_name(key: &str) -> String {
    let mut result = String::new();
    let mut boundary = false;
    for c in key.chars() {
        if c.is_ascii_uppercase() && boundary {
            result.push('_');
        }
        result.push(if c == '-' {
            '_'
        } else {
            c.to_ascii_lowercase()
        });
        boundary = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    result
}

fn decode(s: &str) -> Result<String, String> {
    decode_component(s).map_err(|_| INVALID.into())
}

fn split_host(value: &str) -> Result<(String, Option<u16>), String> {
    let (host, port) = if let Some(ip) = value.strip_prefix('[') {
        let (ip, suffix) = ip.split_once(']').ok_or(INVALID)?;
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(INVALID.into());
        }
        (
            ip,
            if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or(INVALID)?)
            },
        )
    } else if let Some((host, port)) = value.rsplit_once(':') {
        (host, Some(port))
    } else {
        (value, None)
    };
    if host.trim().is_empty()
        || host.chars().any(char::is_whitespace)
        || host.contains(['@', '/', '?', '%', '#', ':'])
            && host.parse::<std::net::Ipv6Addr>().is_err()
    {
        return Err(INVALID.into());
    }
    let port = port
        .map(|s| s.parse::<u16>().ok().filter(|n| *n > 0).ok_or(INVALID))
        .transpose()?;
    Ok((host.to_owned(), port))
}

pub fn parse(raw: &str) -> Result<Imported, String> {
    if raw.len() > MAX_URI_BYTES || raw.chars().any(char::is_control) {
        return Err(INVALID.into());
    }
    let mut params = Params::default();
    let raw = raw.trim();
    let url = raw.strip_prefix("jdbc:").unwrap_or(raw);
    let jdbc = url != raw;
    let location = url.strip_prefix("sqlite:").unwrap_or(url);
    let local_file = location.strip_prefix("file:").unwrap_or(location);
    let short_sqlite = (location != url || local_file != location || raw == ":memory:")
        && !local_file.starts_with("//");
    let (scheme, authority, path) = if short_sqlite {
        let (file, query) = local_file.split_once('?').unwrap_or((local_file, ""));
        if local_file.contains('#') || !(file.starts_with('/') || file == ":memory:") {
            return Err(INVALID.into());
        }
        params.query(query, false)?;
        ("sqlite".into(), String::new(), decode(file)?)
    } else if let Some((scheme, tail)) = url.split_once("://").filter(|(prefix, _)| {
        // A quoted ADO password can itself contain a URL.
        !prefix.contains(['=', ';'])
    }) {
        if scheme.eq_ignore_ascii_case("sqlserver") && tail.contains(';') {
            let (server, options) = tail.split_once(';').ok_or(INVALID)?;
            ado::parse(options, &mut params)?;
            ("sqlserver".into(), server.to_owned(), String::new())
        } else {
            if tail.contains('#') {
                return Err(INVALID.into());
            }
            let (body, query) = tail.split_once('?').unwrap_or((tail, ""));
            let (authority, path) = body.split_once('/').unwrap_or((body, ""));
            // ClickHouse JDBC defaults to HTTP. A native clickhouse:// URI uses
            // the binary protocol, even if a nonstandard port is supplied.
            let mut scheme = scheme.to_ascii_lowercase();
            if jdbc {
                scheme = match scheme.as_str() {
                    "clickhouse" | "ch" | "clickhouse:http" | "ch:http" => "clickhouse+http".into(),
                    "clickhouse:https" | "ch:https" => "clickhouse+https".into(),
                    _ => scheme,
                };
            }
            params.query(
                query,
                matches!(
                    scheme.as_str(),
                    "clickhouse" | "clickhouses" | "clickhouse+http" | "clickhouse+https" | "tcp"
                ),
            )?;
            (scheme, authority.to_owned(), decode(path)?)
        }
    } else {
        ado::parse(raw, &mut params)?;
        let value = params
            .take(&["server", "datasource", "address", "addr", "networkaddress"])?
            .ok_or(INVALID)?;
        let value = value.strip_prefix("tcp:").unwrap_or(&value);
        ("sqlserver".into(), value.replace(',', ":"), String::new())
    };
    let name = String::new();
    let environment = Default::default();
    let safe_mode = Default::default();
    let mut options = AdapterOptions::default();
    let mut sentinel_password = String::new();
    let mut read_only = params.flag(&["readonly"])?.unwrap_or(false);
    let (credentials, hosts) = authority
        .rsplit_once('@')
        .map_or((None, &*authority), |(u, h)| (Some(u), h));
    if credentials.is_some_and(|s| s.contains('@')) {
        return Err(INVALID.into());
    }
    let (userinfo, secret) = credentials
        .map(|s| s.split_once(':').map_or((s, None), |(u, p)| (u, Some(p))))
        .unwrap_or(("", None));
    let user = params
        .take(&["user", "username", "userid", "uid"])?
        .map_or_else(
            || decode(userinfo),
            |v| {
                if credentials.is_some() {
                    Err(CONFLICT.into())
                } else {
                    Ok(v)
                }
            },
        )?;
    let password = params.take(&["password", "pwd"])?.map_or_else(
        || decode(secret.unwrap_or("")),
        |v| {
            if secret.is_some() {
                Err(CONFLICT.into())
            } else {
                Ok(v)
            }
        },
    )?;
    if password.len() > 4096 || user.len() > 256 {
        return Err(INVALID.into());
    }
    if scheme == "sqlite" || scheme == "file" {
        if credentials.is_some()
            || !user.is_empty()
            || !password.is_empty()
            || !matches!(hosts, "" | "localhost" | ":memory:")
        {
            return Err(INVALID.into());
        }
        if let Some(mode) = params.take(&["mode"])? {
            match mode.as_str() {
                "ro" => read_only = true,
                "rw" if !read_only => {}
                _ => return Err("Use ro or rw for an existing SQLite file".into()),
            }
        }
        let path = if path == ":memory:" || (hosts == ":memory:" && path.is_empty()) {
            ":memory:".into()
        } else if short_sqlite {
            path
        } else {
            format!("/{path}")
        };
        if (!path.starts_with('/') && path != ":memory:") || path == "/" {
            return Err(INVALID.into());
        }
        options.busy_timeout_ms = params.number("busytimeout")?;
        options.foreign_keys = params.flag(&["foreignkeys"])?;
        options.sqlite_cache_kib = params.number("cachekib")?;
        options.sqlite_mmap_bytes = params.number("mmapsize")?;
        options.sqlite_pragmas = crate::dispatch::transport::sqlite::import(params.0)?;
        let settings = Form::SQLite(DevelopmentSqliteConnection {
            name,
            path,
            options,
            environment,
            safe_mode,
            read_only,
        });
        validate(&settings)?;
        return Ok(Imported {
            settings,
            password,
            sentinel_password,
        });
    }
    let socket = matches!(scheme.as_str(), "redis+unix" | "unix");
    let (mut host, port, others, path) = if socket {
        if !hosts.is_empty() || path.is_empty() || path.starts_with('/') || path.trim_end() != path
        {
            return Err(INVALID.into());
        }
        (format!("/{path}"), None, Vec::new(), String::new())
    } else {
        let mut all = hosts.split(',');
        let (host, port) = split_host(all.next().ok_or(INVALID)?)?;
        let others = all.collect::<Vec<_>>();
        for peer in &others {
            split_host(peer)?;
        }
        (host, port, others, path)
    };
    if others.len() > 31
        || hosts.len() > 4096
        || host.contains('\\') && !matches!(scheme.as_str(), "sqlserver" | "mssql")
    {
        return Err(INVALID.into());
    }
    let database = if let Some(database) = params.take(&[
        "database",
        "initialcatalog",
        "databasename",
        "keyspace",
        "db",
    ])? {
        if !path.is_empty() {
            return Err(CONFLICT.into());
        }
        database
    } else {
        path
    };
    if database.len() > 256 || database.contains('/') {
        return Err(INVALID.into());
    }
    options.tls_min_version = params
        .take(&["tlsminversion", "sslminprotocolversion"])?
        .map(|s| s.parse::<crate::TlsVersion>())
        .transpose()?;
    options.tls_max_version = params
        .take(&["tlsmaxversion", "sslmaxprotocolversion"])?
        .map(|s| s.parse::<crate::TlsVersion>())
        .transpose()?;
    options.ca_path = params.take(&["sslca", "cacert", "rootcert", "capath"])?;
    options.client_cert = params.take(&["sslcert", "clientcert"])?;
    options.client_key = params.take(&["sslkey", "clientkey"])?;
    options.server_name = params.take(&["servername", "hostnameincertificate", "tlsservername"])?;
    let tls = if matches!(scheme.as_str(), "sqlserver" | "mssql")
        && params
            .0
            .get("encrypt")
            .is_some_and(|s| s.eq_ignore_ascii_case("strict"))
    {
        params.take(&["encrypt", "tls", "ssl", "secure"])?;
        options.sql_strict = true;
        Some(true)
    } else if matches!(scheme.as_str(), "mysql" | "mariadb") {
        params.flag(&["tls", "ssl", "secure", "encrypt", "usessl"])?
    } else {
        params.flag(&["tls", "ssl", "secure", "encrypt"])?
    };
    let verify = params.flag(&["verify", "verifytlscert"])?;
    options.transaction_isolation = params.take(&["transactionisolation"])?;
    let settings = match scheme.as_str() {
        "mysql" | "mariadb" => {
            if verify.is_some() {
                return Err("Use ssl-mode for MySQL server verification".into());
            }
            let mode = params.take(&["sslmode"])?;
            if mode.is_some() && tls.is_some() {
                return Err(CONFLICT.into());
            }
            let mode = match mode
                .as_deref()
                .map(|s| s.to_ascii_lowercase().replace('_', "-"))
                .as_deref()
            {
                Some("disabled") => MySqlTlsMode::Disabled,
                Some("preferred") => MySqlTlsMode::Preferred,
                Some("required") => MySqlTlsMode::Required,
                Some("verify-ca") => MySqlTlsMode::VerifyCa,
                Some("verify-identity") => MySqlTlsMode::VerifyIdentity,
                Some("verify-full") if scheme == "mariadb" => MySqlTlsMode::VerifyIdentity,
                Some("trust") if scheme == "mariadb" => MySqlTlsMode::Required,
                Some("disable") if scheme == "mariadb" => MySqlTlsMode::Disabled,
                None => match tls {
                    Some(false) => MySqlTlsMode::Disabled,
                    Some(true) => MySqlTlsMode::VerifyIdentity,
                    None => MySqlTlsMode::Preferred,
                },
                _ => return Err("Unsupported MySQL SSL mode".into()),
            };
            options.mysql_tls = Some(mode);
            options.mysql_target = params.take(&["targetsessionattrs", "mysqltarget"])?;
            options.mysql_balance_hosts = match params
                .take(&["loadbalancehosts", "mysqlbalancehosts"])?
                .as_deref()
            {
                None | Some("disable" | "false" | "0") => false,
                Some("random" | "true" | "1") => true,
                _ => return Err("Use random or disable for MySQL host balancing".into()),
            };
            options.mysql_hosts = (!others.is_empty()).then(|| others.join(","));
            options.mysql_socket = params.take(&["socket", "unixsocket"])?;
            let jdbc_encoding = jdbc && params.0.contains_key("characterencoding");
            options.mysql_charset = params
                .take(&["charset", "characterencoding"])?
                .map(|value| {
                    if jdbc_encoding && value.eq_ignore_ascii_case("UTF-8") {
                        "utf8mb4".into()
                    } else {
                        value
                    }
                });
            options.mysql_no_key_retrieval =
                params.flag(&["allowpublickeyretrieval", "getserverpublickey"])? == Some(false);
            options.mysql_server_key = params.take(&[
                "serverrsapublickeyfile",
                "serverpublickeypath",
                "serverrsapublickey",
            ])?;
            options.mysql_collation = params.take(&["collation", "connectioncollation"])?;
            options.mysql_time_zone = params.take(&["timezone", "connectiontimezone"])?;
            options.mysql_sql_mode = params.take(&["sqlmode"])?;
            options.mysql_lock_wait_secs = params.number("innodblockwaittimeout")?;
            options.mysql_connect_timeout_ms = params.number("connecttimeoutms")?;
            options.mysql_statement_timeout_ms = params.number("statementtimeoutms")?;
            options.mysql_wait_timeout_secs = params.number("waittimeout")?;
            options.mysql_net_read_timeout_secs = params.number("netreadtimeout")?;
            options.mysql_net_write_timeout_secs = params.number("netwritetimeout")?;
            if jdbc && params.0.contains_key("connecttimeout") {
                if options.mysql_connect_timeout_ms.is_some() {
                    return Err(CONFLICT.into());
                }
                options.mysql_connect_timeout_ms = params.number("connecttimeout")?;
            }
            if params.0.contains_key("maxexecutiontime") {
                if options.mysql_statement_timeout_ms.is_some() {
                    return Err(CONFLICT.into());
                }
                options.mysql_statement_timeout_ms = params.number("maxexecutiontime")?;
            }
            Form::MySQL(DevelopmentMySqlConnection {
                options,
                name,
                host,
                port: port.unwrap_or(3306),
                database,
                user,
                environment,
                safe_mode,
                read_only,
                ssl: mode != MySqlTlsMode::Disabled,
                ssh_tunnel: None,
            })
        }
        "redis+unix" | "unix" | "redis" | "rediss" | "redis+sentinel" | "rediss+sentinel"
        | "redis+cluster" | "rediss+cluster" => {
            if socket && (tls == Some(true) || verify.is_some()) {
                return Err(CONFLICT.into());
            }
            let encrypted = scheme.starts_with("rediss");
            if encrypted && tls == Some(false) {
                return Err(CONFLICT.into());
            }
            let use_tls = tls.unwrap_or(encrypted);
            options.redis_client_name = params.take(&["clientname"])?;
            options.redis_connect_timeout_ms = params.duration_ms(
                &["connecttimeoutms", "socketconnecttimeoutms"],
                &["socketconnecttimeout"],
            )?;
            options.redis_command_timeout_ms =
                params.duration_ms(&["commandtimeoutms", "sockettimeoutms"], &["sockettimeout"])?;
            options.redis_cluster = params
                .flag(&["cluster"])?
                .unwrap_or(scheme.ends_with("+cluster"));
            if scheme.ends_with("+cluster") && !options.redis_cluster {
                return Err(CONFLICT.into());
            }
            options.redis_peers = params.take(&["redispeers", "addressmap", "natmap"])?;
            options.redis_sentinel = params.take(&["sentinel", "servicename", "mastername"])?;
            if scheme.ends_with("+sentinel") && options.redis_sentinel.is_none() {
                return Err("Include the Sentinel service name".into());
            }
            options.redis_sentinel_user = params.take(&["sentineluser"])?;
            sentinel_password = params.take(&["sentinelpassword"])?.unwrap_or_default();
            if !sentinel_password.is_empty() && options.redis_sentinel.is_none() {
                return Err(CONFLICT.into());
            }
            options.redis_resp3 = match params.take(&["protocol", "resp"])?.as_deref() {
                Some("3" | "resp3") => true,
                Some("2" | "resp2") | None => false,
                _ => return Err("Choose RESP 2 or 3".into()),
            };
            let default_port = if options.redis_sentinel.is_some() {
                26379
            } else {
                6379
            };
            if !others.is_empty() {
                host = hosts.to_owned()
            }
            let db_number = if database.is_empty() {
                0
            } else {
                database
                    .parse()
                    .map_err(|_| "Invalid Redis database number")?
            };
            Form::Redis(DevelopmentRedisConnection {
                options,
                name,
                host,
                port: port.unwrap_or(default_port),
                db_number,
                user,
                environment,
                safe_mode,
                read_only,
                use_tls,
                verify_tls_cert: verify.unwrap_or(true),
                ssh_tunnel: None,
            })
        }
        "clickhouse" | "clickhouses" | "clickhouse+http" | "clickhouse+https" | "tcp" => {
            if verify == Some(false) || !others.is_empty() {
                return Err(UNKNOWN.into());
            }
            let encrypted = matches!(scheme.as_str(), "clickhouses" | "clickhouse+https");
            if encrypted && tls == Some(false) {
                return Err(CONFLICT.into());
            }
            let use_https = tls.unwrap_or(encrypted);
            options.clickhouse_native =
                matches!(scheme.as_str(), "clickhouse" | "clickhouses" | "tcp");
            let default_port = match (options.clickhouse_native, use_https) {
                (true, true) => 9440,
                (true, false) => 9000,
                (false, true) => 8443,
                (false, false) => 8123,
            };
            options.clickhouse_connect_timeout_ms = params.number("connecttimeoutms")?;
            options.clickhouse_query_timeout_ms = params.number("querytimeoutms")?;
            options.clickhouse_browse_timeout_ms = params.number("browsetimeoutms")?;
            options.clickhouse_compression = params
                .take(&["compression", "clientcompression"])?
                .map(|v| v.to_ascii_lowercase());
            options.clickhouse_aggregate_output = params
                .take(&["aggregateoutput"])?
                .map(|v| v.to_ascii_lowercase());
            options.max_threads = params.number("maxthreads")?;
            options.max_memory_usage = params.number("maxmemoryusage")?;
            options.max_execution_time = params.number("maxexecutiontime")?;
            options.clickhouse_session = params.flag(&["session"])?.unwrap_or(false);
            options.clickhouse_settings = params.take(&["settings"])?;
            let url_path = params.take(&["urlpath", "path"])?.unwrap_or_default();
            Form::ClickHouse(DevelopmentClickHouseConnection {
                name,
                options,
                host,
                port: port.unwrap_or(default_port),
                user,
                database,
                url_path,
                use_https,
                environment,
                safe_mode,
                read_only,
                ssh_tunnel: None,
            })
        }
        "sqlserver" | "mssql" | "cassandra" | "cassandras" => {
            let tds = matches!(scheme.as_str(), "sqlserver" | "mssql");
            let mut verify_tls_cert = verify.unwrap_or(true);
            if scheme == "cassandras" && tls == Some(false) {
                return Err(CONFLICT.into());
            }
            if tds {
                if !others.is_empty() {
                    return Err(INVALID.into());
                }
                if let Some(trust) = params.flag(&["trustservercertificate"])? {
                    if verify.is_some() {
                        return Err(CONFLICT.into());
                    }
                    verify_tls_cert = !trust;
                }
                options.sql_connect_timeout_ms = params.duration_ms(
                    &["connecttimeoutms", "logintimeoutms"],
                    &["logintimeout", "connecttimeout", "connectiontimeout"],
                )?;
                options.sql_query_timeout_ms = params.duration_ms(
                    &["querytimeoutms", "commandtimeoutms"],
                    &["querytimeout", "commandtimeout"],
                )?;
                options.sql_packet_size = params.number("packetsize")?;
                options.sql_workstation_id = params.take(&["workstationid", "wsid"])?;
                options.sql_application_name = params.take(&["applicationname", "app"])?;
                options.sql_language = params.take(&["language", "currentlanguage"])?;
                options.sql_date_format = params.take(&["dateformat"])?;
                options.sql_lock_timeout_ms = params.number("locktimeout")?;
                if params.flag(&["integratedsecurity", "trustedconnection"])? == Some(true) {
                    return Err("Select Kerberos explicitly for integrated authentication".into());
                }
                match params
                    .take(&["applicationintent"])?
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("readonly") => read_only = true,
                    None | Some("readwrite") => {}
                    _ => return Err(UNKNOWN.into()),
                }
                if let Some(instance) = params.take(&["instancename"])? {
                    if host.contains('\\') || port.is_some() {
                        return Err(CONFLICT.into());
                    }
                    host = format!("{host}\\{instance}");
                }
                if host.contains('\\') && port.is_some() {
                    return Err(CONFLICT.into());
                }
            } else {
                if !others.is_empty() {
                    host = hosts.to_owned()
                }
                options.local_dc = params.take(&["localdc", "localdatacenter"])?;
                options.cassandra_rack = params.take(&["rack"])?;
                options.cassandra_page_size = params.number("pagesize")?;
                options.cassandra_keepalive_secs = params.number("keepaliveseconds")?;
                options.cassandra_pool_size = params.number("poolsize")?;
                options.cassandra_connect_timeout_ms = params.number("connecttimeoutms")?;
                options.cassandra_request_timeout_ms = params.number("requesttimeoutms")?;
                options.cassandra_schema_agreement_ms = params.number("schemaagreementms")?;
                options.cassandra_schema_metadata = params.take(&["schemametadata"])?;
                options.cassandra_routing = params.take(&["routing"])?;
                options.cassandra_read_policy = params.take(&["readpolicy"])?;
                options.cassandra_seeds_only = params.flag(&["seedsonly"])?.unwrap_or(false);
                options.cassandra_peers = params.take(&["peers"])?;
                options.consistency = params.take(&["consistency"])?;
                options.serial_consistency = params.take(&["serialconsistency"])?;
                options.compression = params.take(&["compression"])?;
            }
            let remote = DevelopmentRemoteConnection {
                options,
                name,
                host,
                port: port.unwrap_or(if tds { 1433 } else { 9042 }),
                user,
                database,
                environment,
                safe_mode,
                read_only,
                use_tls: tls.unwrap_or(tds || scheme == "cassandras"),
                verify_tls_cert,
                ssh_tunnel: None,
            };
            if tds {
                Form::SqlServer(remote)
            } else {
                Form::Cassandra(remote)
            }
        }
        _ => {
            return Err("Choose a supported connection URI or SQL Server connection string".into())
        }
    };
    if !params.0.is_empty() {
        return Err(UNKNOWN.into());
    }
    validate(&settings)?;
    Ok(Imported {
        settings,
        password,
        sentinel_password,
    })
}

// Exercise the same option checks as Save. Allow the user to supply a missing
// login after prefill and avoid reflecting raw URI fragments in any error.
fn validate(form: &Form) -> Result<(), String> {
    let mut copy = form.clone();
    match &mut copy {
        Form::PostgreSQL(_) => return Err(INVALID.into()),
        Form::SQLite(c) => c.name = "Import".into(),
        Form::MySQL(c) => {
            c.name = "Import".into();
            if c.user.is_empty() {
                c.user = "user".into();
            }
        }
        Form::SqlServer(c) | Form::Cassandra(c) => {
            c.name = "Import".into();
            if matches!(form, Form::SqlServer(_)) && c.user.is_empty() {
                c.user = "user".into();
            }
        }
        Form::Redis(c) => c.name = "Import".into(),
        Form::ClickHouse(c) => c.name = "Import".into(),
    }
    copy.into_stored("prefill".into(), None)
        .map(|_| ())
        .map_err(|_| {
            "Invalid or incompatible driver options. Check TLS, hosts and credentials.".into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_bounds_require_a_verified_transport_and_cannot_be_ignored() {
        use crate::TlsVersion::{V12, V13};
        for uri in [
            "mysql://u@db/app?sslmode=verify_identity&tlsMinVersion=1.2&tlsMaxVersion=TLSv1.3",
            "rediss://db/0?tls_min_version=1.2&tls_max_version=1.3",
            "clickhouse+https://db/main?ssl_min_protocol_version=TLSv1.2&tlsMaxVersion=1.3",
            "cassandras://db/app?tls_min_version=1.2&tls_max_version=1.3",
            "Server=db;Encrypt=True;TLS Min Version=1.2;TLS Max Version=1.3",
        ] {
            let settings = parse(uri).unwrap_or_else(|e| panic!("{uri} {e}")).settings;
            let options = match settings {
                Form::MySQL(c) => c.options,
                Form::ClickHouse(c) => c.options,
                Form::Redis(c) => c.options,
                Form::SqlServer(c) | Form::Cassandra(c) => c.options,
                _ => unreachable!(),
            };
            assert_eq!(
                (options.tls_min_version, options.tls_max_version),
                (Some(V12), Some(V13))
            );
        }
        for uri in [
            "mysql://u@db/app?sslmode=preferred&tlsMinVersion=1.3",
            "redis://db/0?tlsMinVersion=1.3",
            "rediss://db/0?verify=false&tlsMaxVersion=1.2",
            "clickhouse+https://db/main?tlsMinVersion=1.3&tlsMaxVersion=1.2",
            "cassandras://db/app?tlsMinVersion=1.0",
            "Server=db;Encrypt=True;TrustServerCertificate=True;TLS Max Version=1.2",
        ] {
            assert!(parse(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn connection_budgets_keep_driver_units_and_compression_separate_from_server_settings() {
        let Form::SqlServer(sql)=parse("jdbc:sqlserver://db.example:1433;user=reader;encrypt=true;loginTimeout=20;queryTimeout=75;packetSize=8192;workstationID=studio").unwrap().settings else{panic!()};
        assert_eq!(sql.options.sql_connect_timeout_ms, Some(20000));
        assert_eq!(sql.options.sql_query_timeout_ms, Some(75000));
        assert_eq!(sql.options.sql_packet_size, Some(8192));
        assert_eq!(sql.options.sql_workstation_id.as_deref(), Some("studio"));
        let Form::Redis(redis)=parse("rediss://cache.example/1?client_name=studio&socket_connect_timeout=2&command_timeout_ms=5500").unwrap().settings else{panic!()};
        assert_eq!(redis.options.redis_connect_timeout_ms, Some(2000));
        assert_eq!(redis.options.redis_command_timeout_ms, Some(5500));
        assert_eq!(redis.options.redis_client_name.as_deref(), Some("studio"));
        let Form::ClickHouse(ch)=parse("clickhouse+https://server/db?connectTimeoutMs=19000&query_timeout_ms=71000&browse-timeout-ms=20000&compression=GZIP&aggregateOutput=HEX&connect_timeout=4").unwrap().settings else{panic!()};
        assert_eq!(ch.options.clickhouse_connect_timeout_ms, Some(19000));
        assert_eq!(ch.options.clickhouse_query_timeout_ms, Some(71000));
        assert_eq!(ch.options.clickhouse_browse_timeout_ms, Some(20000));
        assert_eq!(ch.options.clickhouse_compression.as_deref(), Some("gzip"));
        assert_eq!(
            ch.options.clickhouse_aggregate_output.as_deref(),
            Some("hex")
        );
        assert_eq!(
            ch.options.clickhouse_settings.as_deref(),
            Some("connect_timeout=4")
        );
        for invalid in [
            "Server=db;User ID=u;Connect Timeout=5;ConnectTimeoutMs=1",
            "Server=db;User ID=u;QueryTimeout=4294967295",
            "Server=db;User ID=u;Encrypt=True;Packet Size=16384",
            "Server=db;User ID=u;Workstation ID={   }",
            "redis://cache/0?client_name=a%20b",
            "redis://cache/0?commandTimeoutMs=0",
            "redis://cache/0?socket_connect_timeout=5&connectTimeoutMs=6000",
            "clickhouse://db?compression=gzip",
            "clickhouse+https://db?compression=lz4",
            "clickhouse://db?aggregateOutput=auto",
            "clickhouses://db?browseTimeoutMs=99",
            "clickhouse+http://db?connectTimeoutMs=120001",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn clickhouse_query_settings_retain_lists_and_cannot_smuggle_controls() {
        for scheme in ["clickhouses", "jdbc:ch:https", "clickhouse+https"] {
            let input=format!("{scheme}://ada:pw@db/events?settings=max_block_size%3D8192&join_algorithm=direct%2Chash&session_timezone=Etc%2FGMT%2B5&preferColumnNameToAlias=true&format_csv_delimiter=%2C&maxThreads=2");
            let Form::ClickHouse(c) = parse(&input).unwrap().settings else {
                unreachable!()
            };
            assert!(c.use_https);
            assert_eq!(c.options.max_threads, Some(2));
            assert_eq!(c.options.clickhouse_settings.as_deref(), Some("max_block_size=8192,join_algorithm='direct,hash',session_timezone=Etc/GMT+5,prefer_column_name_to_alias=1,format_csv_delimiter=','"));
        }
        for query in [
            "settings=join_use_nulls%3D1&joinUseNulls=0",
            "join_use_nulls=1&join-use-nulls=false",
            "max_threads=1&maxThreads=2",
            "max__threads=4",
            "pass_word=private",
            "session_id=private",
            "query=private",
            "join_algorithm=hash%2Cpassword%3Dprivate",
            "max_block_size=10%2Cjoin_use_nulls%3D1",
            "session_timezone=UTC%26password%3Dprivate",
            "max_block_size=1&result_overflow_mode=break",
            "async_insert=true&wait_for_async_insert=false",
            "join_use_nulls=1&join_Use_Nulls=0",
            "join_use_nulls=1&unknown=private",
        ] {
            let Err(message) = parse(&format!("clickhouse://user:private@db/data?{query}")) else {
                panic!("unexpectedly accepted {query}")
            };
            assert!(!message.contains("private"));
        }
    }

    #[test]
    fn jdbc_transport_defaults_are_specific_to_the_driver() {
        for (uri, native, tls, port) in [
            ("clickhouse://db/default", true, false, 9000),
            ("jdbc:clickhouse://db/default", false, false, 8123),
            ("jdbc:ch:http://db:9000/default", false, false, 9000),
            ("jdbc:clickhouse:https://db/default", false, true, 8443),
            ("jdbc:ch://db:1234/default?ssl=true", false, true, 1234),
        ] {
            let Form::ClickHouse(c) = parse(uri).unwrap().settings else {
                panic!()
            };
            assert_eq!(
                (c.options.clickhouse_native, c.use_https, c.port),
                (native, tls, port)
            );
        }
        assert!(parse("jdbc:ch:https://db/default?ssl=false").is_err());
        let Form::MySQL(c) =
            parse("jdbc:mariadb://db/orders?sslMode=verify-full&characterEncoding=UTF-8")
                .unwrap()
                .settings
        else {
            panic!()
        };
        assert_eq!(c.options.mysql_tls, Some(MySqlTlsMode::VerifyIdentity));
        assert_eq!(c.options.mysql_charset.as_deref(), Some("utf8mb4"));
        assert!(parse("jdbc:mysql://db/orders?sslMode=trust").is_err());
    }

    #[test]
    fn local_file_options_and_jdbc_do_not_change_the_file_or_access_mode() {
        for input in [
            "file:/tmp/a%20b?mode=ro",
            "jdbc:sqlite:/tmp/a%20b?mode=ro",
            "sqlite:///tmp/a%20b?mode=ro",
        ] {
            let Form::SQLite(settings) = parse(input).unwrap().settings else {
                unreachable!()
            };
            assert_eq!(settings.path, "/tmp/a b");
            assert!(settings.read_only);
        }
        assert!(parse("file:relative.sqlite").is_err());
        let Form::SQLite(c) = parse("sqlite:///tmp/a%3Fb%23c%253F?mode=ro")
            .unwrap()
            .settings
        else {
            unreachable!()
        };
        assert_eq!(c.path, "/tmp/a?b#c%3F");
        assert!(c.read_only);
        assert!(parse("file:/tmp/a?mode=rwc").is_err());
        assert!(parse("jdbc:sqlite::memory:?mode=ro").is_err());
        let Form::SQLite(s) =
            parse("jdbc:sqlite:/tmp/rows.db?temp_store=memory&recursiveTriggers=1&threads=3")
                .unwrap()
                .settings
        else {
            unreachable!()
        };
        assert_eq!(
            s.options.sqlite_pragmas.as_deref(),
            Some("recursive_triggers=ON,temp_store=MEMORY,threads=3")
        );
        assert!(parse("sqlite:///tmp/rows.db?temp_store=memory%2Cthreads%3D4").is_err());
        assert_eq!(
            parse("Server=db;User ID=u;Password='my://local;pw';Trusted_Connection=no")
                .unwrap()
                .password,
            "my://local;pw"
        );
    }
    #[test]
    fn strict_sql_server_import_never_turns_into_optional_encryption() {
        for raw in [
            "Server=tcp:db.example,1433;Encrypt=Strict",
            "jdbc:sqlserver://db.example:1433;encrypt=strict;trustServerCertificate=false",
        ] {
            let Form::SqlServer(c) = parse(raw).unwrap().settings else {
                panic!()
            };
            assert!(c.options.sql_strict && c.use_tls && c.verify_tls_cert);
        }
    }

    #[test]
    fn mysql_rsa_options_import_without_reading_files() {
        for uri in [
            "jdbc:mysql://db/app?allowPublicKeyRetrieval=false&serverRSAPublicKeyFile=%2Ftrusted%2Fserver.pem",
            "mysql://db/app?get-server-public-key=0&server-public-key-path=%2Ftrusted%2Fserver.pem"
        ] {
            let Form::MySQL(c) = parse(uri).unwrap().settings else {panic!()};
            assert!(c.options.mysql_no_key_retrieval);
            assert_eq!(c.options.mysql_server_key.as_deref(), Some("/trusted/server.pem"));
            assert!(c.options.mysql_server_key_sha256.is_none());
        }
        for uri in [
            "mysql://db/app?serverRSAPublicKeyFile=relative.pem",
            "mysql://db/app?allowPublicKeyRetrieval=false&getServerPublicKey=true",
            "redis://db/0?allowPublicKeyRetrieval=1",
        ] {
            assert!(parse(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn mysql_import_preserves_selection_without_changing_access_policy() {
        let Form::MySQL(form) = parse(
            "mysql://db1,db2:3307/app?load_balance_hosts=random&target_session_attrs=read-only",
        )
        .unwrap()
        .settings
        else {
            unreachable!()
        };
        assert_eq!(form.options.mysql_target.as_deref(), Some("read-only"));
        assert!(form.options.mysql_balance_hosts && !form.read_only);
        assert!(parse("mysql://db/app?target_session_attrs=unknown").is_err());
        let Form::MySQL(form) = parse(
            "jdbc:mysql://db/app?connectTimeout=3200&max_execution_time=75&net_read_timeout=65",
        )
        .unwrap()
        .settings
        else {
            unreachable!()
        };
        assert_eq!(form.options.mysql_connect_timeout_ms, Some(3200));
        assert_eq!(form.options.mysql_statement_timeout_ms, Some(75));
        assert_eq!(form.options.mysql_net_read_timeout_secs, Some(65));
        assert!(parse("mysql://db/app?net_write_timeout=0").is_err());
        assert!(parse("jdbc:mysql://db/app?connectTimeout=3200&connectTimeoutMs=2400").is_err());
    }

    #[test]
    fn sql_server_quoted_delimiters_never_enter_settings() {
        let parsed=parse(r#"Server=tcp:db.example,1500;Initial Catalog=app;User Id=writer;Password="secret;pa""ss";Encrypt=True;TrustServerCertificate=False;Application Intent=ReadOnly"#).unwrap();
        assert_eq!(parsed.password, "secret;pa\"ss");
        assert!(!serde_json::to_string(&parsed.settings)
            .unwrap()
            .contains("secret"));
        let Form::SqlServer(s) = parsed.settings else {
            unreachable!()
        };
        assert!(s.read_only && s.use_tls && s.verify_tls_cert);
        assert_eq!((s.port, s.database.as_str()), (1500, "app"));
        let parsed =
            parse("jdbc:sqlserver://db.example:1499;user=sa;password={abc;}}xyz};encrypt=true")
                .unwrap();
        assert_eq!(parsed.password, "abc;}xyz");
    }
    #[test]
    fn modes_hosts_and_percent_escapes_survive_import() {
        let parsed = parse(
            "mysql://a:p%40ss+word@[::1]:3308,b:3307/test?ssl-mode=VERIFY_IDENTITY&charset=utf8mb4",
        )
        .unwrap();
        assert_eq!(parsed.password, "p@ss+word");
        let Form::MySQL(c) = parsed.settings else {
            unreachable!()
        };
        assert_eq!(c.host, "::1");
        assert_eq!(c.options.mysql_hosts.as_deref(), Some("b:3307"));
        assert_eq!(c.options.mysql_tls, Some(MySqlTlsMode::VerifyIdentity));
        let parsed=parse("rediss+sentinel://app:one@a:26379,b:26380/3?sentinel=m&sentinel_password=two&protocol=3").unwrap();
        assert_eq!(
            (parsed.password.as_str(), parsed.sentinel_password.as_str()),
            ("one", "two")
        );
        let Form::Redis(c) = parsed.settings else {
            unreachable!()
        };
        assert!(c.use_tls && c.verify_tls_cert && c.options.redis_resp3);
        assert_eq!(c.db_number, 3);
        let Form::SQLite(c) = parse("sqlite:///tmp/my%20file.db?mode=ro")
            .unwrap()
            .settings
        else {
            unreachable!()
        };
        assert_eq!(c.path, "/tmp/my file.db");
        assert!(c.read_only);
        let Form::Cassandra(c) = parse("cassandras://user:a@a,b/orders?localDC=dc1&page_size=500&poolSize=2&requestTimeoutMs=3000&readPolicy=retry")
            .unwrap()
            .settings
        else {
            unreachable!()
        };
        assert_eq!(c.options.cassandra_page_size, Some(500));
        assert_eq!(c.options.cassandra_pool_size, Some(2));
        assert_eq!(c.options.cassandra_request_timeout_ms, Some(3000));
        assert_eq!(c.options.cassandra_read_policy.as_deref(), Some("retry"));
        let Form::ClickHouse(c) = parse("clickhouse+https://ada:pw@db/orders?max_threads=4")
            .unwrap()
            .settings
        else {
            unreachable!()
        };
        assert_eq!(
            (c.use_https, c.port, c.options.max_threads),
            (true, 8443, Some(4))
        );
    }
    #[test]
    fn redis_address_mapping_requires_discovery_and_verified_names() {
        let Form::Redis(c) = parse("rediss+cluster://node.example/0?addressMap=10.0.0.2%3A6379%3D127.0.0.1%3A36000%40node.example").unwrap().settings else {panic!()};
        assert_eq!(
            c.options.redis_peers.as_deref(),
            Some("10.0.0.2:6379=127.0.0.1:36000@node.example")
        );
        for uri in [
            "redis://node/0?redisPeers=a:1=b:2",
            "redis+cluster://node/0?natMap=a:1=b:2@db.example",
            "rediss+cluster://node/0?natMap=a:1=b:2,a:1=c:3",
        ] {
            assert!(parse(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn redis_socket_import_preserves_paths_and_rejects_mixed_transports() {
        let parsed =
            parse("redis+unix://alice:db%40pw@/tmp/redis%20test.sock?db=2&protocol=3").unwrap();
        assert_eq!(parsed.password, "db@pw");
        let Form::Redis(c) = parsed.settings else {
            unreachable!()
        };
        assert_eq!(c.host, "/tmp/redis test.sock");
        assert!(c.options.redis_resp3 && !c.use_tls && c.db_number == 2);
        for invalid in [
            "unix://host/tmp/file",
            "unix:///tmp/file?tls=true",
            "unix:///tmp/file?sentinel=primary",
            "redis+unix:///tmp/file?cluster=true",
        ] {
            assert!(parse(invalid).is_err());
        }
    }

    #[test]
    fn rejects_ambiguous_or_weakened_security_without_echoing_credentials() {
        for input in [
            "rediss://x:secret@host?tls=false",
            "mysql://x:secret@db?ssl-mode=required&sslMode=disabled",
            "Server=db;PWD=secret;Password=x",
            "Server=db;password={secret",
            "mssql://x:secret@db?encrypt=strict&trustServerCertificate=true",
            "mssql://x:secret@db?encrypt=strict&tls=false",
            "redis://x:secret@db?unknown=x",
            "cassandra://x:secret%0a@a",
            "sqlserver://db?password=secret&IntegratedSecurity=SSPI",
        ] {
            let Err(reason) = parse(input) else {
                panic!("ambiguous option accepted")
            };
            assert!(!reason.contains("secret"));
        }
    }
}
