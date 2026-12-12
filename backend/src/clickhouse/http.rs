//! All HTTP calls, including cancellation and catalog queries, share this
//! transport. Never pool a client identity or SSH route across connections.
use crate::dispatch::transport;
use crate::ClickHouseStoredConnection;
use reqwest::{Client, ClientBuilder, RequestBuilder, Url};
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;

fn builder(gzip: bool) -> ClientBuilder {
    // A redirected POST could replay a mutation, present a client
    // certificate to another service, or leave an SSH route.
    Client::builder()
        .gzip(gzip)
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

fn build(builder: ClientBuilder) -> Result<Client, String> {
    builder
        .build()
        .map_err(|_| "Could not initialize ClickHouse HTTP transport".into())
}

/// Keep the TLS name in the URL and pin its socket to the local forward.
/// An IP-literal URL bypasses reqwest's DNS resolver, so refuse it here.
fn route(url: &mut Url, name: &str) -> Result<SocketAddr, String> {
    let host = url.host_str().ok_or("Missing ClickHouse tunnel address")?;
    let ip = if host == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .map_err(|_| "Invalid ClickHouse tunnel address")?
    };
    let port = url
        .port_or_known_default()
        .ok_or("Missing ClickHouse tunnel port")?;
    url.set_host(Some(name))
        .map_err(|_| "Invalid ClickHouse HTTPS server name")?;
    if url.domain().is_none() {
        return Err("Use a DNS hostname for ClickHouse HTTPS over SSH".into());
    }
    Ok(SocketAddr::new(ip, port))
}

pub(super) async fn request(
    ch: &ClickHouseStoredConnection,
    mut url: Url,
) -> Result<RequestBuilder, String> {
    let https = url.scheme() == "https";
    let options = &ch.options;
    transport::validate_material(options, https, true)?;
    let custom_tls = transport::has_material(options)
        || options.tls_min_version.is_some()
        || options.tls_max_version.is_some();
    let override_name = options
        .server_name
        .as_ref()
        .or(options.tunnel_server_name.as_ref());
    let gzip = super::settings::compression(ch) == "gzip";
    let client = if override_name.is_none()
        && !custom_tls
        && options.clickhouse_connect_timeout_ms.is_none()
        && !gzip
    {
        static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
        CLIENT.get_or_init(|| build(builder(false))).clone()?
    } else {
        let mut builder = builder(gzip);
        if let Some(ms) = options.clickhouse_connect_timeout_ms {
            builder = builder.connect_timeout(super::driver::millis(ms));
        }
        if let Some(name) = override_name {
            builder = builder.no_proxy();
            if https {
                let addresses = if options.tunnel_server_name.is_some() {
                    vec![route(&mut url, name)?]
                } else {
                    let hostname = url
                        .host_str()
                        .ok_or("Missing ClickHouse address")?
                        .trim_matches(['[', ']']);
                    let port = url.port_or_known_default().ok_or("Missing HTTPS port")?;
                    let addresses: Vec<_> = tokio::net::lookup_host((hostname, port))
                        .await
                        .map_err(|_| "Cannot resolve ClickHouse address")?
                        .collect();
                    if addresses.is_empty() {
                        return Err("Cannot resolve ClickHouse address".into());
                    }
                    url.set_host(Some(name))
                        .map_err(|_| "Invalid ClickHouse HTTPS server name")?;
                    addresses
                };
                builder = builder.resolve_to_addrs(
                    url.domain().ok_or("Use a DNS name for HTTPS identity")?,
                    &addresses,
                );
            }
        }
        if custom_tls {
            let host = url.host_str().ok_or("Missing ClickHouse host")?.to_owned();
            let options = options.clone();
            let config =
                tokio::task::spawn_blocking(move || transport::verified_config(&host, &options))
                    .await
                    .map_err(|_| "Loading ClickHouse TLS material failed".to_string())??;
            builder = builder.use_preconfigured_tls(std::sync::Arc::unwrap_or_clone(config));
        }
        build(builder)?
    };
    let request = client.post(url);
    if ch.user.is_empty() {
        Ok(request)
    } else if options.client_cert.is_some() && ch.password.is_empty() {
        Ok(request
            .header("X-ClickHouse-User", &ch.user)
            .header("X-ClickHouse-SSL-Certificate-Auth", "on"))
    } else {
        Ok(request.basic_auth(&ch.user, Some(&ch.password)))
    }
}
