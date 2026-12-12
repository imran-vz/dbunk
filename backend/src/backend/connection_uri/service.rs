//! Explicit pg_service.conf prefill. Read only the selected file and section,
//! never follow includes, consult passfiles or perform service discovery.

use super::{
    parse_host_list, parse_tls, validate_host, Endpoints, MAX_FIELD_BYTES, MAX_PASSWORD_BYTES,
};
use crate::backend::{DevelopmentDriverOptions, DevelopmentTlsMode, DevelopmentTlsOptions};
use std::{collections::HashMap, fmt, net::IpAddr, path::Path};

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 8192;

pub struct ParsedPostgresService {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    /// Only an inline password from this section. Never populate from the
    /// environment or an existing credential associated with another host.
    pub password: Option<String>,
    pub tls: DevelopmentTlsOptions,
    /// No explicit TLS preference. A form may retain stricter verification.
    pub tls_defaulted: bool,
    pub driver_options: DevelopmentDriverOptions,
    /// A JDBC or startup setting can strengthen the native read-only policy.
    pub read_only: bool,
}

impl fmt::Debug for ParsedPostgresService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedPostgresService")
            .finish_non_exhaustive()
    }
}

/// Synchronous, for the host's blocking executor. Reject symlinks on Unix,
/// devices and oversized files using the same opened-file guard as native TLS.
pub fn read_postgres_service(path: &Path, service: &str) -> Result<ParsedPostgresService, String> {
    parse_postgres_service(&read_text(path)?, service)
}

pub(super) fn read_text(path: &Path) -> Result<String, String> {
    let bytes = crate::postgres::tls::native::read_regular(path)
        .map_err(|_| "Choose a readable regular service file of at most 1 MiB")?;
    String::from_utf8(bytes).map_err(|_| "Service file must be UTF-8".into())
}

/// INI section names are case sensitive. Values are literal text after the
/// first '='. In particular '#' only starts a comment at the start of a line.
pub(super) fn section<'a>(
    text: &'a str,
    service: &str,
) -> Result<HashMap<&'a str, &'a str>, String> {
    if text.len() > MAX_FILE_BYTES {
        return Err("Service file exceeds 1 MiB".into());
    }
    if service.trim().is_empty()
        || service.len() > MAX_FIELD_BYTES
        || service.contains(['[', ']'])
        || service.chars().any(char::is_control)
    {
        return Err("Enter a service name of up to 256 bytes".into());
    }
    let mut values = HashMap::new();
    let mut selected = false;
    let mut found = false;
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let number = index + 1;
        if line.len() > MAX_LINE_BYTES || line.contains('\0') {
            return Err(format!("Invalid or oversized service file line {number}"));
        }
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let name = header
                .strip_suffix(']')
                .filter(|name| !name.contains(['[', ']']))
                .ok_or_else(|| format!("Invalid service header on line {number}"))?;
            selected = name == service;
            if selected && found {
                return Err("The chosen service occurs more than once".into());
            }
            found |= selected;
            continue;
        }
        if !selected {
            continue;
        }
        let (key, raw) = line
            .split_once('=')
            .ok_or_else(|| format!("Expected key=value on service file line {number}"))?;
        let key = key.trim_ascii_end();
        let value = if key == "password" {
            raw
        } else {
            raw.trim_ascii_start()
        };
        if value.chars().any(char::is_control) {
            return Err(format!("Control character on service file line {number}"));
        }
        check_option(key, value).map_err(|reason| format!("{reason} (line {number})"))?;
        if values.insert(key, value).is_some() {
            return Err(format!("Duplicate service setting on line {number}"));
        }
    }
    if !found {
        return Err("Named service not found in the selected file".into());
    }
    Ok(values)
}

