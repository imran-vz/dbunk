//! Sentinel discovery pins both data lanes to one verified primary. A session
//! keeps separate, bounded discovery sockets and rechecks the destination
//! before operations. Only a verified replacement may supersede both lanes.
pub(crate) mod cluster;
mod peers;

use super::client::{Connector, Driver};
use super::connection;
use crate::RedisStoredConnection;
use peers::Peers;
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

/// An absolute filename chooses local transport. This check is pure so
/// saving a connection does not require Redis to already be running.
pub(super) fn socket_path(
    stored: &RedisStoredConnection,
) -> Result<Option<&std::path::Path>, String> {
    let host = stored.host.as_str();
    if !host.contains('/') {
        return Ok(None);
    }
    if !cfg!(unix) {
        return Err("This platform does not support Redis Unix sockets".into());
    }
    // Reserve the NUL terminator in sockaddr_un.sun_path.
    let capacity = if cfg!(any(target_os = "linux", target_os = "android")) {
        108
    } else {
        104
    };
    if !host.starts_with('/')
        || host.trim() != host
        || host.chars().any(char::is_control)
        || host
            .split('/')
            .skip(1)
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(
            "Enter an absolute Redis socket filename without relative path components".into(),
        );
    }
    if host.len() >= capacity {
        return Err(format!(
            "Redis socket paths must fit {} UTF-8 bytes",
            capacity - 1
        ));
    }
    let options = &stored.options;
    if stored.use_tls
        || options.server_name.is_some()
        || crate::dispatch::transport::has_material(options)
    {
        return Err("Disable TLS and remove TLS settings for a Redis Unix socket".into());
    }
    if stored.ssh_tunnel.enabled || options.tunnel_server_name.is_some() {
        return Err("Redis Unix sockets require a local connection without SSH".into());
    }
    if options.redis_cluster
        || options.redis_peers.is_some()
        || options.redis_sentinel.is_some()
        || options.redis_sentinel_user.is_some()
        || !stored.sentinel_password.is_empty()
    {
        return Err("Redis Unix sockets support standalone connections only. Remove Cluster and Sentinel settings".into());
    }
    Ok(Some(std::path::Path::new(host)))
}

fn sentinels(stored: &RedisStoredConnection) -> Result<Vec<Endpoint>, String> {
    if socket_path(stored)?.is_some() {
        return Ok(Vec::new());
    }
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
    Peers::parse(stored)?;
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
    probe.options.redis_peers = None;
    probe.options.redis_resp3 = false;
    probe.options.redis_client_name = None;
    probe.options.server_name = None;
    probe
}

async fn discover(
    stored: &RedisStoredConnection,
    node: &Endpoint,
    service: &str,
    cached: &mut Option<Socket>,
) -> Result<Endpoint, String> {
    // Take the connection out while a response is outstanding. A cancelled
    // or timed-out discovery must never leave an old reply for the next poll.
    let mut socket = if let Some(socket) = cached.take() {
        socket
    } else {
        let probe = discovery_record(stored, node);
        if !probe.user.is_empty() && probe.password.is_empty() {
            return Err("Provide the password for the Redis Sentinel user".into());
        }
        let prepared = Connector::prepare(&probe).await?;
        connection::open_oneshot(&probe, prepared.as_ref()).await?
    };
    let target: Option<(String, String)> = redis::cmd("SENTINEL")
        .arg("get-master-addr-by-name")
        .arg(service)
        .query_async(&mut socket.0)
        .await
        .map_err(|_| "Redis Sentinel discovery failed. Check access to the Sentinel service")?;
    *cached = Some(socket);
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
    peers: &Peers,
) -> Result<RedisStoredConnection, String> {
    let mut primary = peers.data_node(stored, target)?;
    let socket = Endpoint::new(&primary.host, primary.port)?
        .addresses()
        .await?
        .next()
        .ok_or("Redis primary address not found")?;
    for node in nodes.iter().filter(|node| node.port == socket.port()) {
        if node
            .addresses()
            .await?
            .any(|addr| addr.ip().to_canonical() == socket.ip().to_canonical())
        {
            return Err("Redis Sentinel returned a Sentinel address as the primary".into());
        }
    }
    primary.host = socket.ip().to_string();
    primary.port = socket.port();
    Ok(primary)
}

fn is_primary(reply: &Value) -> bool {
    matches!(reply.as_sequence().and_then(|parts| parts.first()),
        Some(Value::BulkString(name)) if name.as_slice() == b"master")
}

pub(crate) fn verified_primary(reply: &Value) -> bool {
    is_primary(reply)
        && matches!(
            reply.as_sequence(),
            Some([_, Value::Int(_), Value::Array(_)])
        )
}

pub(crate) type Socket = (MultiplexedConnection, Option<Driver>);

