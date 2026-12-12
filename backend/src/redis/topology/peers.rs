//! NAT affects dialing only. Routes and redirects continue to use server
//! advertisements; a mapping never turns a redirect into a trusted node.
use super::{Endpoint, RedisStoredConnection};
use std::net::IpAddr;

const SYNTAX: &str = "Use advertised:port=reachable:port with optional @TLSname. Bracket IPv6 addresses and separate Redis peers with commas";
const UNMAPPED: &str = "A discovered Redis primary is missing from the peer mappings. Include all current and failover primaries";

struct Mapping {
    advertised: Endpoint,
    reachable: Endpoint,
    tls_name: Option<String>,
}

#[derive(Default)]
pub(super) struct Peers(Vec<Mapping>);

fn endpoint(value: &str) -> Result<Endpoint, String> {
    let value = value.trim();
    let (host, port) = value.rsplit_once(':').ok_or(SYNTAX)?;
    if !port.bytes().all(|b| b.is_ascii_digit())
        || host.contains(':') && !(host.starts_with('[') && host.ends_with(']'))
        || value.contains('%')
    {
        return Err(SYNTAX.into());
    }
    let address = Endpoint::parse(value, 0).map_err(|_| SYNTAX)?;
    if address.host.parse::<IpAddr>().is_ok_and(|ip| {
        let ip = ip.to_canonical();
        ip.is_unspecified()
            || ip.is_multicast()
            || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
    }) {
        return Err(SYNTAX.into());
    }
    Ok(address)
}

fn equivalent(a: &Endpoint, b: &Endpoint) -> bool {
    a.port == b.port
        && match (a.host.parse::<IpAddr>(), b.host.parse::<IpAddr>()) {
            (Ok(a), Ok(b)) => a.to_canonical() == b.to_canonical(),
            _ => a.host.eq_ignore_ascii_case(&b.host),
        }
}

impl Peers {
    pub(super) fn parse(stored: &RedisStoredConnection) -> Result<Self, String> {
        let Some(raw) = &stored.options.redis_peers else {
            return Ok(Self::default());
        };
        if !stored.options.redis_cluster && stored.options.redis_sentinel.is_none() {
            return Err("Redis peer mappings require Cluster or Sentinel".into());
        }
        if raw.len() > 8192 || raw.chars().any(char::is_control) {
            return Err("Redis peer mappings must fit 8192 bytes on one line".into());
        }
        let mut peers = Vec::new();
        for entry in raw.split(',') {
            if peers.len() >= 64 {
                return Err("Use at most 64 Redis peer mappings".into());
            }
            let (source, destination) = entry.split_once('=').ok_or(SYNTAX)?;
            let advertised = endpoint(source)?;
            let (address, tls_name) = match destination.split_once('@') {
                None => (destination, None),
                Some((address, name)) => {
                    if !stored.use_tls || !stored.verify_tls_cert {
                        return Err("Redis peer TLS names require verified TLS".into());
                    }
                    let name = name.trim();
                    rustls::pki_types::ServerName::try_from(name).map_err(|_| SYNTAX)?;
                    (address, Some(name.to_owned()))
                }
            };
            let reachable = endpoint(address)?;
            if peers.iter().any(|m: &Mapping| {
                equivalent(&m.advertised, &advertised) || equivalent(&m.reachable, &reachable)
            }) {
                return Err(
                    "Each advertised and reachable Redis address must appear only once".into(),
                );
            }
            peers.push(Mapping {
                advertised,
                reachable,
                tls_name,
            });
        }
        Ok(Self(peers))
    }

    /// A configured list is exhaustive. Unmapped advertisements never
    /// fall back to direct connections, including on Sentinel failover.
    pub(super) fn data_node(
        &self,
        stored: &RedisStoredConnection,
        advertised: &Endpoint,
    ) -> Result<RedisStoredConnection, String> {
        let (target, name) = if self.0.is_empty() {
            (advertised, None)
        } else {
            let mapping = self
                .0
                .iter()
                .find(|m| equivalent(&m.advertised, advertised))
                .ok_or(UNMAPPED)?;
            (&mapping.reachable, mapping.tls_name.as_ref())
        };
        let mut node = stored.clone();
        node.options.redis_cluster = false;
        node.options.redis_peers = None;
        node.options.redis_sentinel = None;
        node.options.redis_sentinel_user = None;
        node.sentinel_password.clear();
        node.host.clone_from(&target.host);
        node.port = target.port;
        if stored.use_tls && stored.verify_tls_cert {
            node.options.server_name = Some(
                name.or(stored.options.server_name.as_ref())
                    .unwrap_or(&advertised.host)
                    .clone(),
            );
        }
        Ok(node)
    }
}
