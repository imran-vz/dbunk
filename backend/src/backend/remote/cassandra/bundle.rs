//! Astra Secure Connect Bundles. The metadata endpoint and CQL ingress both
//! use mTLS. The former receives no database credentials. Each CQL handshake
//! sends its node UUID as SNI while verifying the hostname from config.json.
use super::{read_bundle, tls, topology::Routing, Endpoint};
use crate::dispatch::transport::tls_versions;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use scylla::client::session::TlsContext;
use scylla::client::session_builder::SessionBuilder;
use scylla::policies::host_filter::DcHostFilter;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{self, Cursor, Read};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use zip::ZipArchive;

const INVALID_ZIP: &str = "Invalid Astra secure connect ZIP. Use the original unmodified bundle";
const INVALID_CERT: &str = "Invalid Astra client identity or CA certificate";
const INVALID_METADATA: &str = "Invalid Astra node discovery response";
const INVALID_CONFIG: &str = "Invalid Astra bundle host or port";
const MAX_ENTRY: usize = 256 * 1024;
const MAX_JSON: usize = 64 * 1024;

pub(super) fn validate_path(path: &str) -> Result<(), String> {
    if path.len() > 4096 || !Path::new(path).is_absolute() || path.chars().any(char::is_control) {
        return Err("Choose an Astra secure connect ZIP by absolute path".into());
    }
    Ok(())
}

