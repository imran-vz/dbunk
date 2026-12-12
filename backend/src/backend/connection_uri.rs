//! Bounded PostgreSQL prefill and secret-free URI export. Only the explicit
//! service file reader performs I/O. Imports never open a network connection.

mod import;
mod service;
pub use import::{parse_postgres_connection, PostgresImport, ServiceRequest};
pub use service::{parse_postgres_service, read_postgres_service, ParsedPostgresService};

use super::{DevelopmentPostgresConnection, DevelopmentTlsMode};
use std::{fmt, net::Ipv6Addr};

pub const MAX_URI_BYTES: usize = 16 * 1024;
pub const MAX_EXPORT_URI_BYTES: usize = 4 * 1024;
const MAX_FIELD_BYTES: usize = 256;
const MAX_PASSWORD_BYTES: usize = 4 * 1024;
const MAX_QUERY_PAIRS: usize = 32;
const MAX_QUERY_KEY_BYTES: usize = 128;

pub struct ParsedPostgresUri {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    /// Absent and explicitly empty URI passwords are represented by None.
    pub password: Option<String>,
    /// None preserves the form's current TLS mode.
    pub tls_mode: Option<DevelopmentTlsMode>,
    pub alternate_hosts: Option<String>,
    pub target_session_attrs: Option<String>,
    pub load_balance_hosts: Option<String>,
    pub channel_binding: Option<String>,
    pub ssl_negotiation: Option<String>,
    pub ssl_min_protocol_version: Option<String>,
    pub ssl_max_protocol_version: Option<String>,
    pub application_name: Option<String>,
    pub connect_timeout_ms: Option<u32>,
    pub keepalive_seconds: Option<u32>,
    pub keepalives: Option<bool>,
    pub keepalive_interval_seconds: Option<u32>,
    pub keepalive_count: Option<u32>,
    /// Logical TLS identity when hostaddr selects a numeric transport peer.
    pub server_name: Option<String>,
    /// Ordered unique decoded names only. Ignored values are never returned.
    pub ignored_params: Vec<String>,
}

impl fmt::Debug for ParsedPostgresUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedPostgresUri")
            .field("host_bytes", &self.host.len())
            .field("user_bytes", &self.user.len())
            .field("database_bytes", &self.database.len())
            .field("has_password", &self.password.is_some())
            .field("ignored_parameter_count", &self.ignored_params.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UriOmissions {
    pub tls_files: bool,
    pub tls_server_name: bool,
    pub driver_options: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExportedPostgresUri {
    pub uri: String,
    pub omissions: UriOmissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriError {
    Empty,
    TooLarge,
    UnsupportedScheme,
    Malformed,
    MissingHost,
    UnsupportedHost,
    InvalidPort,
    InvalidEncoding,
    InvalidCharacter,
    FieldTooLong,
    PasswordTooLong,
    TooManyQueryParameters,
    QueryKeyTooLong,
    ExtraPath,
    Fragment,
    ConflictingTlsModes,
    UnsupportedTlsMode,
    ConflictingAllowOptions,
    InvalidDriverOption,
    InvalidChannelBinding,
    InvalidProtocolVersion,
}

impl fmt::Display for UriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "Paste a PostgreSQL connection URI first",
            Self::TooLarge => "Connection URI exceeds its byte limit",
            Self::UnsupportedScheme => "Use postgres:// or postgresql://",
            Self::Malformed => "Malformed PostgreSQL connection URI",
            Self::MissingHost => "Add a host to apply the URI",
            Self::UnsupportedHost => {
                "Use a hostname, bracketed IPv6 address or absolute Unix socket directory"
            }
            Self::InvalidPort => "PostgreSQL port must be between 1 and 65535",
            Self::InvalidEncoding => "URI percent escapes must encode valid UTF-8",
            Self::InvalidCharacter => "Connection URI fields cannot contain control characters",
            Self::FieldTooLong => "URI host, user and database must each fit 256 bytes",
            Self::PasswordTooLong => "URI password exceeds 4096 bytes",
            Self::TooManyQueryParameters => "Connection URI has more than 32 query parameters",
            Self::QueryKeyTooLong => "URI query parameter name exceeds 128 bytes",
            Self::ExtraPath => "Use one database path segment; encode a database slash as %2F",
            Self::Fragment => "Connection URI fragments are unsupported",
            Self::ConflictingTlsModes => "Connection URI contains conflicting sslmode values",
            Self::UnsupportedTlsMode => {
                "Unsupported sslmode. Use disable, allow, prefer, require, verify-ca or verify-full"
            }
            Self::ConflictingAllowOptions => "Choose a verifying TLS mode to use a root certificate or server name override",
            Self::InvalidDriverOption => "Invalid or conflicting PostgreSQL URI driver settings",
            Self::InvalidProtocolVersion => "Use TLSv1.2 or TLSv1.3 in ascending order with sslmode=require, verify-ca or verify-full",
            Self::InvalidChannelBinding => {
                "Use channel_binding=disable, prefer or require. Required binding needs a TLS-first mode"
            }
        })
    }
}

