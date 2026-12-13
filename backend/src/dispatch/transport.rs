//! Driver-independent file and policy checks. A configured certificate must
//! never silently disappear because a different driver opened the socket.
use crate::postgres::tls::{self, ResolvedTls};
use crate::{AdapterOptions, MySqlStoredConnection, MySqlTlsMode, PgTlsMode};
use std::sync::Arc;

pub(crate) mod mysql_session;
pub(crate) use mysql_session::configure_mysql_compat;

pub(crate) fn transaction_isolation(value: &str, tds: bool) -> Result<&'static str, String> {
    let level = value.trim().replace(['-', '_'], " ").to_ascii_uppercase();
    match level.as_str() {
        "READ COMMITTED" => Ok("READ COMMITTED"),
        "READ UNCOMMITTED" => Ok("READ UNCOMMITTED"),
        "REPEATABLE READ" => Ok("REPEATABLE READ"),
        "SERIALIZABLE" => Ok("SERIALIZABLE"),
        "SNAPSHOT" if tds => Ok("SNAPSHOT"),
        _ => Err("Use READ COMMITTED, READ UNCOMMITTED, REPEATABLE READ, SERIALIZABLE or SQL Server SNAPSHOT".into()),
    }
}

pub(crate) fn read_pem(path: &str) -> Result<Vec<u8>, String> {
    tls::native::read_regular(path.as_ref()).map_err(|error| error.to_string())
}

pub(crate) fn has_material(options: &AdapterOptions) -> bool {
    options.ca_path.is_some() || options.client_cert.is_some() || options.client_key.is_some()
}

pub(crate) fn tls_versions(
    min: Option<crate::TlsVersion>,
    max: Option<crate::TlsVersion>,
) -> Result<&'static [&'static rustls::SupportedProtocolVersion], String> {
    use crate::TlsVersion::{V12, V13};
    static VERSIONS_12: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS12];
    static VERSIONS_13: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    match (min, max) {
        (Some(V13), Some(V12)) => Err("Minimum TLS version exceeds maximum TLS version".into()),
        (Some(V13), _) => Ok(&VERSIONS_13),
        (_, Some(V12)) => Ok(&VERSIONS_12),
        _ => Ok(rustls::DEFAULT_VERSIONS),
    }
}

pub(crate) fn validate_versions(
    options: &AdapterOptions,
    encrypted: bool,
    verify: bool,
) -> Result<(), String> {
    if options.tls_min_version.is_some() || options.tls_max_version.is_some() {
        if !encrypted || !verify {
            return Err("TLS protocol bounds require verified TLS".into());
        }
        tls_versions(options.tls_min_version, options.tls_max_version)?;
    }
    Ok(())
}

pub(crate) fn validate_material(
    options: &AdapterOptions,
    encrypted: bool,
    verify: bool,
) -> Result<(), String> {
    validate_versions(options, encrypted, verify)?;
    if !encrypted && has_material(options) {
        return Err("Certificate files require TLS".into());
    }
    if options.ca_path.is_some() && !verify {
        return Err("A root certificate requires server verification".into());
    }
    if options.client_cert.is_some() != options.client_key.is_some() {
        return Err("Provide both the client certificate and private key".into());
    }
    Ok(())
}

/// Native rustls connections use the system roots plus any configured CA,
/// and always verify the original server name through a tunnel.
pub(crate) fn verified_config(
    host: &str,
    options: &AdapterOptions,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let tls = ResolvedTls {
        mode: PgTlsMode::VerifyFull,
        server_name: host.into(),
        root_cert_path: options.ca_path.as_deref().map(Into::into),
        client_cert_path: options.client_cert.as_deref().map(Into::into),
        client_key_path: options.client_key.as_deref().map(Into::into),
    };
    let versions = tls_versions(options.tls_min_version, options.tls_max_version)?;
    tls::native::client_config_with_versions(&tls, versions)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "TLS verification is unavailable".into())
}

