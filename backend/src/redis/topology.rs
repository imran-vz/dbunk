//! Sentinel discovery is an open-time operation. All lanes pin one address,
//! verify its role independently, and retire together on connection loss.
//! A new primary is discovered only when the user reconnects.
pub(crate) mod cluster;

use super::client::{Driver, VerifiedTls};
use super::connection;
use crate::RedisStoredConnection;
use redis::{aio::MultiplexedConnection, Value};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const MAX_SENTINELS: usize = 16;
const SENTINEL_TIMEOUT: Duration = Duration::from_secs(1);
const PRIMARY_TIMEOUT: Duration = Duration::from_secs(3);
const BAD_ENDPOINT: &str = "Use a Sentinel hostname or IP address, with an optional port. Bracket IPv6 addresses with ports";

#[derive(Debug, PartialEq, Eq)]
struct Endpoint {
    host: String,
    port: u16,
}

impl Endpoint {
    fn new(host: &str, port: u16) -> Result<Self, String> {
        if port == 0 || host.is_empty() || rustls::pki_types::ServerName::try_from(host).is_err() {
            return Err(BAD_ENDPOINT.into());
        }
        Ok(Self {
            host: host.into(),
            port,
        })
    }

    fn parse(text: &str, default: u16) -> Result<Self, String> {
        let text = text.trim();
        if let Ok(addr) = text.parse::<SocketAddr>() {
            return Self::new(&addr.ip().to_string(), addr.port());
        }
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Self::new(&ip.to_string(), default);
        }
        if let Some(host) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let ip = host
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| BAD_ENDPOINT)?;
            return Self::new(&ip.to_string(), default);
        }
        if let Some((host, port)) = text.split_once(':') {
            return Self::new(host, port.parse().map_err(|_| BAD_ENDPOINT)?);
        }
        Self::new(text, default)
    }

    async fn addresses(&self) -> Result<std::vec::IntoIter<SocketAddr>, String> {
        tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .map(|addresses| addresses.collect::<Vec<_>>().into_iter())
            .map_err(|_| "Redis endpoint DNS lookup failed".into())
    }
}

fn sentinels(stored: &RedisStoredConnection) -> Result<Vec<Endpoint>, String> {
    let Some(service) = &stored.options.redis_sentinel else {
        if stored.options.redis_sentinel_user.is_some() || !stored.sentinel_password.is_empty() {
            return Err("Sentinel credentials require a Redis Sentinel service".into());
        }
        if stored.host.contains(',') {
            return Err("Multiple Redis hosts need a Sentinel service name".into());
        }
        return Ok(Vec::new());
    };
    if stored
        .options
        .redis_sentinel_user
        .as_deref()
        .is_some_and(|name| name.trim().is_empty() || name.len() > 256 || name.contains('\0'))
    {
        return Err("Enter a Sentinel username of up to 256 bytes".into());
    }
    if stored.ssh_tunnel.enabled || stored.options.tunnel_server_name.is_some() {
        return Err(
            "Redis Sentinel needs direct access to Sentinels and the discovered primary".into(),
        );
    }
    if service.is_empty()
        || service.len() > 256
        || service.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Enter a Sentinel service name of up to 256 bytes without spaces".into());
    }
    let default = if stored.port == 0 { 26379 } else { stored.port };
    let mut nodes = Vec::new();
    for text in stored.host.split(',') {
        if nodes.len() == MAX_SENTINELS {
            return Err(format!("Use at most {MAX_SENTINELS} Redis Sentinels"));
        }
        nodes.push(Endpoint::parse(text, default)?);
    }
    Ok(nodes)
}

pub(crate) fn validate_topology(stored: &RedisStoredConnection) -> Result<(), String> {
    if stored.options.redis_cluster {
        return cluster::seeds(stored).map(|_| ());
    }
    sentinels(stored).map(|_| ())
}

fn discovery_record(stored: &RedisStoredConnection, node: &Endpoint) -> RedisStoredConnection {
    // The ACL identity, database and optional TLS name belong to the
    // primary. Discovery uses the Sentinel node's own name and RESP2.
    let mut probe = stored.clone();
    probe.host.clone_from(&node.host);
    probe.port = node.port;
    probe.user = probe.options.redis_sentinel_user.take().unwrap_or_default();
    probe.password = std::mem::take(&mut probe.sentinel_password);
    probe.db_number = 0;
    probe.options.redis_sentinel = None;
    probe.options.redis_resp3 = false;
    probe.options.server_name = None;
    probe
}