impl std::error::Error for UriError {}

pub fn parse_postgres_uri(input: &str) -> Result<ParsedPostgresUri, UriError> {
    if input.len() > MAX_URI_BYTES {
        return Err(UriError::TooLarge);
    }
    reject_controls(input)?;
    let input = input.trim();
    if input.is_empty() {
        return Err(UriError::Empty);
    }
    let (scheme, tail) = input.split_once("://").ok_or(UriError::Malformed)?;
    if !scheme.eq_ignore_ascii_case("postgres") && !scheme.eq_ignore_ascii_case("postgresql") {
        return Err(UriError::UnsupportedScheme);
    }
    if input.contains('#') {
        return Err(UriError::Fragment);
    }
    // Validate even ignored query values. URL's query iterator otherwise uses
    // lossy UTF-8 decoding, which must not quietly rewrite pasted input.
    decode_component(input)?;
    let (location, query) = tail.split_once('?').unwrap_or((tail, ""));
    if query.split('&').filter(|pair| !pair.is_empty()).count() > MAX_QUERY_PAIRS {
        return Err(UriError::TooManyQueryParameters);
    }
    let (authority, path) = location.split_once('/').unwrap_or((location, ""));
    if path.contains('/') {
        return Err(UriError::ExtraPath);
    }
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // Parse the credentials against a placeholder. URL accepts only one
    // authority host and forbids userinfo with an empty authority host, both
    // valid with libpq's alternate hosts and socket query parameters.
    let prefix = &authority[..authority.len() - host_port.len()];
    let url = reqwest::Url::parse(&format!("{scheme}://{prefix}placeholder/{path}?{query}"))
        .map_err(|_| UriError::Malformed)?;
    let mut user = (!url.username().is_empty())
        .then(|| decode_component(url.username()))
        .transpose()?;
    let mut database = (!path.is_empty())
        .then(|| decode_component(path))
        .transpose()?;
    let password = url
        .password()
        .filter(|value| !value.is_empty())
        .map(decode_component)
        .transpose()?;
    if password
        .as_ref()
        .is_some_and(|value| value.len() > MAX_PASSWORD_BYTES)
    {
        return Err(UriError::PasswordTooLong);
    }
    let mut query_host = None;
    let mut hostaddr = None;
    let mut query_port = None;
    let mut keepalive_seconds = None;
    let mut keepalives = None;
    let mut keepalive_interval_seconds = None;
    let mut keepalive_count = None;
    let mut first_sslmode = None;
    let mut system_roots = false;
    let mut fallback_name = None;
    let mut target_session_attrs = None;
    let mut load_balance_hosts = None;
    let mut channel_binding = None;
    let mut ssl_negotiation = None;
    let mut ssl_min_protocol_version = None;
    let mut ssl_max_protocol_version = None;
    let mut application_name = None;
    let mut connect_timeout_ms = None;
    let mut ignored_params = Vec::new();
    let pairs = query.split('&').filter(|pair| !pair.is_empty());
    for ((name, value), raw) in url.query_pairs().zip(pairs) {
        // Libpq treats '+' in a connection parameter as a literal plus.
        // Form decoding it as a space could select another socket or user.
        let value = match raw.split_once('=') {
            Some((_, raw)) if raw.contains('+') => std::borrow::Cow::Owned(decode_component(raw)?),
            _ => value,
        };
        if name.len() > MAX_QUERY_KEY_BYTES {
            return Err(UriError::QueryKeyTooLong);
        }
        // libpq's URI compatibility alias means require. A genuine JDBC
        // URL has different semantics and is handled by the JDBC reader.
        if name == "sslmode" || (name == "ssl" && value == "true") {
            let value = if name == "ssl" {
                std::borrow::Cow::Borrowed("require")
            } else {
                value
            };
            if first_sslmode
                .as_ref()
                .is_some_and(|previous| previous != &value)
            {
                return Err(UriError::ConflictingTlsModes);
            }
            first_sslmode = Some(value);
            continue;
        }
        match name.as_ref() {
            // Only the extended importer can represent an explicit ticket.
            "gssencmode" | "require_auth" | "krbsrvname" => {
                return Err(UriError::InvalidDriverOption)
            }
            "user" => {
                set_unique(&mut user, value.into_owned())?;
                continue;
            }
            "dbname" => {
                set_unique(&mut database, value.into_owned())?;
                continue;
            }
            "sslrootcert" if value == "system" => {
                system_roots = true;
                continue;
            }
            "host" => {
                set_unique(&mut query_host, value.into_owned())?;
                continue;
            }
            "hostaddr" => {
                let addr = value
                    .parse::<std::net::IpAddr>()
                    .map_err(|_| UriError::UnsupportedHost)?;
                set_unique(&mut hostaddr, addr.to_string())?;
                continue;
            }
            "port" => {
                set_unique(&mut query_port, value.into_owned())?;
                continue;
            }
            "keepalives" => {
                let active = match value.as_ref() {
                    "0" => false,
                    "1" => true,
                    _ => return Err(UriError::InvalidDriverOption),
                };
                set_unique(&mut keepalives, active)?;
                continue;
            }
            "keepalives_idle" | "keepalives_interval" | "keepalives_count" => {
                let seconds = value
                    .parse::<u32>()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or(UriError::InvalidDriverOption)?;
                let slot = match name.as_ref() {
                    "keepalives_interval" => &mut keepalive_interval_seconds,
                    "keepalives_count" => &mut keepalive_count,
                    _ => &mut keepalive_seconds,
                };
                set_unique(slot, seconds)?;
                continue;
            }
            "target_session_attrs" => {
                set_unique(&mut target_session_attrs, value.into_owned())?;
                continue;
            }
            "load_balance_hosts" => {
                set_unique(&mut load_balance_hosts, value.into_owned())?;
                continue;
            }
            "ssl_min_protocol_version" => {
                set_unique(&mut ssl_min_protocol_version, value.into_owned())?;
                continue;
            }
            "ssl_max_protocol_version" => {
                set_unique(&mut ssl_max_protocol_version, value.into_owned())?;
                continue;
            }
            "sslnegotiation" => {
                set_unique(&mut ssl_negotiation, value.into_owned())?;
                continue;
            }
            "channel_binding" => {
                if !matches!(value.as_ref(), "disable" | "prefer" | "require") {
                    return Err(UriError::InvalidChannelBinding);
                }
                set_unique(&mut channel_binding, value.into_owned())?;
                continue;
            }
            "application_name" | "fallback_application_name" => {
                if value.len() > 63 || !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
                    return Err(UriError::InvalidDriverOption);
                }
                let slot = if name == "application_name" {
                    &mut application_name
                } else {
                    &mut fallback_name
                };
                set_unique(slot, value.into_owned())?;
                continue;
            }
            "connect_timeout" => {
                let ms = value
                    .parse::<u32>()
                    .ok()
                    .and_then(|s| s.checked_mul(1000))
                    .filter(|ms| *ms > 0)
                    .ok_or(UriError::InvalidDriverOption)?;
                set_unique(&mut connect_timeout_ms, ms)?;
                continue;
            }
            _ => {}
        }
        if !ignored_params.iter().any(|previous| previous == &name) {
            ignored_params.push(name.into_owned());
        }
    }
    let user = user.unwrap_or_default();
    let database = database.unwrap_or_default();
    check_field(&user)?;
    check_field(&database)?;
    let Endpoints {
        mut host,
        port,
        alternate_hosts,
    } = if host_port.is_empty() {
        let names = query_host
            .as_deref()
            .or(hostaddr.as_deref())
            .ok_or(UriError::MissingHost)?;
        parse_host_list(names, query_port.as_deref())?
    } else {
        if query_host.is_some() {
            return Err(UriError::InvalidDriverOption);
        }
        parse_authorities(host_port, query_port.as_deref())?
    };
    let mut tls_mode = first_sslmode
        .as_deref()
        .map(|mode| parse_tls(mode).ok_or(UriError::UnsupportedTlsMode))
        .transpose()?;
    if system_roots {
        if tls_mode.is_some_and(|mode| mode != DevelopmentTlsMode::VerifyFull)
            || ignored_params.iter().any(|key| key == "sslrootcert")
        {
            return Err(UriError::ConflictingTlsModes);
        }
        tls_mode = Some(DevelopmentTlsMode::VerifyFull);
    }
    if host.starts_with('/') {
        if hostaddr.is_some()
            || alternate_hosts.is_some()
            || load_balance_hosts.as_deref() == Some("random")
            || tls_mode.is_some_and(|mode| mode != DevelopmentTlsMode::Disable)
            || ignored_params
                .iter()
                .any(|key| matches!(key.as_str(), "sslrootcert" | "sslcert" | "sslkey"))
        {
            return Err(UriError::InvalidDriverOption);
        }
        tls_mode = Some(DevelopmentTlsMode::Disable);
    }
    let mut server_name = None;
    if let Some(address) = hostaddr {
        if alternate_hosts.is_some() {
            return Err(UriError::InvalidDriverOption);
        }
        if address != host && tls_mode != Some(DevelopmentTlsMode::Disable) {
            server_name = Some(host);
        }
        host = address;
    }
    validate_negotiation(ssl_negotiation.as_deref(), tls_mode)?;
    // An empty libpq maximum means no ceiling. Normalize only after
    // duplicate checks so a conflicting second value is still rejected.
    let ssl_max_protocol_version = ssl_max_protocol_version.filter(|s| !s.is_empty());
    validate_protocol_versions(
        ssl_min_protocol_version.as_deref(),
        ssl_max_protocol_version.as_deref(),
        tls_mode,
    )?;
    if tls_mode == Some(DevelopmentTlsMode::Allow)
        && (server_name.is_some()
            || ignored_params
                .iter()
                .any(|key| matches!(key.as_str(), "sslrootcert" | "sslcert" | "sslkey")))
    {
        return Err(UriError::ConflictingAllowOptions);
    }
    if matches!(
        tls_mode,
        Some(DevelopmentTlsMode::Disable | DevelopmentTlsMode::Allow)
    ) && channel_binding.as_deref() == Some("require")
    {
        return Err(UriError::InvalidChannelBinding);
    }
    crate::postgres::connect_spec::validate_routing(
        target_session_attrs.as_deref(),
        load_balance_hosts.as_deref(),
    )
    .map_err(|_| UriError::InvalidDriverOption)?;
    crate::postgres::connect_spec::validate_keepalives(
        keepalives,
        keepalive_seconds,
        keepalive_interval_seconds,
        keepalive_count,
    )
    .map_err(|_| UriError::InvalidDriverOption)?;
    Ok(ParsedPostgresUri {
        target_session_attrs,
        load_balance_hosts,
        alternate_hosts,
        channel_binding,
        ssl_negotiation,
        ssl_min_protocol_version,
        ssl_max_protocol_version,
        application_name: application_name.or(fallback_name),
        connect_timeout_ms,
        host,
        server_name,
        keepalive_seconds,
        keepalives,
        keepalive_interval_seconds,
        keepalive_count,
        port,
        user,
        database,
        password,
        tls_mode,
        ignored_params,
    })
}