// Never echo a pasted option name or value. Unknown keys may contain secrets.
pub(super) fn check_option(key: &str, value: &str) -> Result<(), &'static str> {
    match (key, value) {
        (
            "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "passfile"
            | "sslmode"
            | "requiressl"
            | "sslrootcert"
            | "sslcert"
            | "sslkey"
            | "krbsrvname"
            | "require_auth"
            | "target_session_attrs"
            | "load_balance_hosts"
            | "channel_binding"
            | "application_name"
            | "fallback_application_name"
            | "connect_timeout"
            | "keepalives_idle"
            | "keepalives_count"
            | "keepalives_interval"
            | "keepalives"
            | "options",
            _,
        ) => Ok(()),
        ("ssl_min_protocol_version", "TLSv1.2" | "TLSv1.3")
        | ("ssl_max_protocol_version", "" | "TLSv1.2" | "TLSv1.3") => Ok(()),
        ("ssl_min_protocol_version" | "ssl_max_protocol_version", _) => {
            Err("Use TLSv1.2 or TLSv1.3 for PostgreSQL TLS versions")
        }
        // These settings already match the native driver.
        ("sslnegotiation", "postgres" | "direct")
        | ("sslsni", "1")
        | ("gssencmode", "disable" | "require")
        | ("gssdelegation", "0")
        | ("gsslib", "gssapi")
        | ("sslcompression", "0")
        | ("sslcertmode", "allow" | "disable")
        | ("replication", "0" | "false" | "off" | "no") => Ok(()),
        ("client_encoding", name)
            if name.eq_ignore_ascii_case("UTF8") || name.eq_ignore_ascii_case("UTF-8") =>
        {
            Ok(())
        }
        ("service" | "servicefile" | "sslpassword", _) => {
            Err("External credentials and nested services are unsupported")
        }
        _ if [
            "ssl",
            "gss",
            "require_auth",
            "kerberos",
            "krb",
            "oauth",
            "socket",
        ]
        .into_iter()
        .any(|prefix| key.starts_with(prefix)) =>
        {
            Err("Unsupported PostgreSQL TLS, authentication or socket option")
        }
        _ => Err("Unsupported PostgreSQL connection option. Check the pasted settings"),
    }
}

fn certificate_path(value: Option<&str>) -> Result<Option<String>, String> {
    value
        .map(|path| {
            if path.len() > 4096 || path.trim() != path || !Path::new(path).is_absolute() {
                return Err("Use absolute TLS file paths of up to 4096 bytes".into());
            }
            Ok(path.to_owned())
        })
        .transpose()
}

fn transport(values: &HashMap<&str, &str>) -> Result<DevelopmentTlsOptions, String> {
    use DevelopmentTlsMode::*;
    let root = values.get("sslrootcert").copied();
    let legacy = match values.get("requiressl").copied() {
        Some("1") => Some(Require),
        Some("0") => Some(Prefer),
        Some(_) => return Err("Use 0 or 1 for requiressl".into()),
        None => None,
    };
    let mut mode = match values.get("sslmode") {
        Some(name) => parse_tls(name).ok_or("Unsupported PostgreSQL sslmode")?,
        None if values.get("gssencmode") == Some(&"require") => Disable,
        None if root == Some("system") => VerifyFull,
        None => legacy.unwrap_or(Prefer),
    };
    if legacy.is_some_and(|requested| requested != mode) {
        return Err("Conflicting PostgreSQL sslmode and requiressl settings".into());
    }
    let root_cert_path = match root {
        Some("system") if mode != VerifyFull => {
            return Err("sslrootcert=system requires verify-full".into())
        }
        Some("system") => None,
        Some(_) if matches!(mode, Disable | Allow | Prefer) => {
            return Err(
                "Choose require, verify-ca or verify-full with an explicit root certificate".into(),
            )
        }
        path => certificate_path(path)?,
    };
    // libpq's require verifies the chain when a root file is supplied.
    if mode == Require && root_cert_path.is_some() {
        mode = VerifyCa;
    }
    let client_cert_path = certificate_path(values.get("sslcert").copied())?;
    let client_key_path = certificate_path(values.get("sslkey").copied())?;
    if client_cert_path.is_some() != client_key_path.is_some() {
        return Err("Specify both sslcert and sslkey".into());
    }
    if values.get("sslcertmode") == Some(&"disable") && client_cert_path.is_some() {
        return Err("Remove sslcert and sslkey when sslcertmode is disabled".into());
    }
    if mode == Disable && client_cert_path.is_some() {
        return Err("Enable TLS to use client certificates".into());
    }
    Ok(DevelopmentTlsOptions {
        mode,
        root_cert_path,
        client_cert_path,
        client_key_path,
        server_name: None,
    })
}

