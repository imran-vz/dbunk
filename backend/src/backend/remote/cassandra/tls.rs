//! Resolve contact points once and send the selected name as SNI. Discovered
//! peers can pin a translated address to a DNS identity or share a cluster name.
use super::{topology::Routing, Endpoint};
use crate::dispatch::transport::tls_versions;
use crate::postgres::tls::{native, ResolvedTls};
use crate::PgTlsMode;
use futures_util::future::join_all;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use scylla::client::session::TlsContext;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::lookup_host;

type Name = ServerName<'static>;

fn server_name(host: &str) -> Result<Name, String> {
    ServerName::try_from(host.to_owned()).map_err(|_| "Invalid Cassandra server name".into())
}

/// A bare IPv6 literal always uses the default port. Explicit ports require
/// brackets on IPv6, e.g. `[::1]:9142`.
pub(super) fn contact_points(hosts: &str, port: u16) -> Result<Vec<(Name, u16)>, String> {
    let mut points = Vec::new();
    for host in hosts.split(',').map(str::trim) {
        if points.len() >= 32 {
            return Err("Use at most 32 Cassandra contact points".into());
        }
        let point = if let Ok(addr) = host.parse::<SocketAddr>() {
            (Name::from(addr.ip()), addr.port())
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            (Name::from(ip), port)
        } else if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            (
                Name::from(
                    ip.parse::<Ipv6Addr>()
                        .map_err(|_| "Invalid Cassandra IPv6 address")?,
                ),
                port,
            )
        } else if let Some((dns, explicit)) = host.rsplit_once(':') {
            (
                server_name(dns)?,
                explicit
                    .parse::<u16>()
                    .map_err(|_| "Invalid Cassandra port")?,
            )
        } else {
            (server_name(host)?, port)
        };
        if point.1 == 0 {
            return Err("Cassandra port must be between 1 and 65535".into());
        }
        points.push(point);
    }
    Ok(points)
}

pub(super) fn validate(endpoint: &Endpoint) -> Result<(), String> {
    if let Some(name) = &endpoint.server_name {
        server_name(name)?;
    }
    if endpoint.client_cert.is_some() != endpoint.client_key.is_some() {
        return Err("Cassandra requires both a client certificate and private key".into());
    }
    if !(endpoint.tls && endpoint.verify)
        && (endpoint.server_name.is_some()
            || endpoint.ca_path.is_some()
            || endpoint.client_cert.is_some())
    {
        return Err("Cassandra certificates and server name require verified TLS".into());
    }
    Ok(())
}

pub(super) async fn resolve(
    endpoint: &Endpoint,
    routing: &Routing,
) -> Result<(Vec<SocketAddr>, Option<TlsContext>), String> {
    let points = contact_points(&endpoint.host, endpoint.port)?;
    let mut addresses = HashSet::new();
    let mut names = PeerNames {
        configured: endpoint
            .server_name
            .as_deref()
            .map(server_name)
            .transpose()?,
        seeds: HashMap::new(),
        destinations: routing.destinations(),
    };
    let resolutions = join_all(points.into_iter().map(|(name, port)| async move {
        let addresses = lookup_host((name.to_str().as_ref(), port))
            .await
            .map(|iter| iter.collect::<Vec<_>>())
            .unwrap_or_default();
        (name, addresses)
    }))
    .await;
    // A failed DNS lookup must not prevent another seed from bootstrapping.
    for (name, resolved) in resolutions {
        for address in resolved {
            if endpoint.tls {
                names.register(address, &name)?;
            }
            addresses.insert(address);
        }
    }
    if addresses.is_empty() {
        return Err("Could not resolve any Cassandra contact points".into());
    }
    let config = if endpoint.tls {
        let tls = ResolvedTls {
            mode: if endpoint.verify {
                PgTlsMode::VerifyFull
            } else {
                PgTlsMode::Require
            },
            server_name: endpoint.host.clone(),
            root_cert_path: endpoint.ca_path.as_deref().map(Into::into),
            client_cert_path: endpoint.client_cert.as_deref().map(Into::into),
            client_key_path: endpoint.client_key.as_deref().map(Into::into),
        };
        let versions = tls_versions(endpoint.tls_min_version, endpoint.tls_max_version)?;
        let config = tokio::task::spawn_blocking(move || client_config(tls, versions))
            .await
            .map_err(|_| "Could not prepare Cassandra TLS")??;
        Some(TlsContext::Rustls023Routed(
            config,
            Arc::new(move |address, _| Ok((address, names.expected(address)?))),
        ))
    } else {
        None
    };
    Ok((addresses.into_iter().collect(), config))
}

