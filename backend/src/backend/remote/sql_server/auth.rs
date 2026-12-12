//! Authentication boundaries for redirects and integrated login. Both require
//! verified TLS. Tiberius takes the TLS identity, LOGIN7 server name and
//! Kerberos MSSQLSvc principal from Config::host and the actual TCP port.
use super::{Endpoint, Error, Socket};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use tiberius::Config;
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

const AZURE_ZONES: [&str; 3] = [
    ".database.windows.net",
    ".database.usgovcloudapi.net",
    ".database.chinacloudapi.cn",
];

fn fqdn(host: &str) -> bool {
    host.len() <= 128
        && host.contains('.')
        && host.parse::<std::net::IpAddr>().is_err()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Public logical servers have exactly one label before the Azure SQL zone.
/// Do not treat an arbitrary name containing an Azure suffix as a gateway.
pub(super) fn azure_zone(host: &str) -> Option<&'static str> {
    if !fqdn(host) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    AZURE_ZONES.into_iter().find(|&zone| {
        host.strip_suffix(zone)
            .is_some_and(|name| !name.contains('.'))
    })
}

pub(super) fn validate(
    endpoint: &Endpoint,
    host: &str,
    instance: Option<&str>,
) -> Result<(), String> {
    if !(endpoint.sql_kerberos || endpoint.sql_azure_redirect) {
        return Ok(());
    }
    if !endpoint.tls || !endpoint.verify {
        return Err("Kerberos and Azure redirection require verified TLS".into());
    }
    if endpoint.sql_kerberos {
        if !cfg!(target_os = "macos") {
            return Err("SQL Server Kerberos requires macOS".into());
        }
        if endpoint.sql_azure_redirect
            || endpoint.aad_token
            || !endpoint.user.is_empty()
            || !endpoint.password.is_empty()
        {
            return Err("Kerberos uses your current ticket. Remove SQL login credentials and disable Entra and Azure redirection".into());
        }
        if !fqdn(endpoint.server_name.as_deref().unwrap_or(host)) {
            return Err(
                "Kerberos needs the fully qualified DNS name of the SQL Server service".into(),
            );
        }
    } else if endpoint.server_name.is_some()
        || instance.is_some()
        || endpoint.port != 1433
        || azure_zone(host).is_none()
    {
        return Err("Azure redirection needs the logical Azure SQL server name on port 1433 without a TLS name override".into());
    }
    Ok(())
}

fn worker(gateway: &str, host: &str, port: u16) -> bool {
    let Some(zone) = azure_zone(gateway) else {
        return false;
    };
    fqdn(host)
        && matches!(port, 1433 | 11000..=11999)
        && host
            .to_ascii_lowercase()
            .strip_suffix(zone)
            .is_some_and(|region| region.ends_with(".worker"))
}

async fn login(config: Config, tcp: TcpStream) -> Result<Socket, Error> {
    // The driver's native trust-store loader can panic on an empty store.
    // Never retry or include the driver configuration in the failure.
    AssertUnwindSafe(tiberius::Client::connect(config, tcp.compat_write()))
        .catch_unwind()
        .await
        .map_err(|_| Error::Protocol("SQL Server driver failed during connection setup".into()))?
}

/// A routing token is an instruction from the authenticated gateway during
/// login, never from an executing query. Permit exactly one worker hop and
/// verify its own DNS identity with the original root configuration.
pub(super) async fn connect(
    endpoint: &Endpoint,
    host: &str,
    config: Config,
    tcp: TcpStream,
) -> Result<Socket, String> {
    #[cfg(target_os = "macos")]
    if endpoint.sql_kerberos {
        return kerberos(config, tcp).await;
    }
    let redirect = endpoint.sql_azure_redirect.then(|| config.clone());
    match (login(config, tcp).await, redirect) {
        (Err(Error::Routing { host: target, port }), Some(mut config)) => {
            if !worker(host, &target, port) {
                return Err(
                    "Azure SQL requested an unexpected worker address or port. Redirection refused"
                        .into(),
                );
            }
            config.host(&target);
            config.port(port);
            let tcp = TcpStream::connect((target.as_str(), port))
                .await
                .map_err(|_| "Could not reach the redirected Azure SQL worker")?;
            tcp.set_nodelay(true).map_err(|e| e.to_string())?;
            login(config, tcp).await.map_err(super::connection_error)
        }
        (result, _) => result.map_err(super::connection_error),
    }
}