/// SQLx sends Rust strings as UTF-8. Legacy character sets may select the
/// editor's expression collation, never the encoding of the network stream.
pub(crate) enum MySqlEncoding {
    Utf8(Option<String>, Option<String>),
    Legacy {
        charset: String,
        collation: Option<String>,
    },
}

/// Only stateless, ASCII-compatible encodings. The grid and editor verify
/// non-ASCII text against the actual server conversion tables before use.
pub(crate) fn mysql_legacy_charset(name: &str) -> bool {
    matches!(
        name,
        "ascii"
            | "latin1"
            | "latin2"
            | "latin5"
            | "latin7"
            | "cp1250"
            | "cp1251"
            | "cp1256"
            | "cp1257"
            | "cp850"
            | "cp852"
            | "cp866"
            | "koi8r"
            | "koi8u"
            | "greek"
            | "hebrew"
            | "tis620"
            | "macce"
            | "macroman"
    ) || mysql_multibyte_legacy(name)
}

pub(crate) fn mysql_multibyte_legacy(name: &str) -> bool {
    matches!(
        name,
        "big5" | "cp932" | "eucjpms" | "euckr" | "gb18030" | "gb2312" | "gbk" | "sjis" | "ujis"
    )
}

pub(crate) fn mysql_encoding(options: &AdapterOptions) -> Result<MySqlEncoding, String> {
    let collation = options.mysql_collation.as_deref().map(|name| {
        let name = name.to_ascii_lowercase();
        match name.strip_prefix("utf8mb3_") {
            Some(suffix) => format!("utf8_{suffix}"),
            None => name,
        }
    });
    let mut charset = options.mysql_charset.as_deref().map(|name| {
        if name.eq_ignore_ascii_case("utf8mb3") {
            "utf8".into()
        } else {
            name.to_ascii_lowercase()
        }
    });
    if let Some(name) = &collation {
        let (prefix, suffix) = name.split_once('_').ok_or("Invalid MySQL collation")?;
        if name.len() > 64
            || suffix.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("Invalid MySQL collation".into());
        }
        if charset.get_or_insert_with(|| prefix.to_owned()).as_str() != prefix {
            return Err("MySQL collation must match the selected character set".into());
        }
    }
    match charset {
        Some(name) if mysql_legacy_charset(&name) => Ok(MySqlEncoding::Legacy {
            charset: name,
            collation,
        }),
        None => Ok(MySqlEncoding::Utf8(None, collation)),
        Some(name) if matches!(name.as_str(), "utf8" | "utf8mb4") => {
            Ok(MySqlEncoding::Utf8(Some(name), collation))
        }
        _ => Err("Use utf8mb4, utf8mb3, utf8 or a supported legacy MySQL character set".into()),
    }
}

/// Server selection is independent of the client's read-only safety policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MySqlTarget {
    Any,
    ReadWrite,
    ReadOnly,
}

pub(crate) fn mysql_target(options: &AdapterOptions) -> Result<MySqlTarget, String> {
    match options.mysql_target.as_deref() {
        None | Some("any") => Ok(MySqlTarget::Any),
        Some("read-write") => Ok(MySqlTarget::ReadWrite),
        Some("read-only") => Ok(MySqlTarget::ReadOnly),
        _ => Err("MySQL target must be any, read-write or read-only".into()),
    }
}

pub(crate) fn mysql_selects_peer(options: &AdapterOptions) -> Result<bool, String> {
    Ok(mysql_target(options)? != MySqlTarget::Any || options.mysql_balance_hosts)
}