#[derive(Debug, Default)]
struct PeerNames {
    configured: Option<Name>,
    seeds: HashMap<SocketAddr, Name>,
    // None means unrestricted discovery. A restricted target may omit
    // its name only if a shared identity or an IP SAN can verify it.
    destinations: Option<HashMap<SocketAddr, Option<Name>>>,
}

impl PeerNames {
    fn explicit(&self, address: SocketAddr) -> Option<&Name> {
        self.destinations
            .as_ref()
            .and_then(|names| names.get(&address))
            .and_then(Option::as_ref)
            .or(self.configured.as_ref())
    }

    fn register(&mut self, address: SocketAddr, name: &Name) -> Result<(), String> {
        // Apply the same explicit identity when this socket is the initial
        // control connection and when it is later opened for a discovered peer.
        let expected = self.explicit(address).unwrap_or(name).clone();
        if self
            .seeds
            .get(&address)
            .is_some_and(|cached| cached != &expected)
        {
            return Err(
                "Cassandra contact points share a socket. Set a shared or per-peer TLS name".into(),
            );
        }
        self.seeds.insert(address, expected);
        Ok(())
    }

    fn expected(&self, address: SocketAddr) -> std::io::Result<Name> {
        if let Some(seed) = self.seeds.get(&address) {
            return Ok(seed.clone());
        }
        if self
            .destinations
            .as_ref()
            .is_some_and(|names| !names.contains_key(&address))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Unmapped Cassandra TLS destination",
            ));
        }
        if let Some(name) = self.explicit(address) {
            return Ok(name.clone());
        }
        // Unrestricted Scylla discovery may choose a shard-aware port for
        // a known contact. Inherit its DNS name only when unambiguous.
        if self.destinations.is_none() {
            let mut known = self
                .seeds
                .iter()
                .filter(|(seed, _)| seed.ip() == address.ip())
                .map(|(_, name)| name);
            if let Some(name) = known.next() {
                if known.all(|next| next == name) {
                    return Ok(name.clone());
                }
            }
        }
        Ok(Name::from(address.ip()))
    }
}

fn client_config(
    tls: ResolvedTls,
    versions: &'static [&'static rustls::SupportedProtocolVersion],
) -> Result<Arc<ClientConfig>, String> {
    if tls.mode.verifies_chain() {
        return native::client_config_with_versions(&tls, versions)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Cassandra TLS is unavailable".into());
    }
    let provider = Arc::new(ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|_| "Cassandra TLS is unavailable")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier(None)))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Astra uses the node UUID for SNI routing but authenticates the hostname
/// from config.json. Only the bundle CA may authorize that hostname.
pub(super) fn pin_proxy_name(
    config: &mut ClientConfig,
    roots: Arc<RootCertStore>,
    name: Name,
) -> Result<(), String> {
    let verifier =
        WebPkiServerVerifier::builder_with_provider(roots, config.crypto_provider().clone())
            .build()
            .map_err(|_| "Invalid Astra trust store")?;
    config.resumption = rustls::client::Resumption::disabled();
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(Verifier(Some((name, verifier)))));
    Ok(())
}