fn set_unique<T: Eq>(slot: &mut Option<T>, value: T) -> Result<(), UriError> {
    if slot.as_ref().is_some_and(|previous| previous != &value) {
        return Err(UriError::InvalidDriverOption);
    }
    *slot = Some(value);
    Ok(())
}

fn append_endpoint(output: &mut String, host: &str, port: u16) {
    if host.starts_with('/') {
        encode_component(host, output);
    } else if host.contains(':') {
        output.push('[');
        output.push_str(host);
        output.push(']');
    } else {
        output.push_str(host);
    }
    output.push(':');
    output.push_str(&port.to_string());
}

/// No password parameter exists. TLS files, alternate server name and
/// nonportable driver settings are disclosed as omissions.
pub fn build_postgres_uri(
    input: &DevelopmentPostgresConnection,
) -> Result<ExportedPostgresUri, UriError> {
    check_field(&input.user)?;
    check_field(&input.database)?;
    let raw_host = if input.host.is_empty() {
        "localhost"
    } else {
        &input.host
    };
    let host = if raw_host.starts_with('[') && raw_host.ends_with(']') {
        let host = &raw_host[1..raw_host.len() - 1];
        host.parse::<Ipv6Addr>()
            .map_err(|_| UriError::UnsupportedHost)?;
        host
    } else {
        raw_host
    };
    let port = if input.port == 0 { 5432 } else { input.port };
    if host.starts_with('/') {
        crate::postgres::connect_spec::socket_path(host, port)
            .map_err(|_| UriError::UnsupportedHost)?;
        if input.tls.mode != DevelopmentTlsMode::Disable
            || input.driver_options.alternate_hosts.is_some()
            || input.driver_options.load_balance_hosts.as_deref() == Some("random")
            || input.ssh_tunnel.is_some()
        {
            return Err(UriError::InvalidDriverOption);
        }
    } else {
        validate_host(host)?;
    }
    let tls = &input.tls;
    if tls.mode == DevelopmentTlsMode::Allow
        && [&tls.root_cert_path, &tls.server_name]
            .iter()
            .any(|value| value.as_deref().is_some_and(|s| !s.trim().is_empty()))
    {
        return Err(UriError::ConflictingAllowOptions);
    }
    let options = &input.driver_options;
    let mut uri = String::from("postgres://");
    if !input.user.is_empty() {
        encode_component(&input.user, &mut uri);
        uri.push('@');
    }
    append_endpoint(&mut uri, host, port);
    if let Some(value) = &options.alternate_hosts {
        for (host, port) in crate::postgres::connect_spec::alternates(value, port)
            .map_err(|_| UriError::UnsupportedHost)?
        {
            uri.push(',');
            append_endpoint(&mut uri, host, port);
        }
    }
    if !input.database.is_empty() {
        uri.push('/');
        encode_component(&input.database, &mut uri);
    }
    let mut separator = '?';
    let mut option = |key: &str, value: &str| {
        uri.push(separator);
        uri.push_str(key);
        uri.push('=');
        encode_component(value, &mut uri);
        separator = '&';
    };
    if tls.mode != DevelopmentTlsMode::Prefer {
        option("sslmode", tls_name(tls.mode));
    }
    if options.gss_encryption && options.kerberos_service.is_none() {
        return Err(UriError::InvalidDriverOption);
    }
    if let Some(service) = options.kerberos_service.as_deref() {
        let expected = if options.gss_encryption {
            DevelopmentTlsMode::Disable
        } else {
            DevelopmentTlsMode::VerifyFull
        };
        if tls.mode != expected
            || host.starts_with('/')
            || !host.contains('.')
            || input.ssh_tunnel.is_some()
            || options.alternate_hosts.is_some()
            || options.passfile.is_some()
            || service.is_empty()
        {
            return Err(UriError::InvalidDriverOption);
        }
        option(
            "gssencmode",
            if options.gss_encryption {
                "require"
            } else {
                "disable"
            },
        );
        option("require_auth", "gss");
        option("krbsrvname", service);
        option("gssdelegation", "0");
    }
    crate::postgres::connect_spec::validate_routing(
        options.target_session_attrs.as_deref(),
        options.load_balance_hosts.as_deref(),
    )
    .map_err(|_| UriError::InvalidDriverOption)?;
    if let Some(target) = options.target_session_attrs.as_deref() {
        option("target_session_attrs", target);
    }
    if let Some(balance) = options.load_balance_hosts.as_deref() {
        option("load_balance_hosts", balance);
    }
    validate_negotiation(options.ssl_negotiation.as_deref(), Some(tls.mode))?;
    if let Some(choice) = &options.ssl_negotiation {
        option("sslnegotiation", choice);
    }
    let min = options.ssl_min_protocol_version.as_deref();
    let max = options
        .ssl_max_protocol_version
        .as_deref()
        .filter(|s| !s.is_empty());
    validate_protocol_versions(min, max, Some(tls.mode))?;
    if let Some(value) = min {
        option("ssl_min_protocol_version", value);
    }
    if let Some(value) = max {
        option("ssl_max_protocol_version", value);
    }
    if let Some(binding) = options.channel_binding.as_deref() {
        if !matches!(binding, "disable" | "prefer" | "require")
            || (binding == "require"
                && matches!(
                    tls.mode,
                    DevelopmentTlsMode::Disable | DevelopmentTlsMode::Allow
                ))
        {
            return Err(UriError::InvalidChannelBinding);
        }
        option("channel_binding", binding);
    }
    if let Some(name) = &options.application_name {
        if name.len() > 63 || !name.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(UriError::InvalidDriverOption);
        }
        option("application_name", name);
    }
    let seconds = options
        .connect_timeout_ms
        .filter(|ms| *ms > 0 && ms.is_multiple_of(1000))
        .map(|ms| ms / 1000);
    if let Some(seconds) = seconds {
        option("connect_timeout", &seconds.to_string());
    }
    crate::postgres::connect_spec::validate_keepalives(
        options.keepalives,
        options.keepalive_seconds,
        options.keepalive_interval_seconds,
        options.keepalive_count,
    )
    .map_err(|_| UriError::InvalidDriverOption)?;
    if let Some(active) = options.keepalives {
        option("keepalives", if active { "1" } else { "0" });
    }
    if let Some(interval) = options.keepalive_interval_seconds {
        option("keepalives_interval", &interval.to_string());
    }
    if let Some(count) = options.keepalive_count {
        option("keepalives_count", &count.to_string());
    }
    if let Some(seconds) = options.keepalive_seconds.filter(|s| *s > 0) {
        option("keepalives_idle", &seconds.to_string());
    }
    if uri.len() > MAX_EXPORT_URI_BYTES {
        return Err(UriError::TooLarge);
    }
    Ok(ExportedPostgresUri {
        uri,
        omissions: UriOmissions {
            tls_files: [
                &tls.root_cert_path,
                &tls.client_cert_path,
                &tls.client_key_path,
            ]
            .iter()
            .any(|path| path.as_ref().is_some_and(|path| !path.is_empty())),
            tls_server_name: tls
                .server_name
                .as_ref()
                .is_some_and(|name| !name.is_empty()),
            driver_options: options.passfile.is_some()
                || options.time_zone.is_some()
                || options.lock_timeout_ms.is_some()
                || options.statement_timeout_ms.is_some()
                || options.idle_in_transaction_timeout_ms.is_some()
                || (options.connect_timeout_ms.is_some() && seconds.is_none())
                || options.keepalive_seconds == Some(0)
                || options
                    .default_role
                    .as_ref()
                    .is_some_and(|role| !role.is_empty())
                || options
                    .default_search_path
                    .as_ref()
                    .is_some_and(|path| !path.is_empty()),
        },
    })
}

