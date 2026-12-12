//! Scylla discovers IPs through system.local and system.peers. Both use
//! the current control connection's port, even when NAT changes that port.
use super::Endpoint;
use rustls::pki_types::ServerName;
use scylla::client::session_builder::SessionBuilder;
use scylla::cluster::metadata::Peer;
use scylla::policies::host_filter::{AllowListHostFilter, DcHostFilter, HostFilter};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

type PeerMap = HashMap<IpAddr, Mapping>;

pub(super) struct Mapping {
    address: SocketAddr,
    identity: Option<ServerName<'static>>,
}

#[derive(Clone, Copy)]
enum Identity {
    Unverified,
    VerifyPeer,
    Shared,
}

// SessionBuilder accepts one host filter. A datacenter constraint must not
// replace the address allowlist when both are selected.
struct PermittedPeers {
    routes: AllowListHostFilter,
    dc: DcHostFilter,
}

impl HostFilter for PermittedPeers {
    fn accept(&self, peer: &Peer) -> bool {
        self.routes.accept(peer) && self.dc.accept(peer)
    }
}

pub(super) enum Routing {
    Discover,
    // An empty map means only the configured contact points may be used.
    Restricted(PeerMap),
}

impl Routing {
    pub(super) fn from_endpoint(endpoint: &Endpoint) -> Result<Self, String> {
        if endpoint.cassandra_rack.is_some() && endpoint.local_dc.is_none() {
            return Err("A preferred Cassandra rack requires a local datacenter".into());
        }
        if endpoint
            .cassandra_page_size
            .is_some_and(|n| !(1..=5000).contains(&n))
        {
            return Err("Cassandra page size must be between 1 and 5000".into());
        }
        if endpoint
            .cassandra_keepalive_secs
            .is_some_and(|n| !(1..=86400).contains(&n))
        {
            return Err("Cassandra TCP keepalive must be between 1 and 86400 seconds".into());
        }
        match (endpoint.cassandra_seeds_only, &endpoint.cassandra_peers) {
            (false, None) => Ok(Self::Discover),
            (true, None) => Ok(Self::Restricted(HashMap::new())),
            (true, Some(_)) => {
                Err("Use either Cassandra contact points only or peer mappings".into())
            }
            (false, Some(raw)) => {
                let identity = if !endpoint.tls || !endpoint.verify {
                    Identity::Unverified
                } else if endpoint.server_name.is_some() {
                    Identity::Shared
                } else {
                    Identity::VerifyPeer
                };
                parse_peers(raw, identity).map(Self::Restricted)
            }
        }
    }

    // The driver chooses TLS after translating the address. The port is
    // part of this key: several nodes may share the same forwarding host.
    pub(super) fn destinations(&self) -> Option<HashMap<SocketAddr, Option<ServerName<'static>>>> {
        match self {
            Self::Discover => None,
            Self::Restricted(peers) => Some(
                peers
                    .values()
                    .map(|m| (m.address, m.identity.clone()))
                    .collect(),
            ),
        }
    }

    pub(super) fn builder(
        self,
        endpoint: &Endpoint,
        seeds: &[SocketAddr],
    ) -> Result<SessionBuilder, String> {
        let mut builder = SessionBuilder::new().known_nodes_addr(seeds);
        if let Some(dc) = &endpoint.local_dc {
            builder = match &endpoint.cassandra_rack {
                Some(rack) => builder.prefer_datacenter_and_rack(dc.clone(), rack.clone()),
                None => builder.prefer_datacenter(dc.clone()),
            };
        }
        if let Some(interval) = endpoint.cassandra_keepalive_secs {
            builder = builder.tcp_keepalive_interval(Duration::from_secs(interval.into()));
        }
        // DC is learned after first contact. Astra installs the DC filter
        // from authenticated discovery metadata separately.
        let local = endpoint
            .local_dc
            .as_ref()
            .filter(|_| endpoint.cassandra_settings.local_only())
            .map(|dc| DcHostFilter::new(dc.clone()));
        if let Self::Restricted(peers) = self {
            let routes = routes(seeds, &peers);
            let filter = AllowListHostFilter::new(routes.keys().copied())
                .map_err(|_| "Invalid Cassandra peer allowlist")?;
            // Filter the query plan and fail closed in the translator as well.
            // A server-advertised Scylla shard port must not bypass these routes.
            let filter: Arc<dyn HostFilter> = match local {
                Some(dc) => Arc::new(PermittedPeers { routes: filter, dc }),
                None => Arc::new(filter),
            };
            builder = builder
                .host_filter(filter)
                .address_translator(Arc::new(routes))
                .disallow_shard_aware_port(true);
        } else if let Some(dc) = local {
            builder = builder.host_filter(Arc::new(dc));
        }
        Ok(builder)
    }
}

fn routes(seeds: &[SocketAddr], peers: &PeerMap) -> HashMap<SocketAddr, SocketAddr> {
    let mut routes: HashMap<_, _> = seeds.iter().map(|&seed| (seed, seed)).collect();
    let ports: HashSet<_> = seeds.iter().map(SocketAddr::port).collect();
    for (&ip, target) in peers {
        for &port in &ports {
            routes.insert(SocketAddr::new(ip, port), target.address);
        }
    }
    routes
}