#[cfg(target_os = "macos")]
async fn kerberos(config: Config, tcp: TcpStream) -> Result<Socket, String> {
    // GSS.framework may synchronously contact the KDC. Keep that work off
    // the runtime workers. If the caller cancels while GSS is blocked,
    // shut down the shared socket so a late ticket cannot be sent.
    struct AbortLogin(Option<std::net::TcpStream>);
    impl Drop for AbortLogin {
        fn drop(&mut self) {
            if let Some(socket) = self.0.take() {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
    }
    let tcp = tcp.into_std().map_err(|e| e.to_string())?;
    let mut guard = AbortLogin(Some(tcp.try_clone().map_err(|e| e.to_string())?));
    let tcp = TcpStream::from_std(tcp).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Handle::current();
    let client = tokio::task::spawn_blocking(move || runtime.block_on(login(config, tcp)))
        .await
        .map_err(|_| "Kerberos login stopped")?
        .map_err(super::connection_error)?;
    guard.0 = None;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_azure_sql_worker_in_the_original_cloud_can_receive_a_second_login() {
        let gateway = "sales.database.windows.net";
        let target = "node.tr1.eastus.worker.database.windows.net";
        assert!(worker(gateway, target, 11001));
        assert!(worker(
            "sales.database.usgovcloudapi.net",
            "west.worker.database.usgovcloudapi.net",
            1433
        ));
        for (host, port) in [
            (target, 1444),
            ("sales.database.windows.net", 11001),
            ("worker.database.windows.net", 11001),
            ("node.worker.database.windows.net.example.org", 11001),
            ("node.worker.database.usgovcloudapi.net", 11001),
            ("node.notworker.database.windows.net", 11001),
            ("node..worker.database.windows.net", 11001),
            ("127.0.0.1", 11001),
        ] {
            assert!(!worker(gateway, host, port), "{host}:{port}");
        }
        assert!(!worker("other.example.org", target, 11001));
        assert!(!worker("node.worker.database.windows.net", target, 11001));
    }

    #[test]
    fn ticket_and_redirect_modes_cannot_be_combined_with_unverified_tls() {
        let mut endpoint = Endpoint {
            host: "sales.database.windows.net".into(),
            port: 1433,
            user: String::new(),
            password: String::new(),
            database: String::new(),
            tls: true,
            verify: true,
            ca_path: None,
            client_cert: None,
            client_key: None,
            server_name: None,
            read_only: false,
            aad_token: false,
            sql_application_name: None,
            sql_startup: String::new(),
            sql_azure_cli: false,
            sql_kerberos: false,
            sql_azure_redirect: true,
            local_dc: None,
            cassandra_peers: None,
            cassandra_seeds_only: false,
            cassandra_rack: None,
            cassandra_page_size: None,
            cassandra_keepalive_secs: None,
            consistency: None,
            serial_consistency: None,
            compression: None,
        };
        endpoint.sql_azure_cli = true;
        let cli = |e: &Endpoint| super::super::azure::validate(e, &e.host, None);
        assert!(cli(&endpoint).is_ok());
        endpoint.host = "untrusted.database.windows.net.example".into();
        assert!(cli(&endpoint).is_err());
        endpoint.host = "sales.database.windows.net".into();
        endpoint.ca_path = Some("untrusted".into());
        assert!(cli(&endpoint).is_err());
        endpoint.ca_path = None;
        endpoint.sql_azure_cli = false;
        let check = |e: &Endpoint| validate(e, &e.host, None);
        assert!(check(&endpoint).is_ok());
        endpoint.verify = false;
        assert!(check(&endpoint).is_err());
        endpoint.sql_kerberos = true;
        endpoint.sql_azure_redirect = false;
        assert!(check(&endpoint).is_err());
        endpoint.verify = true;
        endpoint.tls = false;
        assert!(check(&endpoint).is_err());
        endpoint.tls = true;
        endpoint.host = "sql.corp.example".into();
        assert_eq!(check(&endpoint).is_ok(), cfg!(target_os = "macos"));
        endpoint.password = "saved-login".into();
        assert!(check(&endpoint).is_err());
        endpoint.password.clear();
        endpoint.host = "127.0.0.1".into();
        assert!(check(&endpoint).is_err());
    }
}