fn validate_protocol_versions(
    min: Option<&str>,
    max: Option<&str>,
    mode: Option<DevelopmentTlsMode>,
) -> Result<(), UriError> {
    use DevelopmentTlsMode::*;
    let mode = match mode {
        Some(Require) => crate::PgTlsMode::Require,
        Some(VerifyCa) => crate::PgTlsMode::VerifyCa,
        Some(VerifyFull) => crate::PgTlsMode::VerifyFull,
        Some(Disable) => crate::PgTlsMode::Disable,
        Some(Allow) => crate::PgTlsMode::Allow,
        Some(Prefer) | None => crate::PgTlsMode::Prefer,
    };
    crate::postgres::connect_spec::validate_protocol_versions(min, max, mode)
        .map_err(|_| UriError::InvalidProtocolVersion)
}

fn validate_negotiation(
    value: Option<&str>,
    mode: Option<DevelopmentTlsMode>,
) -> Result<(), UriError> {
    use DevelopmentTlsMode::{Require, VerifyCa, VerifyFull};
    match value {
        None | Some("postgres") => Ok(()),
        Some("direct") if matches!(mode, Some(Require | VerifyCa | VerifyFull)) => Ok(()),
        _ => Err(UriError::InvalidDriverOption),
    }
}

struct Endpoints {
    host: String,
    port: u16,
    alternate_hosts: Option<String>,
}

