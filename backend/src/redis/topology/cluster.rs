//! Explicit cluster connections trust only a validated CLUSTER SLOTS snapshot
//! obtained from a user-supplied seed or an authenticated primary. A redirect
//! never authorizes a new endpoint or a replay after a transport failure.
use super::{connect, Endpoint, Peers, Socket};
use crate::RedisStoredConnection;
use redis::Value;
use std::net::IpAddr;
use std::time::Duration;

mod redirect;
pub(crate) use redirect::Redirect;
pub(crate) mod routing;

const SLOTS: usize = 16384;
const MAX_SEEDS: usize = 16;
const MAX_PRIMARIES: usize = 32;
const MAX_CONNECTING: usize = 4;
const INVALID: &str = "Invalid Redis Cluster slot map";
pub(crate) const CHANGED: &str =
    "Redis Cluster topology could not be verified. Reconnect to discover the current primaries";

#[derive(Debug, PartialEq, Eq)]
struct Primary {
    endpoint: Endpoint,
    id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Routes {
    // Both collections are ordered by the first slot served by each primary.
    primaries: Vec<Primary>,
    owners: Box<[u8]>,
}

fn number(value: &Value) -> Result<u16, String> {
    match value {
        Value::Int(n) => u16::try_from(*n).map_err(|_| INVALID.into()),
        _ => Err(INVALID.into()),
    }
}

fn text(value: &Value) -> Result<&str, String> {
    match value {
        Value::BulkString(bytes) => std::str::from_utf8(bytes).map_err(|_| INVALID.into()),
        Value::SimpleString(s) => Ok(s),
        _ => Err(INVALID.into()),
    }
}

fn primary(value: &Value, fallback: &str) -> Result<Primary, String> {
    let [name, port, id, ..] = value.as_sequence().ok_or(INVALID)? else {
        return Err("Redis Cluster requires node IDs in CLUSTER SLOTS (Redis 4 or later)".into());
    };
    let host = match name {
        Value::Nil => fallback,
        value => match text(value)? {
            "" => fallback,
            "?" => return Err("Redis Cluster primary has no advertised address".into()),
            name => name,
        },
    };
    let id = text(id)?;
    if id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(INVALID.into());
    }
    if host.parse::<IpAddr>().is_ok_and(|ip| {
        let ip = ip.to_canonical();
        ip.is_unspecified() || ip.is_multicast()
    }) {
        return Err("Invalid Redis Cluster primary address".into());
    }
    let endpoint = Endpoint::new(host, number(port)?)
        .map_err(|_| "Invalid Redis Cluster primary address or port")?;
    Ok(Primary {
        endpoint,
        id: id.to_ascii_lowercase(),
    })
}