pub(super) fn validate(endpoint: &Endpoint) -> Result<(), String> {
    validate_path(endpoint.cassandra_bundle.as_deref().unwrap_or_default())?;
    if !endpoint
        .cassandra_bundle_sha256
        .as_deref()
        .is_some_and(|pin| {
            pin.len() == 64
                && pin
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    {
        return Err(
            "Re-select the Astra bundle and save the connection to pin its identity".into(),
        );
    }
    if !endpoint.tls
        || !endpoint.verify
        || endpoint.server_name.is_some()
        || endpoint.ca_path.is_some()
        || endpoint.client_cert.is_some()
        || endpoint.client_key.is_some()
    {
        return Err(
            "Astra requires verified TLS with certificates and hostname from the bundle only"
                .into(),
        );
    }
    if endpoint.local_dc.is_some()
        || endpoint.cassandra_rack.is_some()
        || endpoint.cassandra_seeds_only
        || endpoint.cassandra_peers.is_some()
    {
        return Err(
            "Astra discovers its datacenter and peers through the secure connect bundle".into(),
        );
    }
    if endpoint.user.is_empty() {
        return Err("Supply an Astra username (token for an application token)".into());
    }
    Ok(())
}

pub(super) async fn connect(
    endpoint: &Endpoint,
    path: &str,
    routing: Routing,
) -> Result<SessionBuilder, String> {
    if endpoint.password.is_empty() {
        return Err("Supply the Astra application token or password".into());
    }
    let path = path.to_owned();
    let pin = endpoint
        .cassandra_bundle_sha256
        .clone()
        .ok_or("Missing Astra bundle identity")?;
    // Discovery clones this config. CQL changes the identity verifier for
    // node SNI and keeps the same protocol policy.
    let versions = tls_versions(endpoint.tls_min_version, endpoint.tls_max_version)?;
    let bundle =
        tokio::task::spawn_blocking(move || Bundle::open(&read_bundle(&path)?, &pin, versions))
            .await
            .map_err(|_| "Could not open the Astra secure connect bundle")??;
    let info = bundle.discover().await?;
    let (proxy, port) = info.proxy()?;
    let addresses = tokio::net::lookup_host((proxy, port))
        .await
        .map_err(|_| "Could not resolve the Astra CQL proxy")?
        .take(32)
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        return Err("Could not resolve the Astra CQL proxy".into());
    }
    let builder = routing.builder(endpoint, &addresses)?;
    let routes = Proxy::new(addresses, &info.contact_points)?;
    let context = bundle.cql(routes)?;
    Ok(builder
        .prefer_datacenter(info.local_dc.clone())
        .host_filter(Arc::new(DcHostFilter::new(info.local_dc)))
        .disallow_shard_aware_port(true)
        .tls_context(Some(context)))
}

#[derive(Deserialize)]
struct Config {
    host: String,
    port: Port,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Port {
    Number(u16),
    Text(String),
}

struct Bundle {
    name: ServerName<'static>,
    metadata_url: reqwest::Url,
    config: ClientConfig,
    roots: Arc<RootCertStore>,
}

impl Bundle {
    fn open(
        bytes: &[u8],
        pin: &str,
        versions: &'static [&'static rustls::SupportedProtocolVersion],
    ) -> Result<Self, String> {
        // Never reopen the file after checking its digest, including for
        // certificates. ZIP members are decoded in memory and never extracted.
        if format!("{:x}", Sha256::digest(bytes)) != pin {
            return Err("The Astra secure connect bundle changed. Re-enter credentials and save before connecting".into());
        }
        let mut archive = archive(bytes)?;
        let config: Config = serde_json::from_slice(&entry(&mut archive, "config.json", MAX_JSON)?)
            .map_err(|_| INVALID_CONFIG)?;
        let port = match config.port {
            Port::Number(value) => value,
            Port::Text(value) => value.parse::<u16>().map_err(|_| INVALID_CONFIG)?,
        };
        let name = ServerName::try_from(config.host).map_err(|_| INVALID_CONFIG)?;
        let authority = match &name {
            ServerName::IpAddress(ip) if IpAddr::from(*ip).is_ipv6() => {
                format!("[{}]", name.to_str())
            }
            _ => name.to_str().into_owned(),
        };
        let metadata_url = reqwest::Url::parse(&format!("https://{authority}:{port}/metadata"))
            .map_err(|_| INVALID_CONFIG)?;
        if port == 0
            || !metadata_url
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(&authority))
        {
            return Err(INVALID_CONFIG.into());
        }
        let mut roots = RootCertStore::empty();
        for cert in certificates(&entry(&mut archive, "ca.crt", MAX_ENTRY)?)? {
            roots.add(cert).map_err(|_| INVALID_CERT)?;
        }
        let roots = Arc::new(roots);
        let chain = certificates(&entry(&mut archive, "cert", MAX_ENTRY)?)?;
        let key_bytes = entry(&mut archive, "key", MAX_ENTRY)?;
        let mut keys = PrivateKeyDer::pem_slice_iter(&key_bytes);
        let key = keys.next().ok_or(INVALID_CERT)?.map_err(|_| INVALID_CERT)?;
        if keys.next().is_some() {
            return Err(INVALID_CERT.into());
        }
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(versions)
                .map_err(|_| INVALID_CERT)?
                .with_root_certificates(roots.clone())
                .with_client_auth_cert(chain, key)
                .map_err(|_| INVALID_CERT)?;
        Ok(Self {
            name,
            metadata_url,
            config,
            roots,
        })
    }

    async fn discover(&self) -> Result<Contact, String> {
        let client = reqwest::Client::builder()
            .no_gzip()
            .use_preconfigured_tls(self.config.clone())
            .https_only(true)
            .http1_only()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| "Could not configure Astra metadata TLS")?;
        let mut response = client
            .get(self.metadata_url.clone())
            .send()
            .await
            .map_err(|_| "Could not reach the Astra metadata endpoint over verified mTLS")?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|len| len > MAX_JSON as u64)
        {
            return Err(INVALID_METADATA.into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| INVALID_METADATA)? {
            if chunk.len() > MAX_JSON - bytes.len() {
                return Err(INVALID_METADATA.into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice::<Metadata>(&bytes)
            .map_err(|_| INVALID_METADATA)?
            .contact_info)
    }

    fn cql(mut self, proxy: Proxy) -> Result<TlsContext, String> {
        tls::pin_proxy_name(&mut self.config, self.roots, self.name)?;
        Ok(TlsContext::Rustls023Routed(
            Arc::new(self.config),
            Arc::new(move |address, id| proxy.route(address, id)),
        ))
    }
}

fn certificates(bytes: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let chain = CertificateDer::pem_slice_iter(bytes)
        .take(17)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| INVALID_CERT)?;
    if !(1..=16).contains(&chain.len()) {
        return Err(INVALID_CERT.into());
    }
    Ok(chain)
}