async fn discover(
    stored: &RedisStoredConnection,
    node: &Endpoint,
    service: &str,
) -> Result<Endpoint, String> {
    let probe = discovery_record(stored, node);
    if !probe.user.is_empty() && probe.password.is_empty() {
        return Err("Provide the password for the Redis Sentinel user".into());
    }
    let tls = VerifiedTls::prepare(&probe).await?;
    let (mut conn, _driver) = connection::open_oneshot(&probe, tls.as_ref()).await?;
    let target: Option<(String, String)> = redis::cmd("SENTINEL")
        .arg("get-master-addr-by-name")
        .arg(service)
        .query_async(&mut conn)
        .await
        .map_err(|_| "Redis Sentinel discovery failed. Check access to the Sentinel service")?;
    let (host, port) = target.ok_or("Redis Sentinel does not know this service")?;
    Endpoint::new(
        &host,
        port.parse().map_err(|_| "Invalid Redis primary port")?,
    )
}

/// Pin the address before authentication so both lanes reach the same
/// endpoint. Never send a primary password back to a configured Sentinel,
/// including one returned by its IP instead of its hostname.
async fn primary_record(
    stored: &RedisStoredConnection,
    target: &Endpoint,
    nodes: &[Endpoint],
) -> Result<RedisStoredConnection, String> {
    let socket = target
        .addresses()
        .await?
        .next()
        .ok_or("Redis primary address not found")?;
    for node in nodes.iter().filter(|node| node.port == target.port) {
        if node
            .addresses()
            .await?
            .any(|addr| addr.ip().to_canonical() == socket.ip().to_canonical())
        {
            return Err("Redis Sentinel returned a Sentinel address as the primary".into());
        }
    }
    let mut primary = stored.clone();
    primary.options.redis_sentinel = None;
    primary.options.redis_sentinel_user = None;
    primary.sentinel_password.clear();
    primary.host = socket.ip().to_string();
    primary.port = socket.port();
    if primary.use_tls && primary.verify_tls_cert && primary.options.server_name.is_none() {
        primary.options.server_name = Some(target.host.clone());
    }
    Ok(primary)
}

fn is_primary(reply: &Value) -> bool {
    matches!(reply.as_sequence().and_then(|parts| parts.first()),
        Some(Value::BulkString(name)) if name.as_slice() == b"master")
}

pub(crate) type Socket = (MultiplexedConnection, Option<Driver>);

async fn connect<const N: usize>(
    stored: &RedisStoredConnection,
    check_role: bool,
) -> Result<[Socket; N], String> {
    let tls = VerifiedTls::prepare(stored).await?;
    let mut sockets = Vec::with_capacity(N);
    for _ in 0..N {
        let mut socket = connection::open_oneshot(stored, tls.as_ref()).await?;
        if check_role {
            let role: Value = redis::cmd("ROLE")
                .query_async(&mut socket.0)
                .await
                .map_err(|_| {
                    "Redis Sentinel primary verification failed. The user needs ROLE access"
                })?;
            if !is_primary(&role) {
                return Err("Redis Sentinel returned a node that is not the primary".to_string());
            }
        }
        sockets.push(socket);
    }
    sockets
        .try_into()
        .map_err(|_| "Redis session did not open every requested socket".into())
}