/// Name only authenticated data lanes. Do this after any necessary role
/// and node checks, every time a session installs replacement sockets.
async fn name_socket(
    stored: &RedisStoredConnection,
    conn: &mut MultiplexedConnection,
) -> Result<(), String> {
    let Some(name) = &stored.options.redis_client_name else {
        return Ok(());
    };
    let reply = redis::cmd("CLIENT")
        .arg("SETNAME")
        .arg(name)
        .query_async::<Value>(conn)
        .await;
    match reply {
        Ok(Value::Okay) => Ok(()),
        _ => Err("Redis did not accept the client name. Check CLIENT SETNAME permission".into()),
    }
}

async fn connect<const N: usize>(
    stored: &RedisStoredConnection,
    check_role: bool,
) -> Result<[Socket; N], String> {
    let prepared = Connector::prepare(stored).await?;
    let mut sockets = Vec::with_capacity(N);
    for _ in 0..N {
        let mut socket = connection::open_oneshot(stored, prepared.as_ref()).await?;
        if check_role {
            let role: Value = redis::cmd("ROLE")
                .query_async(&mut socket.0)
                .await
                .map_err(|_| {
                    "Redis Sentinel primary verification failed. The user needs ROLE access"
                })?;
            if !verified_primary(&role) {
                return Err("Redis Sentinel returned a node that is not the primary".to_string());
            }
            name_socket(stored, &mut socket.0).await?;
        }
        sockets.push(socket);
    }
    sockets
        .try_into()
        .map_err(|_| "Redis session did not open every requested socket".into())
}

#[derive(PartialEq, Eq)]
struct Primary {
    host: String,
    port: u16,
    server_name: Option<String>,
}

impl From<&RedisStoredConnection> for Primary {
    fn from(record: &RedisStoredConnection) -> Self {
        Self {
            host: record.host.clone(),
            port: record.port,
            server_name: record.options.server_name.clone(),
        }
    }
}

/// Holds original credentials only for the lifetime of the owning session.
/// Discovery sockets authenticate exclusively with the Sentinel ACL.
pub(crate) struct Sentinel {
    seed: RedisStoredConnection,
    nodes: Vec<Endpoint>,
    monitors: Vec<Option<Socket>>,
    peers: Peers,
    advertised: Option<Endpoint>,
    current: Option<Primary>,
}

impl Sentinel {
    async fn resolve(&mut self) -> Result<RedisStoredConnection, String> {
        let seed = &self.seed;
        let service = seed
            .options
            .redis_sentinel
            .as_deref()
            .ok_or("Missing Sentinel service")?;
        // Poll the configured Sentinels in parallel under one deadline. Avoid
        // selecting a stale master based on response order during failover.
        // Reserve time for DNS and both primary sockets if one Sentinel
        // stalls while a peer is returning a valid answer.
        let discovery_timeout = connection::open_timeout(seed)
            .map(|limit| limit / 3)
            .unwrap_or(SENTINEL_TIMEOUT);
        let replies =
            futures_util::future::join_all(self.nodes.iter().zip(&mut self.monitors).map(
                |(node, cached)| {
                    tokio::time::timeout(discovery_timeout, discover(seed, node, service, cached))
                },
            ))
            .await;
        let mut last_error = "Redis Sentinel discovery timed out".to_owned();
        let mut target: Option<Endpoint> = None;
        for reply in replies {
            match reply {
                Ok(Ok(next)) => {
                    if target.as_ref().is_some_and(|old| old != &next) {
                        return Err("Redis Sentinels disagree about the primary. Wait for failover to settle and reconnect".into());
                    }
                    target = Some(next);
                }
                Ok(Err(reason)) => last_error = reason,
                Err(_) => {}
            }
        }
        let target = target.ok_or(last_error)?;
        // Distinct advertisements may resolve to the same forwarding
        // socket. Never carry a transaction or cursor across that switch.
        if self.advertised.as_ref() != Some(&target) {
            self.current = None;
        }
        let record = tokio::time::timeout(
            connection::open_timeout(seed).unwrap_or(PRIMARY_TIMEOUT),
            primary_record(seed, &target, &self.nodes, &self.peers),
        )
        .await
        .map_err(|_| "Redis primary address resolution timed out")??;
        self.advertised = Some(target);
        Ok(record)
    }

    pub(crate) async fn replacement(&mut self) -> Result<Option<RedisStoredConnection>, String> {
        let primary = self.resolve().await?;
        Ok((self.current.as_ref() != Some(&Primary::from(&primary))).then_some(primary))
    }

    /// No user command is queued on these sockets. The caller must install
    /// both lanes synchronously after this returns.
    pub(crate) async fn install<const N: usize>(
        &mut self,
        primary: &RedisStoredConnection,
    ) -> Result<[Socket; N], String> {
        let sockets = tokio::time::timeout(
            connection::open_timeout(primary).unwrap_or(PRIMARY_TIMEOUT),
            connect(primary, true),
        )
        .await
        .map_err(|_| "Redis primary connection timed out")??;
        self.current = Some(Primary::from(primary));
        Ok(sockets)
    }
}