fn seconds(value: &str) -> Result<u32, String> {
    value
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "Timeout and keepalive settings must be positive whole seconds".into())
}

/// Parse a named service without reading any files. A missing login or
/// database stays empty for the user to supply before connecting.
pub fn parse_postgres_service(
    contents: &str,
    service: &str,
) -> Result<ParsedPostgresService, String> {
    parse_options(&section(contents, service)?)
}

/// The native driver can use the original name of each peer or one TLS
/// identity shared by all of them. It cannot pair unrelated names and IPs.
fn bind_addresses(
    tls: &mut DevelopmentTlsOptions,
    names: &str,
    addresses: &str,
) -> Result<(), String> {
    let mut hosts = names.split(',').map(str::trim);
    let host = hosts.next().unwrap_or_default();
    validate_host(host).map_err(|_| "Invalid PostgreSQL TLS hostname")?;
    if names.split(',').count() != addresses.split(',').count() {
        return Err("Supply one host for every PostgreSQL hostaddr".into());
    }
    if names
        .split(',')
        .map(str::trim)
        .eq(addresses.split(',').map(str::trim))
    {
        return Ok(());
    }
    if hosts.any(|other| other != host) {
        return Err(
            "PostgreSQL hostaddr lists require the same TLS hostname for each address".into(),
        );
    }
    match tls.mode {
        DevelopmentTlsMode::Allow => {
            return Err(super::UriError::ConflictingAllowOptions.to_string())
        }
        DevelopmentTlsMode::Disable => {}
        _ => tls.server_name = Some(host.into()),
    }
    Ok(())
}

/// Never turn an authentication requirement into a preference. A required
/// binding forces SCRAM-SHA-256-PLUS, including on a routed connection.
fn authentication(
    parsed: &ParsedPostgresService,
    values: &HashMap<&str, &str>,
) -> Result<Option<String>, String> {
    let service = values.get("krbsrvname").copied();
    let encrypted = parsed.driver_options.gss_encryption;
    let required = values
        .get("require_auth")
        .copied()
        .or(encrypted.then_some("gss"));
    if encrypted && required != Some("gss") {
        return Err("GSS encryption cannot be combined with another authentication method".into());
    }
    if service.is_some() && required != Some("gss") {
        return Err("Specify require_auth=gss to import a Kerberos service name".into());
    }
    match required {
        None => return Ok(None),
        Some("scram-sha-256")
            if parsed.driver_options.channel_binding.as_deref() == Some("require") =>
        {
            return Ok(None)
        }
        Some("scram-sha-256") => {
            return Err("Importing require_auth=scram-sha-256 needs channel_binding=require".into())
        }
        Some("gss") => {}
        _ => return Err("Unsupported PostgreSQL require_auth setting".into()),
    }
    let service = service.unwrap_or("postgres").to_owned();
    crate::postgres::connect_spec::validate_driver_options(&crate::PgDriverOptions {
        kerberos_service: Some(service.clone()),
        gss_encryption: encrypted,
        passfile: parsed.driver_options.passfile.clone(),
        alternate_hosts: parsed.driver_options.alternate_hosts.clone(),
        channel_binding: parsed.driver_options.channel_binding.clone(),
        ..Default::default()
    })?;
    let host = parsed.host.as_str();
    let expected = if encrypted {
        DevelopmentTlsMode::Disable
    } else {
        DevelopmentTlsMode::VerifyFull
    };
    if parsed.tls.mode != expected
        || values.contains_key("hostaddr")
        || !host.contains('.')
        || host.ends_with('.')
        || host.contains('_')
        || !matches!(
            rustls_pki_types::ServerName::try_from(host),
            Ok(rustls_pki_types::ServerName::DnsName(_))
        )
    {
        return Err("Kerberos needs one fully qualified DNS name without hostaddr. Use verify-full for TLS or disable TLS for GSS encryption".into());
    }
    if parsed.user.trim().is_empty()
        || parsed.password.is_some()
        || parsed.tls.client_cert_path.is_some()
    {
        return Err(
            "PostgreSQL Kerberos needs a username without a password or client certificate".into(),
        );
    }
    Ok(Some(service))
}