impl Routes {
    pub(crate) fn parse(reply: &Value, fallback: &str) -> Result<Self, String> {
        let ranges = reply.as_sequence().ok_or(INVALID)?;
        if ranges.is_empty() || ranges.len() > SLOTS {
            return Err(INVALID.into());
        }
        let mut ordered = Vec::with_capacity(ranges.len());
        for range in ranges {
            let [first, last, node, ..] = range.as_sequence().ok_or(INVALID)? else {
                return Err(INVALID.into());
            };
            ordered.push((
                usize::from(number(first)?),
                usize::from(number(last)?),
                node,
            ));
        }
        ordered.sort_unstable_by_key(|(first, _, _)| *first);
        let mut primaries: Vec<Primary> = Vec::new();
        let mut owners = Vec::with_capacity(SLOTS);
        for (first, last, node) in ordered {
            if first != owners.len() || first > last || last >= SLOTS {
                return Err("Redis Cluster reported overlapping, missing or invalid slots".into());
            }
            let node = primary(node, fallback)?;
            let index = if let Some(i) = primaries
                .iter()
                .position(|p| p.id == node.id || p.endpoint == node.endpoint)
            {
                if primaries[i] != node {
                    return Err("Redis Cluster reported conflicting primary identities".into());
                }
                i
            } else {
                if primaries.len() == MAX_PRIMARIES {
                    return Err(format!(
                        "Redis Cluster supports up to {MAX_PRIMARIES} primaries per session"
                    ));
                }
                primaries.push(node);
                primaries.len() - 1
            };
            owners.resize(last + 1, index as u8);
        }
        if owners.len() != SLOTS {
            return Err("Redis Cluster slot coverage is incomplete".into());
        }
        Ok(Self {
            primaries,
            owners: owners.into_boxed_slice(),
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.primaries.len()
    }

    pub(crate) fn owner(&self, slot: u16) -> usize {
        usize::from(self.owners[usize::from(slot)])
    }

    /// The same primary may announce equivalent addresses to different
    /// clients. Its node ID and ownership, rather than address text, matter.
    pub(crate) fn matches(&self, reply: &Value) -> bool {
        let Ok(snapshot) = Self::parse(reply, &self.primaries[0].endpoint.host) else {
            return false;
        };
        self.same_ownership(&snapshot)
    }

    pub(crate) fn same_ownership(&self, snapshot: &Self) -> bool {
        self.count() == snapshot.count()
            && self
                .owners
                .iter()
                .zip(snapshot.owners.iter())
                .all(|(&a, &b)| {
                    self.primaries[usize::from(a)].id == snapshot.primaries[usize::from(b)].id
                })
    }
}

pub(super) fn seeds(stored: &RedisStoredConnection) -> Result<Vec<Endpoint>, String> {
    if super::socket_path(stored)?.is_some() {
        return Err("Redis Cluster requires TCP endpoints".into());
    }
    if stored.options.redis_sentinel.is_some()
        || stored.options.redis_sentinel_user.is_some()
        || !stored.sentinel_password.is_empty()
    {
        return Err("Choose either Redis Cluster or Sentinel".into());
    }
    if stored.ssh_tunnel.enabled || stored.options.tunnel_server_name.is_some() {
        return Err("Redis Cluster needs direct access to every primary".into());
    }
    if stored.db_number != 0 {
        return Err("Redis Cluster only supports database 0".into());
    }
    let mut seeds = Vec::new();
    let port = super::connection::effective_port(stored);
    for host in stored.host.split(',') {
        if seeds.len() == MAX_SEEDS {
            return Err(format!("Use at most {MAX_SEEDS} Redis Cluster seeds"));
        }
        seeds.push(Endpoint::parse(host, port).map_err(|_| "Invalid Redis Cluster seed. Use host[:port], with brackets around IPv6 addresses with ports")?);
    }
    Ok(seeds)
}

fn seed_record(stored: &RedisStoredConnection, endpoint: &Endpoint) -> RedisStoredConnection {
    let mut node = stored.clone();
    node.options.redis_cluster = false;
    node.options.redis_peers = None;
    node.host.clone_from(&endpoint.host);
    node.port = endpoint.port;
    node
}

async fn discover(stored: &RedisStoredConnection) -> Result<Routes, String> {
    let mut error = "Redis Cluster seed discovery timed out".to_string();
    let candidates = seeds(stored)?;
    let limit = super::connection::open_timeout(stored)
        .map(|limit| limit / (candidates.len() as u32))
        .unwrap_or(Duration::from_secs(2));
    for seed in candidates {
        let record = seed_record(stored, &seed);
        let result = tokio::time::timeout(limit, async {
            let [(mut conn, _driver)] = connect::<1>(&record, false).await?;
            let slots = redis::cmd("CLUSTER")
                .arg("SLOTS")
                .query_async::<Value>(&mut conn)
                .await
                .map_err(|_| "Redis Cluster discovery requires CLUSTER SLOTS access")?;
            Routes::parse(&slots, &record.host)
        })
        .await;
        match result {
            Ok(Ok(routes)) => return Ok(routes),
            Ok(Err(reason)) => error = reason,
            Err(_) => continue,
        }
    }
    Err(error)
}

async fn verified_sockets<const N: usize>(
    stored: RedisStoredConnection,
    id: String,
) -> Result<[Socket; N], String> {
    let mut sockets = connect::<N>(&stored, false).await?;
    for (conn, _) in &mut sockets {
        let (identity, role): (String, Value) = redis::pipe()
            .cmd("CLUSTER")
            .arg("MYID")
            .cmd("ROLE")
            .query_async(conn)
            .await
            .map_err(|_| "Redis Cluster verification requires CLUSTER MYID and ROLE access")?;
        if !identity.eq_ignore_ascii_case(&id) || !super::is_primary(&role) {
            return Err(CHANGED.into());
        }
        super::name_socket(&stored, conn).await?;
    }
    Ok(sockets)
}

pub(crate) async fn open<const N: usize>(
    stored: &RedisStoredConnection,
) -> Result<(Routes, Vec<[Socket; N]>), String> {
    let peers = Peers::parse(stored)?;
    let routes = discover(stored).await?;
    let mut connections = Vec::with_capacity(routes.count());
    for nodes in routes.primaries.chunks(MAX_CONNECTING) {
        let mut tasks = Vec::with_capacity(nodes.len());
        for node in nodes {
            tasks.push(verified_sockets::<N>(
                peers.data_node(stored, &node.endpoint)?,
                node.id.clone(),
            ));
        }
        connections.extend(futures_util::future::try_join_all(tasks).await?);
    }
    Ok((routes, connections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use routing::{slot, target, Target, CROSS_SLOT};

    fn range(start: i64, end: i64, name: &str, id: &str) -> Value {
        Value::Array(vec![
            Value::Int(start),
            Value::Int(end),
            Value::Array(vec![
                Value::BulkString(name.as_bytes().to_vec()),
                Value::Int(6379),
                Value::BulkString(id.repeat(40).into_bytes()),
            ]),
        ])
    }

    #[test]
    fn slot_map_requires_complete_nonoverlapping_coverage_and_consistent_identities() {
        let parse = |ranges| Routes::parse(&Value::Array(ranges), "seed");
        let first = range(0, 8191, "one", "a");
        for second in [
            range(8191, 16383, "two", "b"),
            range(8193, 16383, "two", "b"),
            range(8192, 16382, "two", "b"),
            range(8192, 16384, "two", "b"),
            range(8192, 16383, "one", "b"),
            range(8192, 16383, "two", "a"),
            range(8192, 16383, "?", "b"),
        ] {
            assert!(parse(vec![first.clone(), second]).is_err());
        }
        let routes = parse(vec![range(8192, 16383, "two", "b"), first.clone()]).unwrap();
        assert_eq!((routes.owner(8191), routes.owner(8192)), (0, 1));
        assert!(!routes.matches(&Value::Array(vec![first, range(8192, 16383, "three", "c")])));
    }

    #[test]
    fn cluster_dials_mapped_nodes_but_redirects_still_match_advertisements_only() {
        let stored: RedisStoredConnection = serde_json::from_value(serde_json::json!({
            "id": "test", "name": "cluster", "role": "", "host": "seed.example", "port": 16379,
            "user": "", "password": "", "dbNumber": 0, "useTls": true, "verifyTlsCert": true,
            "options": {
                "redisCluster": true,
                "serverName": "common.example",
                "redisPeers": "one:6379=127.0.0.1:16379,two:6379=127.0.0.1:16380@two.example"
            }
        }))
        .unwrap();
        let seed = seed_record(&stored, &seeds(&stored).unwrap()[0]);
        assert_eq!(seed.host, "seed.example");
        assert!(seed.options.redis_peers.is_none());
        let peers = Peers::parse(&stored).unwrap();
        let mut routes = Routes::parse(
            &Value::Array(vec![
                range(0, 8191, "one", "a"),
                range(8192, 16383, "two", "b"),
            ]),
            "seed",
        )
        .unwrap();
        for (i, port, name) in [(0, 16379, "common.example"), (1, 16380, "two.example")] {
            let node = peers
                .data_node(&stored, &routes.primaries[i].endpoint)
                .unwrap();
            assert_eq!(node.host, "127.0.0.1");
            assert_eq!(node.port, port);
            assert_eq!(node.options.server_name.as_deref(), Some(name));
            assert!(crate::redis::client::info(&node).is_ok());
        }
        let ask = |address: &str| {
            let err =
                redis::RedisError::from((redis::ErrorKind::Ask, "ASK", format!("517 {address}")));
            Redirect::parse(&err, 517).unwrap()
        };
        assert_eq!(ask("two:6379").target(&routes), Some(1));
        assert_eq!(ask("127.0.0.1:16380").target(&routes), None);
        let update = routes
            .snapshot(
                0,
                &Value::Array(vec![
                    range(0, 499, "one", "a"),
                    range(500, 16383, "two", "b"),
                ]),
            )
            .unwrap();
        assert!(routes.remap(&update));
        let moved =
            redis::RedisError::from((redis::ErrorKind::Moved, "MOVED", "517 two:6379".to_owned()));
        assert_eq!(
            Redirect::parse(&moved, 517).unwrap().target(&routes),
            Some(1)
        );
    }

    #[test]
    fn hash_tags_and_multikey_commands_are_binary_safe_and_never_split() {
        assert_eq!(slot(b"123456789"), 0x31c3);
        assert_eq!(slot(b"foo"), 12182);
        assert_eq!(slot(b"bar"), 5061);
        assert_eq!(slot(b"abc{foo}\xff"), slot(b"foo"));
        assert_ne!(slot(b"{}{foo}"), slot(b"foo"));
        let route = |line: &str| {
            let args: Vec<_> = line
                .split_whitespace()
                .map(|s| s.as_bytes().to_vec())
                .collect();
            target(line.split_whitespace().next().unwrap(), &args)
        };
        assert_eq!(route("MSET a{foo} bar b{foo} val"), Ok(Target::Slot(12182)));
        assert_eq!(route("EVAL script 1 foo bar"), Ok(Target::Slot(12182)));
        for command in [
            "DEL foo bar",
            "WATCH foo bar",
            "MSET foo v bar v",
            "ZUNIONSTORE foo 1 bar",
            "EVAL script 2 foo bar",
        ] {
            assert_eq!(route(command), Err(CROSS_SLOT), "{command}");
        }
        assert!(route("FLUSHALL").is_err());
        assert!(route("SELECT 1").is_err());
    }
}