/// Open one socket for the health probe or both sockets for a session.
/// Only discovery and connection setup can try another Sentinel.
pub(crate) async fn open<const N: usize>(
    stored: &RedisStoredConnection,
) -> Result<[Socket; N], String> {
    let nodes = sentinels(stored)?;
    let Some(service) = stored.options.redis_sentinel.as_deref() else {
        return connect(stored, false).await;
    };
    let mut last_error = "Redis Sentinel discovery timed out".to_string();
    for node in &nodes {
        let target =
            match tokio::time::timeout(SENTINEL_TIMEOUT, discover(stored, node, service)).await {
                Ok(Ok(target)) => target,
                Ok(Err(error)) => {
                    last_error = error;
                    continue;
                }
                Err(_) => continue,
            };
        match tokio::time::timeout(PRIMARY_TIMEOUT, async {
            let primary = primary_record(stored, &target, &nodes).await?;
            connect(&primary, true).await
        })
        .await
        {
            Ok(Ok(sockets)) => return Ok(sockets),
            Ok(Err(error)) => last_error = error,
            Err(_) => last_error = "Redis primary connection timed out".into(),
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis::client;

    fn stored() -> RedisStoredConnection {
        serde_json::from_value(serde_json::json!({
            "id": "test", "name": "orders", "role": "",
            "host": "127.0.0.1, sentinel.example:26380, [::1]:26381",
            "port": 26379, "user": "primary-user", "password": "primary-secret",
            "dbNumber": 3, "useTls": true, "verifyTlsCert": true,
            "options": {"redisSentinel":"orders", "redisResp3":true, "serverName":"primary.example"}
        }))
        .unwrap()
    }

    #[test]
    fn discovery_never_authenticates_with_primary_credentials() {
        let stored = stored();
        assert!(client::info(&stored).is_err());
        let nodes = sentinels(&stored).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].port, 26379);
        assert_eq!(nodes[1].port, 26380);
        assert_eq!(nodes[2].host, "::1");
        for node in nodes {
            let probe = discovery_record(&stored, &node);
            assert!(probe.options.server_name.is_none());
            let info = client::info(&probe).unwrap();
            assert!(info.redis.username.is_none() && info.redis.password.is_none());
            assert_eq!(info.redis.db, 0);
            assert_eq!(info.redis.protocol, redis::ProtocolVersion::RESP2);
            assert!(matches!(
                info.addr,
                redis::ConnectionAddr::TcpTls {
                    insecure: false,
                    ..
                }
            ));
        }
    }

    #[test]
    fn sentinel_credentials_are_distinct_from_primary_authentication() {
        let mut stored = stored();
        stored.options.redis_sentinel_user = Some("sentinel".into());
        stored.sentinel_password = "sentinel-secret".into();
        let nodes = sentinels(&stored).unwrap();
        let info = client::info(&discovery_record(&stored, &nodes[0])).unwrap();
        assert_eq!(info.redis.username.as_deref(), Some("sentinel"));
        assert_eq!(info.redis.password.as_deref(), Some("sentinel-secret"));
        assert_eq!(stored.password, "primary-secret");
    }

    #[tokio::test]
    async fn primary_is_pinned_and_cannot_alias_the_sentinel_socket() {
        let stored = stored();
        let nodes = sentinels(&stored).unwrap();
        let same = Endpoint::parse("[::ffff:127.0.0.1]:26379", 0).unwrap();
        assert!(primary_record(&stored, &same, &nodes).await.is_err());
        let target = Endpoint::parse("127.0.0.1:6379", 0).unwrap();
        let primary = primary_record(&stored, &target, &nodes).await.unwrap();
        assert_eq!(
            primary.options.server_name.as_deref(),
            Some("primary.example")
        );
        let info = client::info(&primary).unwrap();
        assert_eq!(info.redis.username.as_deref(), Some("primary-user"));
        assert_eq!(info.redis.password.as_deref(), Some("primary-secret"));
        assert_eq!(info.redis.protocol, redis::ProtocolVersion::RESP3);
        assert_eq!(info.redis.db, 3);
    }

    #[test]
    fn invalid_endpoints_tunnels_and_non_primary_replies_fail_closed() {
        let mut record = stored();
        record.ssh_tunnel.enabled = true;
        assert!(validate_topology(&record).is_err());
        record.ssh_tunnel.enabled = false;
        for host in [
            "",
            "a,,b",
            "a:0",
            "a:65536",
            "redis://host",
            "a:password@host",
        ] {
            record.host = host.into();
            assert!(validate_topology(&record).is_err(), "{host}");
        }
        let reply = |name: &str| Value::Array(vec![Value::BulkString(name.as_bytes().to_vec())]);
        assert!(is_primary(&reply("master")));
        assert!(!is_primary(&reply("slave")));
        assert!(!is_primary(&reply("sentinel")));
        assert!(!is_primary(&Value::Nil));
    }
}
