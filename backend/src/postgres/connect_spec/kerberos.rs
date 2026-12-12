//! A saved service is permission to use a system ticket with one specific
//! TLS-authenticated host. Never reinterpret an IP, tunnel or SNI alias as
//! a service principal.
use super::{PgDriverOptions, ResolvedTls};
use crate::PgTlsMode;

pub(super) fn validate_options(options: &PgDriverOptions) -> Result<(), String> {
    let Some(service) = options.kerberos_service.as_deref() else {
        return Ok(());
    };
    if service.len() > 63
        || !service
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !service
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("Enter a PostgreSQL Kerberos service name such as postgres".into());
    }
    if options.alternate_hosts.is_some() || options.channel_binding.as_deref() == Some("require") {
        return Err(
            "PostgreSQL Kerberos uses one host and cannot require SCRAM channel binding".into(),
        );
    }
    if !cfg!(target_os = "macos") {
        return Err("PostgreSQL Kerberos requires macOS".into());
    }
    Ok(())
}

pub(super) fn validate_target(
    tls: &ResolvedTls,
    host: &str,
    user: &str,
    password: &str,
) -> Result<(), String> {
    if tls.mode != PgTlsMode::VerifyFull || tls.server_name_differs_from(host) {
        return Err(
            "PostgreSQL Kerberos requires Verify Full with the original server name".into(),
        );
    }
    if tls.client_auth_configured() || !password.is_empty() || user.trim().is_empty() {
        return Err("PostgreSQL Kerberos needs a database username without a password or client certificate".into());
    }
    if !host.contains('.')
        || host.ends_with('.')
        || host.contains('_')
        || !matches!(
            rustls_pki_types::ServerName::try_from(host),
            Ok(rustls_pki_types::ServerName::DnsName(_))
        )
    {
        return Err("Use the fully qualified DNS name of the PostgreSQL Kerberos service".into());
    }
    Ok(())
}