// Limit the central directory before zip allocates for it. Small, original
// SCBs use a conventional single-disk ZIP. A duplicate member is ambiguous
// because zip 2.x indexes members by name and silently keeps the last one.
fn archive(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>, String> {
    let offset = bytes
        .windows(4)
        .rposition(|v| v == b"PK\x05\x06")
        .ok_or(INVALID_ZIP)?;
    let end = &bytes[offset..];
    if end.len() < 22
        || end[4..8] != [0; 4]
        || end[8..10] != end[10..12]
        || usize::from(u16::from_le_bytes([end[20], end[21]])) + 22 != end.len()
        || (offset >= 20 && &bytes[offset - 20..offset - 16] == b"PK\x06\x07")
    {
        return Err(INVALID_ZIP.into());
    }
    let count = usize::from(u16::from_le_bytes([end[10], end[11]]));
    if !(4..=32).contains(&count) {
        return Err(INVALID_ZIP.into());
    }
    let zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| INVALID_ZIP)?;
    if zip.len() != count || zip.offset() != 0 {
        return Err(INVALID_ZIP.into());
    }
    Ok(zip)
}

fn entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let file = archive.by_name(name).map_err(|_| INVALID_ZIP)?;
    let len = file.size();
    if file.name_raw() != name.as_bytes()
        || !file.is_file()
        || file.encrypted()
        || len == 0
        || len > limit as u64
    {
        return Err(INVALID_ZIP.into());
    }
    let mut data = Vec::with_capacity(len as usize);
    file.take(len + 1)
        .read_to_end(&mut data)
        .map_err(|_| INVALID_ZIP)?;
    if data.len() as u64 != len {
        return Err(INVALID_ZIP.into());
    }
    Ok(data)
}

#[derive(Deserialize)]
struct Metadata {
    contact_info: Contact,
}

#[derive(Deserialize)]
struct Contact {
    local_dc: String,
    sni_proxy_address: String,
    contact_points: Vec<String>,
}

impl Contact {
    fn proxy(&self) -> Result<(&str, u16), String> {
        if self.local_dc.is_empty()
            || self.local_dc.len() > 256
            || self.local_dc.chars().any(char::is_control)
        {
            return Err(INVALID_METADATA.into());
        }
        let (host, port) = self
            .sni_proxy_address
            .rsplit_once(':')
            .ok_or(INVALID_METADATA)?;
        let port = port.parse::<u16>().map_err(|_| INVALID_METADATA)?;
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        if port == 0 || ServerName::try_from(host).is_err() {
            return Err(INVALID_METADATA.into());
        }
        Ok((host, port))
    }
}

struct Proxy {
    addresses: Vec<SocketAddr>,
    contacts: Vec<Uuid>,
    seed_index: AtomicUsize,
    peer_index: AtomicUsize,
}

impl Proxy {
    fn new(addresses: Vec<SocketAddr>, contacts: &[String]) -> Result<Self, String> {
        if addresses.is_empty() || !(1..=256).contains(&contacts.len()) {
            return Err(INVALID_METADATA.into());
        }
        let mut seen = HashSet::new();
        let contacts = contacts
            .iter()
            .map(|value| {
                let id = Uuid::parse_str(value).map_err(|_| INVALID_METADATA)?;
                if id.is_nil() || !seen.insert(id) {
                    return Err(INVALID_METADATA);
                }
                Ok(id)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            addresses,
            contacts,
            seed_index: AtomicUsize::new(0),
            peer_index: AtomicUsize::new(0),
        })
    }

    fn route(
        &self,
        address: SocketAddr,
        id: Option<Uuid>,
    ) -> io::Result<(SocketAddr, ServerName<'static>)> {
        // Pool and replacement control connections carry a real node ID.
        // Ignore every advertised socket. Only a resolved ingress may be dialed.
        let (target, id) = match id {
            Some(id) if !id.is_nil() => {
                let index = self.peer_index.fetch_add(1, Ordering::Relaxed) % self.addresses.len();
                (self.addresses[index], id)
            }
            None if self.addresses.contains(&address) => {
                let index = self.seed_index.fetch_add(1, Ordering::Relaxed) % self.contacts.len();
                (address, self.contacts[index])
            }
            _ => return Err(io::Error::other(INVALID_METADATA)),
        };
        let name =
            ServerName::try_from(id.to_string()).map_err(|_| io::Error::other(INVALID_METADATA))?;
        Ok((target, name))
    }
}

#[cfg(test)]
mod tests;