pub(super) fn parse_options(values: &HashMap<&str, &str>) -> Result<ParsedPostgresService, String> {
    let get = |key: &str| values.get(key).copied();
    let mut tls = transport(values)?;
    let hosts = get("host");
    let addresses = get("hostaddr");
    if let (Some(host), Some(addr)) = (hosts, addresses) {
        bind_addresses(&mut tls, host, addr)?;
    }
    let endpoints = addresses
        .or(hosts)
        .ok_or("Specify a PostgreSQL host or hostaddr")?;
    if addresses.is_some()
        && endpoints
            .split(',')
            .any(|name| name.trim().parse::<IpAddr>().is_err())
    {
        return Err("hostaddr must contain numeric IP addresses".into());
    }
    let Endpoints {
        host,
        port,
        alternate_hosts,
    } = parse_host_list(endpoints, get("port")).map_err(|error| error.to_string())?;
    if host.starts_with('/') {
        if get("load_balance_hosts") == Some("random") {
            return Err("Random PostgreSQL host order requires a direct TCP connection".into());
        }
        if ((get("sslmode").is_some() || get("requiressl").is_some())
            && tls.mode != DevelopmentTlsMode::Disable)
            || get("sslrootcert").is_some()
            || tls.client_cert_path.is_some()
        {
            return Err("PostgreSQL Unix sockets require SSL mode Disable and no TLS files".into());
        }
        tls.mode = DevelopmentTlsMode::Disable;
    }
    let target_session_attrs = get("target_session_attrs");
    let load_balance_hosts = get("load_balance_hosts");
    crate::postgres::connect_spec::validate_routing(target_session_attrs, load_balance_hosts)?;
    let ssl_negotiation = get("sslnegotiation");
    super::validate_negotiation(ssl_negotiation, Some(tls.mode))
        .map_err(|_| "Direct TLS needs sslmode=require, verify-ca or verify-full")?;
    let ssl_min_protocol_version = get("ssl_min_protocol_version");
    let ssl_max_protocol_version = get("ssl_max_protocol_version").filter(|s| !s.is_empty());
    super::validate_protocol_versions(
        ssl_min_protocol_version,
        ssl_max_protocol_version,
        Some(tls.mode),
    )
    .map_err(|error| error.to_string())?;
    let channel_binding = get("channel_binding");
    if !matches!(
        channel_binding,
        None | Some("disable" | "prefer" | "require")
    ) || (channel_binding == Some("require")
        && matches!(
            tls.mode,
            DevelopmentTlsMode::Disable | DevelopmentTlsMode::Allow
        ))
    {
        return Err(
            "Use disable, prefer or require for channel_binding. Required binding needs a TLS-first mode".into(),
        );
    }
    let application_name = get("application_name").or_else(|| get("fallback_application_name"));
    if application_name
        .is_some_and(|s| s.len() > 63 || !s.bytes().all(|b| (b' '..=b'~').contains(&b)))
    {
        return Err("Application name must fit 63 printable ASCII characters".into());
    }
    let user = get("user").unwrap_or_default();
    let database = get("dbname").unwrap_or_default();
    if user.len() > MAX_FIELD_BYTES || database.len() > MAX_FIELD_BYTES {
        return Err("PostgreSQL user and database must each fit 256 bytes".into());
    }
    let password = get("password").filter(|v| !v.is_empty());
    let passfile = get("passfile");
    if let Some(path) = passfile {
        // Import a path only. File access follows explicit approval in the
        // connection form and never happens while parsing pasted text.
        crate::postgres::connect_spec::validate_passfile_path(path)?;
        if password.is_some() {
            return Err("Choose either a PostgreSQL password file or an inline password".into());
        }
        if user.trim().is_empty() || database.trim().is_empty() {
            return Err("Specify a user and database with the PostgreSQL password file".into());
        }
        if hosts.is_some() && addresses.is_some() {
            return Err("Use either host or hostaddr with a PostgreSQL password file".into());
        }
    }
    if password.is_some_and(|s| s.len() > MAX_PASSWORD_BYTES) {
        return Err("PostgreSQL password exceeds 4096 bytes".into());
    }
    let connect_timeout_ms = get("connect_timeout")
        .map(|value| {
            seconds(value)?
                .checked_mul(1000)
                .ok_or_else(|| "PostgreSQL timeout is too large".to_string())
        })
        .transpose()?;
    let keepalives = match get("keepalives") {
        None => None,
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => return Err("Use 0 or 1 for keepalives".into()),
    };
    let keepalive_seconds = get("keepalives_idle").map(seconds).transpose()?;
    let keepalive_interval_seconds = get("keepalives_interval").map(seconds).transpose()?;
    let keepalive_count = get("keepalives_count")
        .map(str::parse::<u32>)
        .transpose()
        .map_err(|_| "Use a whole number for keepalives_count")?;
    crate::postgres::connect_spec::validate_keepalives(
        keepalives,
        keepalive_seconds,
        keepalive_interval_seconds,
        keepalive_count,
    )?;
    let mut parsed = ParsedPostgresService {
        tls_defaulted: get("sslmode").is_none()
            && get("requiressl").is_none()
            && tls.mode == DevelopmentTlsMode::Prefer,
        host,
        port,
        user: user.into(),
        database: database.into(),
        password: password.map(str::to_owned),
        tls,
        read_only: false,
        driver_options: DevelopmentDriverOptions {
            passfile: passfile.map(str::to_owned),
            gss_encryption: get("gssencmode") == Some("require"),
            alternate_hosts,
            target_session_attrs: target_session_attrs.map(str::to_owned),
            load_balance_hosts: load_balance_hosts.map(str::to_owned),
            channel_binding: channel_binding.map(str::to_owned),
            ssl_negotiation: ssl_negotiation.map(str::to_owned),
            ssl_min_protocol_version: ssl_min_protocol_version.map(str::to_owned),
            ssl_max_protocol_version: ssl_max_protocol_version.map(str::to_owned),
            application_name: get("application_name").map(str::to_owned),
            connect_timeout_ms,
            keepalives,
            keepalive_seconds,
            keepalive_interval_seconds,
            keepalive_count,
            ..Default::default()
        },
    };
    parsed.driver_options.kerberos_service = authentication(&parsed, values)?;
    if let Some(options) = get("options") {
        session_options(options, &mut parsed)?;
    }
    if parsed.driver_options.application_name.is_none() {
        parsed.driver_options.application_name = application_name.map(str::to_owned);
    }
    Ok(parsed)
}

