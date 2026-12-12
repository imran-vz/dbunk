//! Use redis-rs's typed endpoint, keeping credentials out of URLs and
//! preserving non-ASCII ACL names, passwords, IPv6 and Unix socket paths.
use crate::dispatch::transport;
use crate::RedisStoredConnection;
use redis::aio::MultiplexedConnection;
use redis::{Client, ConnectionAddr, ConnectionInfo, RedisConnectionInfo};

use super::connection::{effective_port, redis_err};

pub(super) fn host(connection: &RedisStoredConnection) -> &str {
    let host = connection.host.trim();
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

pub(crate) fn info(connection: &RedisStoredConnection) -> Result<ConnectionInfo, String> {
    if connection.options.redis_cluster {
        return Err("A cluster connection requires a discovered primary".into());
    }
    if connection.options.redis_sentinel.is_some() {
        return Err("A Sentinel service must be resolved before Redis authentication".into());
    }
    if connection.options.redis_peers.is_some() {
        return Err("Resolve Redis peer mappings before opening a data socket".into());
    }
    let host = host(connection);
    if host.is_empty() {
        return Err("Redis host is required".into());
    }
    transport::validate_material(
        &connection.options,
        connection.use_tls,
        connection.verify_tls_cert,
    )?;
    let port = effective_port(connection);
    let addr = if let Some(path) = super::topology::socket_path(connection)? {
        ConnectionAddr::Unix(path.to_owned())
    } else if connection.use_tls {
        ConnectionAddr::TcpTls {
            host: host.into(),
            port,
            insecure: !connection.verify_tls_cert,
            tls_params: None,
        }
    } else {
        ConnectionAddr::Tcp(host.into(), port)
    };
    let password = (!connection.password.is_empty()).then(|| connection.password.clone());
    let username =
        (password.is_some() && !connection.user.is_empty()).then(|| connection.user.clone());
    Ok(ConnectionInfo {
        addr,
        redis: RedisConnectionInfo {
            username,
            password,
            db: i64::from(connection.db_number),
            protocol: if connection.options.redis_resp3 {
                redis::ProtocolVersion::RESP3
            } else {
                redis::ProtocolVersion::RESP2
            },
        },
    })
}

/// redis-rs owns the usual driver. When supplying a TLS or Unix stream
/// we must abort its task on session drop, even with a pending command.
pub(crate) struct Driver(tokio::task::JoinHandle<()>);

impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The two native session lanes use one snapshot of the TLS identity or
/// local listener. A changed local endpoint must not receive credentials.
pub(crate) struct Connector {
    transport: Transport,
    auth: RedisConnectionInfo,
}

enum Transport {
    Tls {
        connector: tokio_rustls::TlsConnector,
        server_name: rustls::pki_types::ServerName<'static>,
        host: String,
        port: u16,
    },
    #[cfg(unix)]
    Unix {
        path: std::path::PathBuf,
        identity: (u64, u64),
    },
}

#[cfg(unix)]
async fn socket_identity(path: &std::path::Path) -> Result<(u64, u64), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                "Redis Unix socket not found. Check the socket path and whether Redis is running"
            }
            std::io::ErrorKind::PermissionDenied => {
                "Permission denied opening the Redis Unix socket"
            }
            _ => "Could not inspect the Redis Unix socket",
        })?;
    if !metadata.file_type().is_socket() {
        return Err("Choose a Redis Unix socket file directly, without a symbolic link".into());
    }
    Ok((metadata.dev(), metadata.ino()))
}

impl Connector {
    pub(crate) async fn prepare(stored: &RedisStoredConnection) -> Result<Option<Self>, String> {
        let info = info(stored)?;
        #[cfg(unix)]
        if let ConnectionAddr::Unix(path) = info.addr {
            let identity = socket_identity(&path).await?;
            return Ok(Some(Self {
                transport: Transport::Unix { path, identity },
                auth: info.redis,
            }));
        }
        let redis::ConnectionAddr::TcpTls {
            host,
            port,
            insecure: false,
            ..
        } = info.addr
        else {
            if stored.options.server_name.is_some() {
                return Err("Redis server name requires verified TLS".into());
            }
            return Ok(None);
        };
        let options = stored.options.clone();
        let name = options
            .server_name
            .as_deref()
            .or(options.tunnel_server_name.as_deref())
            .unwrap_or(&host);
        let name = name
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(name)
            .to_owned();
        let server_name = rustls::pki_types::ServerName::try_from(name.clone())
            .map_err(|_| "Invalid Redis TLS server name".to_string())?;
        let config = tokio::task::spawn_blocking(move || {
            crate::dispatch::transport::verified_config(&name, &options)
        })
        .await
        .map_err(|_| "Loading Redis TLS material failed".to_string())??;
        Ok(Some(Self {
            transport: Transport::Tls {
                connector: config.into(),
                server_name,
                host,
                port,
            },
            auth: info.redis,
        }))
    }

