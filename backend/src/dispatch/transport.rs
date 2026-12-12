//! Driver-independent file and policy checks. A configured certificate must
//! never silently disappear because a different driver opened the socket.
use crate::{AdapterOptions, MySqlStoredConnection, MySqlTlsMode, PgTlsMode};
use crate::postgres::tls::{self, ResolvedTls};
use std::sync::Arc;

pub(crate) fn read_pem(path: &str) -> Result<Vec<u8>, String> {
    tls::native::read_regular(path.as_ref()).map_err(|error| error.to_string())
}

pub(crate) fn has_material(options: &AdapterOptions) -> bool {
    options.ca_path.is_some() || options.client_cert.is_some() || options.client_key.is_some()
}

pub(crate) fn validate_material(options: &AdapterOptions, encrypted: bool, verify: bool) -> Result<(), String> {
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
pub(crate) fn verified_config(host: &str, options: &AdapterOptions) -> Result<Arc<rustls::ClientConfig>, String> {
    let tls = ResolvedTls {
        mode: PgTlsMode::VerifyFull,
        server_name: host.into(),
        root_cert_path: options.ca_path.as_deref().map(Into::into),
        client_cert_path: options.client_cert.as_deref().map(Into::into),
        client_key_path: options.client_key.as_deref().map(Into::into),
    };
    tls::native::client_config(&tls)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "TLS verification is unavailable".into())
}

/// SQLx accepts underscore spellings on URLs. Both the native driver and
/// the legacy catalog path parse this same value.
pub(crate) fn mysql_mode(connection: &MySqlStoredConnection) -> Result<&'static str, String> {
    use MySqlTlsMode::*;
    let options = &connection.options;
    let mode = options.mysql_tls.unwrap_or(if connection.ssl { Preferred } else { Disabled });
    validate_material(options, !matches!(mode, Disabled), matches!(mode, VerifyCa | VerifyIdentity))?;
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
    let ms = options.busy_timeout_ms.unwrap_or(5000);
    // SQLite's sqlite3_busy_timeout() takes a signed int. SQLx panics
    // when converting a larger duration to milliseconds.
    if ms > i32::MAX as u32 {
        return Err("SQLite busy timeout exceeds 2147483647 ms".into());
    }
    Ok(std::time::Duration::from_millis(u64::from(ms)))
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
