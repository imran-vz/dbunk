//! Explicit pg_service.conf prefill. Read only the selected file and section,
//! never follow includes, consult passfiles or perform service discovery.

use super::{append_endpoint, parse_tls, validate_host, MAX_FIELD_BYTES, MAX_PASSWORD_BYTES};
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
    pub driver_options: DevelopmentDriverOptions,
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
    let bytes = crate::postgres::tls::native::read_regular(path)
        .map_err(|_| "Choose a readable regular service file of at most 1 MiB")?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Service file must be UTF-8")?;
    parse_postgres_service(text, service)
}

/// INI section names are case sensitive. Values are literal text after the
/// first '='. In particular '#' only starts a comment at the start of a line.
fn section<'a>(text: &'a str, service: &str) -> Result<HashMap<&'a str, &'a str>, String> {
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
        match (key, value) {
            (
                "host"
                | "hostaddr"
                | "port"
                | "dbname"
                | "user"
                | "password"
                | "sslmode"
                | "sslrootcert"
                | "sslcert"
                | "sslkey"
                | "channel_binding"
                | "application_name"
                | "fallback_application_name"
                | "connect_timeout"
                | "keepalives_idle",
                _,
            ) => {}
            // These settings already match the native driver.
            ("target_session_attrs", "any")
            | ("load_balance_hosts", "disable")
            | ("sslnegotiation", "postgres")
            | ("sslsni", "1")
            | ("gssencmode", "disable")
            | ("sslcompression", "0")
            | ("ssl_min_protocol_version", "TLSv1.2")
            | ("sslcertmode", "allow") => {}
            ("client_encoding", name)
                if name.eq_ignore_ascii_case("UTF8") || name.eq_ignore_ascii_case("UTF-8") => {}
            ("passfile" | "service" | "servicefile" | "options" | "sslpassword", _) => {
                return Err(format!("External credentials, nested services and startup options are unsupported (line {number})"));
            }
            _ => {
                return Err(format!(
                    "Unsupported PostgreSQL service setting on line {number}"
                ))
            }
        }
        if values.insert(key, value).is_some() {
            return Err(format!("Duplicate service setting on line {number}"));
        }
    }
    if !found {
        return Err("Named service not found in the selected file".into());
    }
    Ok(values)
}

fn certificate_path(value: Option<&str>) -> Result<Option<String>, String> {
    value
        .map(|path| {
            if path.len() > 4096 || !Path::new(path).is_absolute() {
                return Err("Use absolute TLS file paths of up to 4096 bytes".into());
            }
            Ok(path.to_owned())
        })
        .transpose()
}

fn transport(values: &HashMap<&str, &str>) -> Result<DevelopmentTlsOptions, String> {
    use DevelopmentTlsMode::*;
    let root = values.get("sslrootcert").copied();
    let mut mode = match values.get("sslmode") {
        Some(name) => parse_tls(name).ok_or("Unsupported PostgreSQL sslmode in service file")?,
        None if root == Some("system") => VerifyFull,
        None => Prefer,
    };
    let root_cert_path = match root {
        Some("system") if mode != VerifyFull => {
            return Err("sslrootcert=system requires verify-full".into())
        }
        Some("system") => None,
        Some(_) if matches!(mode, Disable | Prefer) => {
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
        return Err("Specify both sslcert and sslkey in the selected service".into());
    }
    if mode == Disable && client_cert_path.is_some() {
        return Err("Client certificates require TLS".into());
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
    let values = section(contents, service)?;
    let get = |key: &str| values.get(key).copied();
    let mut tls = transport(&values)?;
    let hosts = get("host");
    let addresses = get("hostaddr");
    if let (Some(host), Some(addr)) = (hosts, addresses) {
        if host.contains(',') || addr.contains(',') {
            return Err("Pair host with hostaddr for a single endpoint only".into());
        }
        validate_host(host).map_err(|_| "Invalid PostgreSQL TLS hostname")?;
        if tls.mode != DevelopmentTlsMode::Disable {
            tls.server_name = Some(host.into());
        }
    }
    let endpoints = addresses
        .or(hosts)
        .ok_or("Specify a TCP host or hostaddr in the selected service")?;
    let count = endpoints.split(',').count();
    if count > 9 {
        return Err("Use a primary PostgreSQL host and at most eight alternates".into());
    }
    let ports = get("port").unwrap_or_default();
    let port_count = ports.split(',').count();
    if port_count != 1 && port_count != count {
        return Err("Provide one port or one port per PostgreSQL host".into());
    }
    let mut ports = ports.split(',').map(str::trim).cycle();
    let mut primary = None;
    let mut alternates = String::new();
    for name in endpoints.split(',').map(str::trim) {
        if addresses.is_some() && name.parse::<IpAddr>().is_err() {
            return Err("hostaddr must contain numeric IP addresses".into());
        }
        validate_host(name).map_err(|_| "Use a TCP hostname or IP address in the service file")?;
        let port = match ports.next().unwrap_or_default() {
            "" => 5432,
            value => value
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("PostgreSQL port must be between 1 and 65535")?,
        };
        if primary.is_none() {
            primary = Some((name.to_owned(), port));
        } else {
            if !alternates.is_empty() {
                alternates.push(',');
            }
            append_endpoint(&mut alternates, name, port);
        }
    }
    let (host, port) = primary.ok_or("A PostgreSQL TCP host is required")?;
    let alternate_hosts = (!alternates.is_empty()).then_some(alternates);
    if let Some(value) = &alternate_hosts {
        crate::postgres::connect_spec::alternates(value, port)?;
    }
    let channel_binding = get("channel_binding");
    if !matches!(
        channel_binding,
        None | Some("disable" | "prefer" | "require")
    ) || (channel_binding == Some("require") && tls.mode == DevelopmentTlsMode::Disable)
    {
        return Err(
            "Use disable, prefer or require for channel_binding. Required binding needs TLS".into(),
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
        return Err("Service user and database must each fit 256 bytes".into());
    }
    let password = get("password").filter(|v| !v.is_empty());
    if password.is_some_and(|s| s.len() > MAX_PASSWORD_BYTES) {
        return Err("Service password exceeds 4096 bytes".into());
    }
    let connect_timeout_ms = get("connect_timeout")
        .map(|value| {
            seconds(value)?
                .checked_mul(1000)
                .ok_or_else(|| "Service timeout is too large".to_string())
        })
        .transpose()?;
    Ok(ParsedPostgresService {
        host,
        port,
        user: user.into(),
        database: database.into(),
        password: password.map(str::to_owned),
        tls,
        driver_options: DevelopmentDriverOptions {
            alternate_hosts,
            channel_binding: channel_binding.map(str::to_owned),
            application_name: application_name.map(str::to_owned),
            connect_timeout_ms,
            keepalive_seconds: get("keepalives_idle").map(seconds).transpose()?,
            ..Default::default()
        },
    })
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
            "sslmode=allow",
            "sslmode=disable\nchannel_binding=require",
            "sslmode=require\nsslrootcert=system",
            "sslkey=/private/key",
            "sslrootcert=relative.pem\nsslmode=verify-full",
            "target_session_attrs=read-write",
        ] {
            let text = format!("[prod]\nhost=example\npassword=SECRET\n{invalid}");
            let message = parse_postgres_service(&text, "prod").unwrap_err();
            assert!(!message.contains("SECRET"));
        }
    }
}