fn parse_port(value: &str) -> Result<u16, UriError> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0 && value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or(UriError::InvalidPort)
}

/// A single port applies to every host. In a list, empty entries use 5432.
fn port_list(count: usize, ports: Option<&str>) -> Result<impl Iterator<Item = &str>, UriError> {
    let ports = ports.unwrap_or("");
    let port_count = ports.split(',').count();
    if count > 9 || (port_count != 1 && port_count != count) {
        return Err(UriError::InvalidDriverOption);
    }
    Ok(ports.split(',').map(str::trim).cycle())
}

/// Service files and host=/port= query parameters share libpq's list form.
fn parse_host_list(hosts: &str, ports: Option<&str>) -> Result<Endpoints, UriError> {
    let ports = port_list(hosts.split(',').count(), ports)?;
    collect_endpoints(
        hosts
            .split(',')
            .map(str::trim)
            .zip(ports)
            .map(|(name, port)| {
                let port = if port.is_empty() {
                    5432
                } else {
                    parse_port(port)?
                };
                Ok((name.to_owned(), port))
            }),
    )
}

fn parse_authorities(authority: &str, query_port: Option<&str>) -> Result<Endpoints, UriError> {
    let ports = port_list(authority.split(',').count(), query_port)?;
    collect_endpoints(
        authority
            .split(',')
            .zip(ports)
            .map(|(item, port)| parse_authority(item, query_port.map(|_| port))),
    )
}