const INVALID_FLAGS: &str = "Use only supported PostgreSQL -c name=value or --name=value settings";
const INVALID_TIME: &str = "Use an exact PostgreSQL timeout between 0 and 2147483647 milliseconds";

/// Accept only whole milliseconds, independently of input units. Reject
/// ambiguous octal notation and any fractional rounding or overflow.
fn milliseconds(value: &str) -> Result<u32, String> {
    let split = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let factor: u64 = match unit.trim_ascii_start() {
        "us" => 1,
        "ms" | "" => 1000,
        "s" => 1_000_000,
        "min" => 60_000_000,
        "h" => 3_600_000_000,
        "d" => 86_400_000_000,
        _ => return Err(INVALID_TIME.into()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty()
        || (whole.len() > 1 && whole.starts_with('0'))
        || number.ends_with('.')
        || fraction.len() > 9
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(INVALID_TIME.into());
    }
    let scale = 1000 * 10u128.pow(fraction.len() as u32);
    let micros = format!("{whole}{fraction}")
        .parse::<u128>()
        .ok()
        .and_then(|n| n.checked_mul(factor.into()))
        .ok_or(INVALID_TIME)?;
    if !micros.is_multiple_of(scale) || micros / scale > i32::MAX as u128 {
        return Err(INVALID_TIME.into());
    }
    Ok((micros / scale) as u32)
}

/// The native search-path field separates names with commas. Quoted names
/// containing a comma or leading/trailing whitespace cannot round-trip.
pub(super) fn schema_list(value: &str) -> Result<Vec<String>, String> {
    const INVALID: &str = "Use up to 64 PostgreSQL schema names without embedded commas";
    let mut names = Vec::new();
    for part in value.split(',').map(str::trim) {
        let name = if let Some(quoted) = part.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            let decoded = quoted.replace("\"\"", "\"");
            if decoded.replace('"', "\"\"") != quoted || decoded.trim() != decoded {
                return Err(INVALID.into());
            }
            decoded
        } else if part == "$user"
            || (part
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$')))
        {
            part.to_ascii_lowercase()
        } else {
            return Err(INVALID.into());
        };
        if names.len() >= 64
            || name.is_empty()
            || name.len() > 63
            || name.chars().any(char::is_control)
        {
            return Err(INVALID.into());
        }
        names.push(name);
    }
    Ok(names)
}

/// PostgreSQL splits options on whitespace with backslash escapes. This
/// is not a shell command. No pasted flags or SQL go to the server.
fn session_options(options: &str, parsed: &mut ParsedPostgresService) -> Result<(), String> {
    let mut args = Vec::new();
    let mut chars = options.chars().peekable();
    while chars.peek().is_some() {
        let mut arg = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => arg.push(chars.next().ok_or(INVALID_FLAGS)?),
                c if c.is_ascii_whitespace() => break,
                _ => arg.push(ch),
            }
        }
        if !arg.is_empty() {
            if args.len() >= 64 {
                return Err(INVALID_FLAGS.into());
            }
            args.push(arg);
        }
    }
    let driver = &mut parsed.driver_options;
    let mut args = args.iter();
    let mut seen = std::collections::HashSet::new();
    while let Some(arg) = args.next() {
        let assignment = if arg == "-c" {
            args.next().ok_or(INVALID_FLAGS)?.as_str()
        } else {
            arg.strip_prefix("-c")
                .or_else(|| arg.strip_prefix("--"))
                .ok_or(INVALID_FLAGS)?
        };
        let (key, value) = assignment.split_once('=').ok_or(INVALID_FLAGS)?;
        let key = key.replace('-', "_").to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            return Err("Duplicate PostgreSQL startup setting".into());
        }
        match key.as_str() {
            "statement_timeout" => driver.statement_timeout_ms = Some(milliseconds(value)?),
            "lock_timeout" => driver.lock_timeout_ms = Some(milliseconds(value)?),
            "idle_in_transaction_session_timeout" => {
                driver.idle_in_transaction_timeout_ms = Some(milliseconds(value)?)
            }
            "search_path" => driver.default_search_path = Some(schema_list(value)?),
            "timezone"
                if !value.is_empty()
                    && value.len() <= MAX_FIELD_BYTES
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"+-_/:.".contains(&b)) =>
            {
                driver.time_zone = Some(value.to_owned())
            }
            "application_name"
                if !value.is_empty()
                    && value.trim() == value
                    && value.len() <= 63
                    && value.bytes().all(|b| (b' '..=b'~').contains(&b)) =>
            {
                super::set_unique(&mut driver.application_name, value.to_owned())
                    .map_err(|_| "Conflicting PostgreSQL application names")?;
            }
            "default_transaction_read_only"
                if matches!(
                    value.to_ascii_lowercase().as_str(),
                    "on" | "yes" | "true" | "1"
                ) =>
            {
                parsed.read_only = true
            }
            _ => return Err("Unsupported PostgreSQL startup setting. Check the -c options".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_uses_only_the_selected_service_and_preserves_explicit_credentials() {
        let text = "\u{feff}# metadata\r\n[other]\r\npassfile=/never/read\r\n\
                    [orders]\r\nhost=db1, db2, ::1\r\nport=6000,,6543\r\n\
                    user=reader\r\ndbname=orders\r\npassword=SECRET#part=two\r\n\
                    sslmode=require\r\nsslrootcert=/local/ca.pem\r\n\
                    sslcert=/local/user.pem\r\nsslkey=/local/key.pem\r\n\
                    target_session_attrs=prefer-standby\r\nload_balance_hosts=random\r\n\
                    application_name=Data viewer\r\nchannel_binding=require\r\n\
                    connect_timeout=3\r\nkeepalives_idle=15\r\n\
                    [another]\r\npassword=wrong";
        let service = parse_postgres_service(text, "orders").unwrap();
        assert_eq!(service.password.as_deref(), Some("SECRET#part=two"));
        assert!(!format!("{service:?}").contains("SECRET"));
        assert_eq!(service.host, "db1");
        assert_eq!(service.port, 6000);
        assert_eq!(service.user, "reader");
        assert_eq!(service.database, "orders");
        assert_eq!(service.tls.mode, DevelopmentTlsMode::VerifyCa);
        assert_eq!(
            service.tls.client_key_path.as_deref(),
            Some("/local/key.pem")
        );
        let options = service.driver_options;
        assert_eq!(
            options.alternate_hosts.as_deref(),
            Some("db2:5432,[::1]:6543")
        );
        assert_eq!(options.application_name.as_deref(), Some("Data viewer"));
        assert_eq!(
            options.target_session_attrs.as_deref(),
            Some("prefer-standby")
        );
        assert_eq!(options.load_balance_hosts.as_deref(), Some("random"));
        assert_eq!(options.channel_binding.as_deref(), Some("require"));
        assert_eq!(options.connect_timeout_ms, Some(3000));
        assert_eq!(options.keepalive_seconds, Some(15));
    }

    #[test]
    fn hostaddr_connects_to_the_ip_but_keeps_the_certificate_name() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            "[prod]\nhost=db.example\nhostaddr=192.0.2.3\nsslrootcert=system",
        )
        .unwrap();
        let parsed = read_postgres_service(file.path(), "prod").unwrap();
        assert_eq!(parsed.host, "192.0.2.3");
        assert_eq!(parsed.port, 5432);
        assert_eq!(parsed.tls.server_name.as_deref(), Some("db.example"));
        assert_eq!(parsed.tls.mode, DevelopmentTlsMode::VerifyFull);
        assert!(parsed.password.is_none());
        assert!(parsed.user.is_empty());
        assert!(read_postgres_service(file.path(), "PROD").is_err());
        file.as_file().set_len((MAX_FILE_BYTES + 1) as u64).unwrap();
        assert!(read_postgres_service(file.path(), "prod").is_err());
    }

    #[test]
    fn refuses_ambiguous_sections_unsafe_directives_and_weaker_tls_without_echoing_values() {
        for invalid in [
            "[prod]\nhost=other",
            "host=other",
            "hostaddr=not-an-ip",
            "port=123,456",
            "connect_timeout=4294968",
            "service=SECRET",
            "passfile=/SECRET",
            "options=-c role=SECRET",
            "ldap://SECRET",
            "SECRET=unrecognized",
            "sslmode=unsupported",
            "sslmode=allow\nchannel_binding=require",
            "sslmode=allow\nsslrootcert=/SECRET",
            "sslmode=allow\nsslcert=/SECRET",
            "sslmode=allow\nhostaddr=192.0.2.3",
            "sslmode=disable\nchannel_binding=require",
            "sslmode=require\nsslrootcert=system",
            "sslkey=/private/key",
            "sslrootcert=relative.pem\nsslmode=verify-full",
            "target_session_attrs=invalid",
        ] {
            let text = format!("[prod]\nhost=example\npassword=SECRET\n{invalid}");
            let message = parse_postgres_service(&text, "prod").unwrap_err();
            assert!(!message.contains("SECRET"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_services_require_one_socket_directory_and_no_tls_material() {
        let text = "[local]\nhost=/var/run/postgresql\nport=5439";
        let service = parse_postgres_service(text, "local").unwrap();
        assert_eq!(service.host, "/var/run/postgresql");
        assert_eq!(service.port, 5439);
        assert_eq!(service.tls.mode, DevelopmentTlsMode::Disable);
        for suffix in [
            "sslmode=require",
            "hostaddr=127.0.0.1",
            "channel_binding=require",
            "sslrootcert=system",
        ] {
            assert!(parse_postgres_service(&format!("{text}\n{suffix}"), "local").is_err());
        }
    }
}