#[derive(Debug)]
struct Verifier(Option<(Name, Arc<WebPkiServerVerifier>)>);

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _peer: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        match &self.0 {
            Some((name, verifier)) => {
                verifier.verify_server_cert(end_entity, intermediates, name, ocsp, now)
            }
            // Explicit trust-server-certificate mode still requires TLS and
            // proof of key ownership in both handshake signature callbacks.
            None => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(peers: &str) -> crate::StoredConnection {
        crate::StoredConnection::Cassandra(crate::RemoteStoredConnection {
            id: "cql".into(),
            name: "example".into(),
            host: "127.0.0.1".into(),
            port: 19042,
            database: "test".into(),
            user: "reader".into(),
            role: String::new(),
            password: String::new(),
            sql_keystore_password: String::new(),
            use_tls: true,
            verify_tls_cert: true,
            environment: Default::default(),
            safe_mode: Default::default(),
            read_only: true,
            organization: Default::default(),
            last_activity_at: None,
            ssh_tunnel: Default::default(),
            options: crate::AdapterOptions {
                cassandra_peers: Some(peers.into()),
                ca_path: Some(
                    crate::postgres::tls::testdata("db-example.pem")
                        .display()
                        .to_string(),
                ),
                ..Default::default()
            },
        })
    }

    #[tokio::test]
    async fn control_and_data_sockets_verify_exact_forwarded_name_and_port() {
        use crate::postgres::tls::testdata;
        use rustls::pki_types::{pem::PemObject, PrivateKeyDer};
        use tokio_rustls::{TlsAcceptor, TlsConnector};
        let stored=connection("10.0.0.1=127.0.0.1:19042@db.example,10.0.0.2=127.0.0.1:29042@wrong.example,10.0.0.3=127.0.0.1:39042");
        let mut endpoint = Endpoint::from_connection(&stored).unwrap();
        endpoint.server_name = Some("cluster.example".into());
        endpoint.tls_min_version = Some(crate::TlsVersion::V13);
        let routing = Routing::from_endpoint(&endpoint).unwrap();
        let (seeds, context) = resolve(&endpoint, &routing).await.unwrap();
        let Some(TlsContext::Rustls023Routed(config, route)) = context else {
            panic!("expected routed TLS")
        };
        let seed = seeds[0];
        let id = Some(uuid::Uuid::new_v4());
        assert_eq!(route(seed, None).unwrap(), route(seed, id).unwrap());
        assert_eq!(
            route("127.0.0.1:39042".parse().unwrap(), id)
                .unwrap()
                .1
                .to_str(),
            "cluster.example"
        );
        assert!(route("127.0.0.1:49042".parse().unwrap(), id).is_err());

        let server = |versions: &[&'static rustls::SupportedProtocolVersion]| {
            rustls::ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
                .with_protocol_versions(versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_file(testdata("db-example.pem")).unwrap()],
                    PrivateKeyDer::from_pem_file(testdata("client-key.pem")).unwrap(),
                )
                .unwrap()
        };
        let acceptor = TlsAcceptor::from(Arc::new(server(rustls::DEFAULT_VERSIONS)));
        let connector = TlsConnector::from(config);
        for addr in [seed, "127.0.0.1:29042".parse().unwrap()] {
            let (target, name) = route(addr, id).unwrap();
            assert_eq!(target, addr);
            let (client, server) = tokio::io::duplex(65536);
            let (connected, accepted) =
                tokio::join!(connector.connect(name, client), acceptor.accept(server));
            if addr == seed {
                connected.unwrap();
                assert_eq!(
                    accepted.unwrap().get_ref().1.server_name(),
                    Some("db.example")
                );
            } else {
                assert!(connected.is_err());
            }
        }
        let old_peer = TlsAcceptor::from(Arc::new(server(&[&rustls::version::TLS12])));
        let (_, name) = route(seed, id).unwrap();
        let (client, peer) = tokio::io::duplex(65536);
        let (connected, accepted) =
            tokio::join!(connector.connect(name, client), old_peer.accept(peer));
        assert!(connected.is_err() && accepted.is_err());
    }

    #[test]
    fn changing_a_peer_identity_or_port_invalidates_saved_credentials() {
        let original = connection("10.0.0.1=127.0.0.1:19042@db.example");
        assert!(crate::credentials::destination_matches(
            &original, &original
        ));
        for mapping in [
            "10.0.0.1=127.0.0.1:19042@other.example",
            "10.0.0.1=127.0.0.1:19043@db.example",
            "10.0.0.2=127.0.0.1:19042@db.example",
        ] {
            assert!(!crate::credentials::destination_matches(
                &original,
                &connection(mapping)
            ));
        }
    }

    #[test]
    fn contact_points_handle_ipv6_and_reject_ambiguous_inputs() {
        let points = contact_points("db.local, 10.0.0.3:9142, [::1]:9143, ::2", 9042).unwrap();
        assert_eq!(points[0], (server_name("db.local").unwrap(), 9042));
        assert_eq!(points[1], (server_name("10.0.0.3").unwrap(), 9142));
        assert_eq!(points[2], (server_name("::1").unwrap(), 9143));
        assert_eq!(points[3], (server_name("::2").unwrap(), 9042));
        for invalid in [
            "bad:0",
            "bad:65536",
            "db,,db2",
            "user:pass@db",
            "db/path",
            "[]",
        ] {
            assert!(contact_points(invalid, 9042).is_err(), "{invalid}");
        }
    }

    #[test]
    fn seeds_verify_dns_and_discovered_peers_verify_their_own_ip() {
        let mut names = PeerNames::default();
        let seed = server_name("db.example").unwrap();
        let address = "192.0.2.1:9042".parse::<SocketAddr>().unwrap();
        let peer = "192.0.2.2:9042".parse::<SocketAddr>().unwrap();
        names.register(address, &seed).unwrap();
        assert_eq!(names.expected(address).unwrap(), seed);
        assert_eq!(names.expected(peer).unwrap(), Name::from(peer.ip()));
        assert!(names
            .register(address, &server_name("wrong.example").unwrap())
            .is_err());
        names.configured = Some(seed.clone());
        assert_eq!(names.expected(peer).unwrap(), seed);
    }
}