fn collect_endpoints(
    mut endpoints: impl Iterator<Item = Result<(String, u16), UriError>>,
) -> Result<Endpoints, UriError> {
    let (host, port) = endpoints.next().ok_or(UriError::MissingHost)??;
    if host.starts_with('/') {
        crate::postgres::connect_spec::socket_path(&host, port)
            .map_err(|_| UriError::UnsupportedHost)?;
    } else {
        validate_host(&host)?;
    }
    let mut alternates = String::new();
    for endpoint in endpoints {
        let (alternate, port) = endpoint?;
        if host.starts_with('/') {
            return Err(UriError::UnsupportedHost);
        }
        validate_host(&alternate)?;
        if !alternates.is_empty() {
            alternates.push(',');
        }
        append_endpoint(&mut alternates, &alternate, port);
    }
    let alternate_hosts = (!alternates.is_empty()).then_some(alternates);
    if let Some(value) = &alternate_hosts {
        crate::postgres::connect_spec::alternates(value, port)
            .map_err(|_| UriError::UnsupportedHost)?;
    }
    Ok(Endpoints {
        host,
        port,
        alternate_hosts,
    })
}

fn parse_authority(value: &str, query_port: Option<&str>) -> Result<(String, u16), UriError> {
    if value.is_empty() {
        return Err(UriError::MissingHost);
    }
    let (host, port) = if let Some(bracketed) = value.strip_prefix('[') {
        let (host, suffix) = bracketed.split_once(']').ok_or(UriError::UnsupportedHost)?;
        host.parse::<Ipv6Addr>()
            .map_err(|_| UriError::UnsupportedHost)?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or(UriError::UnsupportedHost)?)
        };
        (host, port)
    } else {
        match value.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (value, None),
        }
    };
    if port.is_some() && query_port.is_some() {
        return Err(UriError::InvalidDriverOption);
    }
    let port = match (port, query_port) {
        (Some(explicit), _) => parse_port(&decode_component(explicit)?)?,
        (_, Some(query)) if !query.is_empty() => parse_port(query)?,
        _ => 5432,
    };
    Ok((decode_component(host)?, port))
}