fn parse_peers(raw: &str, policy: Identity) -> Result<PeerMap, String> {
    const SYNTAX: &str =
        "Use Cassandra mappings like 10.0.0.2=127.0.0.1:19042 with optional @node.example";
    if raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err("Use one line of at most 4096 bytes for Cassandra peer mappings".into());
    }
    let mut peers = PeerMap::new();
    let mut destinations = HashSet::new();
    for rule in raw.split(',') {
        if peers.len() >= 64 {
            return Err("Use at most 64 Cassandra peer mappings".into());
        }
        let (ip, target) = rule.split_once('=').ok_or(SYNTAX)?;
        let ip = ip.trim();
        let ip = match ip.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            Some(v6) => IpAddr::V6(v6.parse().map_err(|_| SYNTAX)?),
            None => ip.parse().map_err(|_| SYNTAX)?,
        };
        let (target, identity) = match target.trim().split_once('@') {
            Some(_) if matches!(policy, Identity::Unverified) => {
                return Err("Cassandra peer names require verified TLS".into())
            }
            Some((target, dns)) => {
                let invalid = "Use a DNS name after @ in Cassandra peer mappings";
                let name = ServerName::try_from(dns.to_owned()).map_err(|_| invalid)?;
                if !matches!(name, ServerName::DnsName(_))
                    || dns.contains('_')
                    || dns.ends_with('.')
                {
                    return Err(invalid.into());
                }
                (target, Some(name))
            }
            None => (target, None),
        };
        let target: SocketAddr = target.trim().parse().map_err(|_| SYNTAX)?;
        if !unicast(ip) || !unicast(target.ip()) || target.port() == 0 || rule.contains('%') {
            return Err(
                "Use unicast Cassandra peer IPs and a destination port from 1 to 65535".into(),
            );
        }
        if matches!(policy, Identity::VerifyPeer) && identity.is_none() && ip != target.ip() {
            return Err(
                "Add @node.example to each translated Cassandra IP or set a shared TLS server name"
                    .into(),
            );
        }
        if peers
            .insert(
                ip,
                Mapping {
                    address: target,
                    identity,
                },
            )
            .is_some()
            || !destinations.insert(target)
        {
            return Err("Each Cassandra peer IP and destination must be unique".into());
        }
    }
    Ok(peers)
}

fn unicast(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_broadcast(),
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none(),
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn socket(value: &str) -> SocketAddr {
        value.parse().unwrap()
    }

    #[test]
    fn failover_to_another_seed_port_preserves_the_private_node_mapping() {
        let seeds = [socket("127.0.0.1:19042"), socket("127.0.0.1:29042")];
        let peers = parse_peers(
            "10.1.0.1=127.0.0.1:19042, 10.1.0.2 = 127.0.0.1:29042",
            Identity::Unverified,
        )
        .unwrap();
        let map = routes(&seeds, &peers);
        assert_eq!(map[&socket("10.1.0.1:29042")], seeds[0]);
        assert_eq!(map[&socket("10.1.0.2:19042")], seeds[1]);
        assert!(!map.contains_key(&socket("10.1.0.3:19042")));
        let seeds_only = routes(&seeds, &PeerMap::new());
        assert_eq!(seeds_only.len(), 2);
        assert_eq!(seeds_only[&seeds[0]], seeds[0]);
        assert!(!seeds_only.contains_key(&socket("10.1.0.1:19042")));
    }

    #[test]
    fn verified_translation_requires_an_explicit_identity_if_the_ip_changes() {
        assert!(parse_peers("10.1.0.2=127.0.0.1:19042", Identity::VerifyPeer).is_err());
        assert!(parse_peers("[2001:db8::2]=[2001:db8::2]:19042", Identity::VerifyPeer).is_ok());
    }

    #[test]
    fn named_translation_requires_verification_and_covers_every_changed_ip() {
        let mixed = "10.0.0.1=127.0.0.1:19042@a.example,10.0.0.2=127.0.0.1:29042";
        assert!(parse_peers(mixed, Identity::Unverified).is_err());
        assert!(parse_peers(mixed, Identity::VerifyPeer).is_err());
        assert!(parse_peers(mixed, Identity::Shared).is_ok());
        let v6 = "[2001:db8::1]=[::1]:19042@b.example";
        assert!(parse_peers(v6, Identity::VerifyPeer).is_ok());
        for dns in [
            "",
            "192.0.2.3",
            "[::1]",
            "a..b",
            "*.example",
            "invalid name",
            "db@other",
            "db:888",
            "user/password",
            "a_b.local",
        ] {
            assert!(
                parse_peers(&format!("10.0.0.1=127.0.0.1:9042@{dns}"), Identity::Shared).is_err(),
                "{dns}"
            );
        }
        assert!(parse_peers(
            "10.0.0.1=127.0.0.1:9042@a.example,10.0.0.2=127.0.0.1:9042@b.example",
            Identity::VerifyPeer
        )
        .is_err());
    }

    #[test]
    fn reject_ambiguous_or_invalid_peer_mappings() {
        for input in [
            "",
            "10.1.0.1:9042=127.0.0.1:19042",
            "10.1.0.1=localhost:9042",
            "10.1.0.1=127.0.0.1:0",
            "10.1.0.1=0.0.0.0:9042",
            "10.1.0.1=[::ffff:127.0.0.1]:9042",
            "10.1.0.1=127.0.0.1:19042,10.1.0.1=127.0.0.1:29042",
            "10.1.0.1=127.0.0.1:19042,10.1.0.2=127.0.0.1:19042",
        ] {
            assert!(parse_peers(input, Identity::Unverified).is_err(), "{input}");
        }
    }
}