pub(crate) async fn open_session<const N: usize>(
    stored: &RedisStoredConnection,
) -> Result<([Socket; N], Option<Sentinel>), String> {
    let peers = Peers::parse(stored)?;
    let nodes = sentinels(stored)?;
    if nodes.is_empty() {
        let mut sockets = connect(stored, false).await?;
        for (conn, _) in &mut sockets {
            name_socket(stored, conn).await?;
        }
        return Ok((sockets, None));
    }
    let mut sentinel = Sentinel {
        seed: stored.clone(),
        peers,
        advertised: None,
        monitors: (0..nodes.len()).map(|_| None).collect(),
        nodes,
        current: None,
    };
    let primary = sentinel.resolve().await?;
    let sockets = sentinel.install(&primary).await?;
    Ok((sockets, Some(sentinel)))
}

/// A health probe never retains a monitor or a copy of the credentials.
pub(crate) async fn open<const N: usize>(
    stored: &RedisStoredConnection,
) -> Result<[Socket; N], String> {
    open_session(stored).await.map(|(sockets, _)| sockets)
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
        assert!(primary_record(&stored, &same, &nodes, &Peers::default())
            .await
            .is_err());
        let target = Endpoint::parse("127.0.0.1:6379", 0).unwrap();
        let primary = primary_record(&stored, &target, &nodes, &Peers::default())
            .await
            .unwrap();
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

    #[tokio::test]
    async fn sentinel_checks_the_mapped_destination_and_preserves_the_advertised_identity() {
        let mut stored = stored();
        stored.options.server_name = None;
        stored.options.redis_peers = Some("db-1:6379=127.0.0.1:16379,db-2:6379=127.0.0.1:16380@replica.example,db-3:6379=127.0.0.1:26379".into());
        let nodes = sentinels(&stored).unwrap();
        let monitor = discovery_record(&stored, &nodes[0]);
        assert_eq!(monitor.port, 26379);
        assert!(monitor.options.redis_peers.is_none() && monitor.options.server_name.is_none());
        let map = Peers::parse(&stored).unwrap();
        for (host, port, identity) in [("db-1", 16379, "db-1"), ("db-2", 16380, "replica.example")]
        {
            let target = Endpoint::new(host, 6379).unwrap();
            let node = primary_record(&stored, &target, &nodes, &map)
                .await
                .unwrap();
            assert_eq!(node.host, "127.0.0.1");
            assert_eq!(node.port, port);
            assert_eq!(node.options.server_name.as_deref(), Some(identity));
            assert!(node.sentinel_password.is_empty());
            assert!(client::info(&node).is_ok());
        }
        // Both an unlisted replacement and a mapped monitor are refused
        // before either could receive a data-node password.
        for host in ["db-3", "127.0.0.1"] {
            let target = Endpoint::new(host, 6379).unwrap();
            assert!(primary_record(&stored, &target, &nodes, &map)
                .await
                .is_err());
        }
    }

    #[test]
    fn peer_mappings_reject_ambiguous_destinations_and_unverified_names() {
        let mut record = stored();
        for bad in [
            "",
            "a=b:1000",
            "a:6379=b",
            "a:0=b:1234",
            "a:1=b:65536",
            "a:1=b:1,",
            "a:1=b:1,A:1=c:2",
            "a:1=B:1,c:2=b:1",
            "a:1=[::ffff:127.0.0.1]:1,c:2=127.0.0.1:1",
            "a:1=::1:1234",
            "a:1=0.0.0.0:2",
            "a:1=b:1@",
            "a:1=b:1@user@host",
            "a:1=redis://db:1234",
            "a:1=db:1234@host:80",
        ] {
            record.options.redis_peers = Some(bad.into());
            assert!(validate_topology(&record).is_err(), "{bad}");
        }
        record.options.redis_peers = Some("[2001:db8::1]:6379=[::1]:16379@redis.example".into());
        assert!(validate_topology(&record).is_ok());
        record.verify_tls_cert = false;
        assert!(validate_topology(&record).is_err());
        record.options.redis_peers = Some("a:1=b:1".into());
        record.options.redis_sentinel = None;
        record.host = "db.example".into();
        assert!(validate_topology(&record).is_err());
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
        let reply = |name: &str| {
            Value::Array(vec![
                Value::BulkString(name.as_bytes().to_vec()),
                Value::Int(123),
                Value::Array(Vec::new()),
            ])
        };
        assert!(verified_primary(&reply("master")));
        assert!(!verified_primary(&Value::Array(vec![Value::BulkString(
            b"master".to_vec()
        )])));
        assert!(!verified_primary(&reply("slave")));
        assert!(!verified_primary(&reply("sentinel")));
        assert!(!verified_primary(&Value::Nil));
    }
}