fn validate_host(host: &str) -> Result<(), UriError> {
    if host.is_empty() {
        return Err(UriError::MissingHost);
    }
    check_field(host)?;
    if host.contains(':') {
        host.parse::<Ipv6Addr>()
            .map_err(|_| UriError::UnsupportedHost)?;
    } else if host
        .chars()
        .any(|ch| ch.is_whitespace() || "%/\\@?#[],<>^|".contains(ch))
    {
        return Err(UriError::UnsupportedHost);
    }
    Ok(())
}

fn check_field(value: &str) -> Result<(), UriError> {
    if value.len() > MAX_FIELD_BYTES {
        return Err(UriError::FieldTooLong);
    }
    reject_controls(value)
}

fn reject_controls(value: &str) -> Result<(), UriError> {
    if value.chars().any(char::is_control) {
        Err(UriError::InvalidCharacter)
    } else {
        Ok(())
    }
}

pub(super) fn decode_component(input: &str) -> Result<String, UriError> {
    let mut decoded = Vec::with_capacity(input.len());
    let mut bytes = input.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes
                .next()
                .and_then(hex)
                .ok_or(UriError::InvalidEncoding)?;
            let low = bytes
                .next()
                .and_then(hex)
                .ok_or(UriError::InvalidEncoding)?;
            decoded.push(high * 16 + low);
        } else {
            decoded.push(byte);
        }
    }
    let decoded = String::from_utf8(decoded).map_err(|_| UriError::InvalidEncoding)?;
    reject_controls(&decoded)?;
    Ok(decoded)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn unescaped(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte)
}

fn encode_component(value: &str, output: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if unescaped(byte) {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte / 16)]));
            output.push(char::from(HEX[usize::from(byte % 16)]));
        }
    }
}

fn parse_tls(value: &str) -> Option<DevelopmentTlsMode> {
    Some(match value {
        "disable" => DevelopmentTlsMode::Disable,
        "allow" => DevelopmentTlsMode::Allow,
        "prefer" => DevelopmentTlsMode::Prefer,
        "require" => DevelopmentTlsMode::Require,
        "verify-ca" => DevelopmentTlsMode::VerifyCa,
        "verify-full" => DevelopmentTlsMode::VerifyFull,
        _ => return None,
    })
}

fn tls_name(mode: DevelopmentTlsMode) -> &'static str {
    match mode {
        DevelopmentTlsMode::Disable => "disable",
        DevelopmentTlsMode::Allow => "allow",
        DevelopmentTlsMode::Prefer => "prefer",
        DevelopmentTlsMode::Require => "require",
        DevelopmentTlsMode::VerifyCa => "verify-ca",
        DevelopmentTlsMode::VerifyFull => "verify-full",
    }
}

#[cfg(test)]
mod tests;