    pub(super) async fn connect(&self) -> Result<(MultiplexedConnection, Driver), String> {
        match &self.transport {
            Transport::Tls {
                connector,
                server_name,
                host,
                port,
            } => {
                let socket = tokio::net::TcpStream::connect((host.as_str(), *port))
                    .await
                    .map_err(|error| format!("Redis connection failed: {error}"))?;
                let stream = connector
                    .connect(server_name.clone(), socket)
                    .await
                    .map_err(|error| format!("Redis TLS handshake failed: {error}"))?;
                let (connection, driver) = MultiplexedConnection::new(&self.auth, stream)
                    .await
                    .map_err(redis_err)?;
                Ok((connection, Driver(tokio::spawn(driver))))
            }
            #[cfg(unix)]
            Transport::Unix { path, identity } => {
                let stream = tokio::net::UnixStream::connect(path)
                    .await
                    .map_err(|error| match error.kind() {
                        std::io::ErrorKind::PermissionDenied => {
                            "Permission denied opening the Redis Unix socket"
                        }
                        std::io::ErrorKind::ConnectionRefused => {
                            "Redis Unix socket refused the connection. Check whether Redis is running"
                        }
                        _ => "Could not open the Redis Unix socket",
                    })?;
                if socket_identity(path).await? != *identity {
                    return Err(
                        "Redis Unix socket changed during connection. Reconnect to continue".into(),
                    );
                }
                let (connection, driver) = MultiplexedConnection::new(&self.auth, stream)
                    .await
                    .map_err(super::connection::unix_handshake_error)?;
                Ok((connection, Driver(tokio::spawn(driver))))
            }
        }
    }
}

/// Legacy manager, pub/sub, scan and console clients. The native session
/// also owns a TLS stream for connections requiring a distinct SNI name.
pub(super) async fn open(connection: &RedisStoredConnection) -> Result<Client, String> {
    let info = info(connection)?;
    #[cfg(unix)]
    if let ConnectionAddr::Unix(path) = &info.addr {
        socket_identity(path).await?;
    }
    let options = &connection.options;
    if connection.use_tls
        && connection.verify_tls_cert
        && (options.server_name.is_some() || options.tunnel_server_name.is_some())
    {
        return Err(
            "This Redis operation requires a native session to verify the remote TLS name".into(),
        );
    }
    if options.tls_min_version.is_some() || options.tls_max_version.is_some() {
        return Err(
            "This Redis operation requires a native session to enforce TLS version bounds".into(),
        );
    }
    if !transport::has_material(options) {
        return Client::open(info).map_err(redis_err);
    }
    let options = options.clone();
    tokio::task::spawn_blocking(move || {
        let root_cert = options
            .ca_path
            .as_deref()
            .map(transport::read_certificates)
            .transpose()?;
        let client_tls = match (options.client_cert, options.client_key) {
            (Some(cert), Some(key)) => Some(redis::ClientTlsConfig {
                client_cert: transport::read_certificates(&cert)?,
                client_key: transport::read_pem(&key)?,
            }),
            _ => None, // info() has already refused incomplete pairs.
        };
        Client::build_with_tls(
            info,
            redis::TlsCertificates {
                client_tls,
                root_cert,
            },
        )
        .map_err(|_| "Invalid Redis TLS material".to_string())
    })
    .await
    .map_err(|_| "Loading Redis TLS material failed".to_string())?
}

#[cfg(all(test, unix))]
mod unix_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn base() -> RedisStoredConnection {
        RedisStoredConnection {
            sentinel_password: String::new(),
            options: Default::default(),
            organization: Default::default(),
            id: "id".into(),
            name: "n".into(),
            database: String::new(),
            host: "localhost".into(),
            port: 0,
            user: String::new(),
            password: String::new(),
            role: String::new(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            last_activity_at: None,
            db_number: 0,
            use_tls: false,
            verify_tls_cert: true,
            read_only: false,
            ssh_tunnel: crate::SshTunnelConfig::default(),
        }
    }

    #[test]
    fn credentials_are_not_interpreted_as_url_syntax() {
        let mut stored = base();
        stored.user = "érin#?".into();
        stored.password = "p@ss:w/rd%?#验证".into();
        stored.host = "[::1]".into();
        stored.db_number = 255;
        let config = info(&stored).unwrap();
        assert_eq!(config.addr, ConnectionAddr::Tcp("::1".into(), 6379));
        assert_eq!(config.redis.db, 255);
        assert_eq!(config.redis.username.as_ref(), Some(&stored.user));
        assert_eq!(config.redis.password.as_ref(), Some(&stored.password));
        stored.user.clear();
        assert!(info(&stored).unwrap().redis.username.is_none());
        stored.password.clear();
        stored.user = "default".into();
        let config = info(&stored).unwrap();
        assert!(config.redis.username.is_none() && config.redis.password.is_none());
    }

    #[tokio::test]
    async fn tls_material_cannot_be_silently_ignored() {
        let mut stored = base();
        let path = |name| {
            crate::postgres::tls::testdata(name)
                .to_string_lossy()
                .into_owned()
        };
        stored.options.ca_path = Some(path("ca.pem"));
        assert!(open(&stored).await.is_err());
        stored.use_tls = true;
        stored.verify_tls_cert = false;
        assert!(open(&stored).await.is_err());
        stored.verify_tls_cert = true;
        stored.options.client_cert = Some(path("client.pem"));
        assert!(open(&stored).await.is_err());
        stored.options.client_key = Some(path("client-key.pem"));
        let client = open(&stored).await.unwrap();
        assert!(matches!(
            client.get_connection_info().addr,
            ConnectionAddr::TcpTls {
                insecure: false,
                tls_params: Some(_),
                ..
            }
        ));
    }
}