/// Hostnames and bare IPv6 addresses inherit the configured port. An explicit
/// port on an IPv6 address requires brackets.
pub(crate) fn mysql_hosts(connection: &MySqlStoredConnection) -> Result<Vec<(&str, u16)>, String> {
    fn host(value: &str) -> Result<&str, String> {
        let name = value
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(value);
        if name.is_empty()
            || name.len() > 253
            || rustls_pki_types::ServerName::try_from(name).is_err()
        {
            return Err("Enter a valid MySQL hostname or IP address".into());
        }
        Ok(name)
    }

    let port = if connection.port == 0 {
        3306
    } else {
        connection.port
    };
    let routing =
        mysql_selects_peer(&connection.options)? || connection.options.mysql_hosts.is_some();
    if routing
        && (connection.options.mysql_socket.is_some()
            || connection.ssh_tunnel.enabled
            || connection.options.tunnel_server_name.is_some())
    {
        return Err("MySQL host selection requires a direct TCP connection".into());
    }
    let mut targets = vec![(host(&connection.host)?, port)];
    let Some(hosts) = connection.options.mysql_hosts.as_deref() else {
        return Ok(targets);
    };
    if hosts.len() > 4096 || hosts.split(',').count() > 8 {
        return Err("Use up to eight MySQL alternate hosts".into());
    }
    for entry in hosts.split(',').map(str::trim) {
        let target = if entry.parse::<std::net::Ipv6Addr>().is_ok() || entry.ends_with(']') {
            (host(entry)?, port)
        } else if let Some((name, explicit)) = entry.rsplit_once(':') {
            let port = explicit
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("MySQL alternate port must be between 1 and 65535")?;
            (host(name)?, port)
        } else {
            (host(entry)?, port)
        };
        if !targets
            .iter()
            .any(|&(host, port)| port == target.1 && host.eq_ignore_ascii_case(target.0))
        {
            targets.push(target);
        }
    }
    Ok(targets)
}

pub(crate) fn validate_mysql_key_path(path: &str) -> Result<(), String> {
    if path.len() > 4096
        || !std::path::Path::new(path).is_absolute()
        || path.chars().any(char::is_control)
    {
        return Err("Choose an absolute path to a MySQL RSA public key".into());
    }
    Ok(())
}

/// SQLx accepts underscore spellings on URLs. Both the native driver and
/// the legacy catalog path parse this same value.
pub(crate) fn mysql_mode(connection: &MySqlStoredConnection) -> Result<&'static str, String> {
    use MySqlTlsMode::*;
    let options = &connection.options;
    if let Some(path) = &options.mysql_socket {
        if connection.ssh_tunnel.enabled || options.tunnel_server_name.is_some() {
            return Err("Choose a local MySQL socket or an SSH tunnel".into());
        }
        if !std::path::Path::new(path).is_absolute()
            || path.len() > 4096
            || path.chars().any(char::is_control)
        {
            return Err("Enter an absolute MySQL socket path".into());
        }
    }
    if let Some(path) = &options.mysql_server_key {
        validate_mysql_key_path(path)?;
    }
    if let Some(hash) = &options.mysql_server_key_sha256 {
        if options.mysql_server_key.is_none()
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Invalid MySQL public key fingerprint".into());
        }
    }
    mysql_encoding(options)?;
    mysql_session::mysql(options)?;
    // SQLx interpolates this value into SET time_zone='...' at startup.
    // Allow IANA names, SYSTEM and offsets without accepting SQL quoting.
    if let Some(zone) = &options.mysql_time_zone {
        if zone.is_empty()
            || zone.len() > 64
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+' | b':'))
        {
            return Err("Enter a MySQL time zone name, SYSTEM or an offset such as +05:30".into());
        }
    }
    let mode = options
        .mysql_tls
        .unwrap_or(if connection.ssl { Preferred } else { Disabled });
    // The plugin sends the password or login token verbatim inside TLS.
    if options.mysql_clear_password && (mode != VerifyIdentity || options.mysql_socket.is_some()) {
        return Err("mysql_clear_password requires TCP and Verify identity".into());
    }
    if let Some(name) = options.server_name.as_deref() {
        if mode == Disabled || rustls_pki_types::ServerName::try_from(name).is_err() {
            return Err("A MySQL TLS server name requires TLS and a valid DNS name or IP".into());
        }
    }
    if mysql_selects_peer(options)? || options.mysql_hosts.is_some() {
        mysql_hosts(connection)?;
    }
    validate_material(
        options,
        !matches!(mode, Disabled),
        matches!(mode, VerifyCa | VerifyIdentity),
    )?;
    if matches!(mode, Preferred) && options.client_cert.is_some() {
        return Err("A MySQL client certificate requires a mode that enforces TLS".into());
    }
    Ok(match mode {
        Disabled => "disabled",
        Preferred => "preferred",
        Required => "required",
        VerifyCa => "verify_ca",
        VerifyIdentity => "verify_identity",
    })
}

