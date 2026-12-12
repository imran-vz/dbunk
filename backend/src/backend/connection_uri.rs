//! Bounded PostgreSQL prefill and secret-free URI export. Only the explicit
//! service file reader performs I/O. Neither import opens a network connection.

mod service;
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
    /// Absent and explicitly empty URI passwords leave a typed password alone.
    pub password: Option<String>,
    /// None preserves the form's current TLS mode.
    pub tls_mode: Option<DevelopmentTlsMode>,
    pub alternate_hosts: Option<String>,
    pub channel_binding: Option<String>,
    pub application_name: Option<String>,
    pub connect_timeout_ms: Option<u32>,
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
    InvalidDriverOption,
    InvalidChannelBinding,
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
                "Use hostnames or IP addresses, with brackets around IPv6 addresses"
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
                "Unsupported sslmode. Use disable, prefer, require, verify-ca or verify-full"
            }
            Self::InvalidDriverOption => "Invalid or conflicting PostgreSQL URI driver settings",
            Self::InvalidChannelBinding => {
                "Use channel_binding=disable, prefer or require. Required channel binding needs TLS"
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
    let mut endpoints = host_port.split(',');
    let primary = endpoints.next().ok_or(UriError::MissingHost)?;
    let (host, port) = parse_authority(primary)?;
    let mut alternates = String::new();
    for endpoint in endpoints {
        let (host, port) = parse_authority(endpoint)?;
        if !alternates.is_empty() {
            alternates.push(',');
        }
        append_endpoint(&mut alternates, host, port);
    }
    let alternate_hosts = (!alternates.is_empty()).then_some(alternates);
    if let Some(value) = &alternate_hosts {
        crate::postgres::connect_spec::alternates(value, port)
            .map_err(|_| UriError::UnsupportedHost)?;
    }
    // URL accepts only one authority host. Parse userinfo and the query
    // against the primary, preserving the original raw database path.
    let prefix = &authority[..authority.len() - host_port.len()];
    let url = reqwest::Url::parse(&format!("{scheme}://{prefix}{primary}/{path}?{query}"))
        .map_err(|_| UriError::Malformed)?;
    // Non-special URL hosts can be percent-encoded by the parser. Decode its
    // representation only to check equivalence; retain the selected host.
    if !host.contains(':')
        && decode_component(url.host_str().ok_or(UriError::MissingHost)?)? != host
    {
        return Err(UriError::UnsupportedHost);
    }
    let user = decode_component(url.username())?;
    let database = decode_component(path)?;
    check_field(&user)?;
    check_field(&database)?;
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
    let mut first_sslmode = None;
    let mut channel_binding = None;
    let mut application_name = None;
    let mut connect_timeout_ms = None;
    let mut ignored_params = Vec::new();
    for (name, value) in url.query_pairs() {
        if name.len() > MAX_QUERY_KEY_BYTES {
            return Err(UriError::QueryKeyTooLong);
        }
        if name == "sslmode" {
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
            "channel_binding" => {
                if !matches!(value.as_ref(), "disable" | "prefer" | "require") {
                    return Err(UriError::InvalidChannelBinding);
                }
                set_unique(&mut channel_binding, value.into_owned())?;
                continue;
            }
            "application_name" => {
                if value.len() > 63 || !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
                    return Err(UriError::InvalidDriverOption);
                }
                set_unique(&mut application_name, value.into_owned())?;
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
    let tls_mode = first_sslmode
        .as_deref()
        .map(|mode| parse_tls(mode).ok_or(UriError::UnsupportedTlsMode))
        .transpose()?;
    if tls_mode == Some(DevelopmentTlsMode::Disable)
        && channel_binding.as_deref() == Some("require")
    {
        return Err(UriError::InvalidChannelBinding);
    }
    Ok(ParsedPostgresUri {
        alternate_hosts,
        channel_binding,
        application_name,
        connect_timeout_ms,
        host: host.into(),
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
    if host.contains(':') {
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
    validate_host(host)?;
    let port = if input.port == 0 { 5432 } else { input.port };
    let tls = &input.tls;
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
    if let Some(binding) = options.channel_binding.as_deref() {
        if !matches!(binding, "disable" | "prefer" | "require")
            || (binding == "require" && tls.mode == DevelopmentTlsMode::Disable)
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
            driver_options: options.time_zone.is_some()
                || options.lock_timeout_ms.is_some()
                || options.statement_timeout_ms.is_some()
                || options.idle_in_transaction_timeout_ms.is_some()
                || (options.connect_timeout_ms.is_some() && seconds.is_none())
                || options.keepalive_seconds.is_some()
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

fn parse_authority(value: &str) -> Result<(&str, u16), UriError> {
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
    validate_host(host)?;
    let port = match port {
        Some(port) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or(UriError::InvalidPort)?,
        Some(_) => return Err(UriError::InvalidPort),
        None => 5432,
    };
    Ok((host, port))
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

fn decode_component(input: &str) -> Result<String, UriError> {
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
        DevelopmentTlsMode::Prefer => "prefer",
        DevelopmentTlsMode::Require => "require",
        DevelopmentTlsMode::VerifyCa => "verify-ca",
        DevelopmentTlsMode::VerifyFull => "verify-full",
    }
}

#[cfg(test)]
mod tests;
