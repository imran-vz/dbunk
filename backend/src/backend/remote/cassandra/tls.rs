//! Scylla passes socket IPs to rustls and does not send DNS SNI. Resolve the
//! contact points once, use the same addresses for the pool and verifier, and
//! require an IP SAN for discovered peers unless the user pins a cluster name.
use super::Endpoint;
use crate::postgres::tls::{native, ResolvedTls};
use crate::PgTlsMode;
use futures_util::future::join_all;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};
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
) -> Result<(Vec<SocketAddr>, Option<Arc<ClientConfig>>), String> {
    let points = contact_points(&endpoint.host, endpoint.port)?;
    let mut addresses = HashSet::new();
    let mut names = PeerNames {
        configured: endpoint
            .server_name
            .as_deref()
            .map(server_name)
            .transpose()?,
        seeds: HashMap::new(),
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
            if endpoint.tls && endpoint.verify && names.configured.is_none() {
                names.register(address.ip(), &name)?;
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
        Some(
            tokio::task::spawn_blocking(move || client_config(tls, names))
                .await
                .map_err(|_| "Could not prepare Cassandra TLS")??,
        )
    } else {
        None
    };
    Ok((addresses.into_iter().collect(), config))
}

#[derive(Debug, Default)]
struct PeerNames {
    configured: Option<Name>,
    seeds: HashMap<IpAddr, Name>,
}

impl PeerNames {
    fn register(&mut self, ip: IpAddr, name: &Name) -> Result<(), String> {
        if self.seeds.get(&ip).is_some_and(|cached| cached != name) {
            return Err(
                "Cassandra contact points share an IP. Set one TLS server name for the cluster"
                    .into(),
            );
        }
        self.seeds.insert(ip, name.clone());
        Ok(())
    }

    fn expected<'a>(&'a self, peer: &'a ServerName<'a>) -> &'a ServerName<'a> {
        if let Some(name) = &self.configured {
            return name;
        }
        if let ServerName::IpAddress(ip) = peer {
            if let Some(name) = self.seeds.get(&IpAddr::from(*ip)) {
                return name;
            }
        }
        peer
    }
}

fn client_config(tls: ResolvedTls, names: PeerNames) -> Result<Arc<ClientConfig>, String> {
    let (identity, roots) = native::material(&tls).map_err(|e| e.to_string())?;
    let provider = Arc::new(ring::default_provider());
    let verifier = if tls.mode.verifies_chain() {
        let roots = roots.ok_or("No Cassandra TLS trust store")?;
        Some(
            WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
                .build()
                .map_err(|_| "Invalid Cassandra TLS trust store")?,
        )
    } else {
        None
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "Cassandra TLS is unavailable")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier { names, verifier }));
    let config = match identity {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|_| "Invalid Cassandra client certificate or private key")?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

#[derive(Debug)]
struct Verifier {
    names: PeerNames,
    verifier: Option<Arc<WebPkiServerVerifier>>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        peer: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        match &self.verifier {
            Some(verifier) => verifier.verify_server_cert(
                end_entity,
                intermediates,
                self.names.expected(peer),
                ocsp,
                now,
            ),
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
        let address = "192.0.2.1".parse::<IpAddr>().unwrap();
        let peer = server_name("192.0.2.2").unwrap();
        names.register(address, &seed).unwrap();
        assert_eq!(names.expected(&Name::from(address)), &seed);
        assert_eq!(names.expected(&peer), &peer);
        assert!(names
            .register(address, &server_name("wrong.example").unwrap())
            .is_err());
        names.configured = Some(seed.clone());
        assert_eq!(names.expected(&peer), &seed);
    }
}