pub(crate) fn busy_timeout(options: &AdapterOptions) -> Result<std::time::Duration, String> {
    if options
        .sqlite_cache_kib
        .is_some_and(|kib| kib > i32::MAX as u32)
    {
        return Err("SQLite cache size exceeds 2147483647 KiB".into());
    }
    let ms = options.busy_timeout_ms.unwrap_or(5000);
    // SQLite's sqlite3_busy_timeout() takes a signed int. SQLx panics
    // when converting a larger duration to milliseconds.
    if ms > i32::MAX as u32 {
        return Err("SQLite busy timeout exceeds 2147483647 ms".into());
    }
    Ok(std::time::Duration::from_millis(u64::from(ms)))
}

pub(crate) mod sqlite;

pub(crate) fn sqlite_options(
    mut config: sqlx::sqlite::SqliteConnectOptions,
    options: &AdapterOptions,
) -> Result<sqlx::sqlite::SqliteConnectOptions, String> {
    config = config.busy_timeout(busy_timeout(options)?);
    for (name, value) in sqlite::pragmas(options)? {
        config = config.pragma(name, value);
    }
    Ok(config)
}

/// SQLx and redis-rs accept an empty PEM as a trust store. Check that at
/// least one certificate was present so a typo never silently selects the
/// driver's default roots.
pub(crate) fn read_certificates(path: &str) -> Result<Vec<u8>, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let bytes = read_pem(path)?;
    let mut certificates = CertificateDer::pem_slice_iter(&bytes).peekable();
    if certificates.peek().is_none() || certificates.any(|result| result.is_err()) {
        return Err("Invalid PEM certificate file".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::tls::testdata;
    use rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName},
        server::WebPkiClientVerifier,
        RootCertStore, ServerConfig,
    };
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    // db-example.pem is a self-signed test leaf for db.example using the
    // existing fixture key. The server separately verifies the client CA.
    async fn handshake(name: &str, options: &AdapterOptions) -> bool {
        let cert = CertificateDer::from_pem_file(testdata("db-example.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(testdata("client-key.pem")).unwrap();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(testdata("ca.pem")).unwrap())
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .unwrap();
        let server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![cert], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let connector = TlsConnector::from(verified_config(name, options).unwrap());
        let (client, server) = tokio::io::duplex(65536);
        let (connected, accepted) = tokio::join!(
            connector.connect(ServerName::try_from(name.to_owned()).unwrap(), client),
            acceptor.accept(server)
        );
        connected.is_ok() && accepted.is_ok()
    }

    #[tokio::test]
    async fn mutual_tls_checks_the_remote_name_trust_root_and_client_identity() {
        let path = |name| Some(testdata(name).to_string_lossy().into_owned());
        let mut options = AdapterOptions {
            ca_path: path("db-example.pem"),
            client_cert: path("client.pem"),
            client_key: path("client-key.pem"),
            ..Default::default()
        };
        assert!(handshake("db.example", &options).await);
        assert!(!handshake("other.example", &options).await);
        options.ca_path = None;
        assert!(!handshake("db.example", &options).await);
        options.ca_path = path("db-example.pem");
        options.client_cert = None;
        options.client_key = None;
        assert!(!handshake("db.example", &options).await);
    }
}
