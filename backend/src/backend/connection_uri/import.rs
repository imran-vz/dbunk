//! Parse clipboard text without reading any environment, service or key files.
//! A service reference stays pending until the user explicitly selects a file.
use super::{
    parse_authority, parse_postgres_uri, service, ParsedPostgresService, ParsedPostgresUri,
    MAX_FIELD_BYTES, MAX_QUERY_KEY_BYTES, MAX_QUERY_PAIRS, MAX_URI_BYTES,
};
use std::{collections::HashMap, fmt, path::Path};

const INVALID: &str = "Invalid PostgreSQL keyword/value syntax. Use single quotes around values with spaces and backslashes to escape quotes";
const CONFLICT: &str = "Conflicting values for the same PostgreSQL connection option";
const INVALID_JDBC: &str = "Invalid PostgreSQL JDBC URL or property";
const JDBC: &str = "jdbc:postgresql:";

#[derive(Debug)]
pub enum PostgresImport {
    Uri(Box<ParsedPostgresUri>),
    Settings(Box<ParsedPostgresService>),
    Service(ServiceRequest),
}

#[derive(Default)]
struct Parameters {
    values: HashMap<String, String>,
    search_path: Option<Vec<String>>,
    read_only: Option<bool>,
    jdbc_ssl: Option<bool>,
}

pub struct ServiceRequest {
    name: String,
    overrides: Parameters,
}

impl fmt::Debug for ServiceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRequest").finish_non_exhaustive()
    }
}

impl ServiceRequest {
    pub fn new(name: String) -> Result<Self, String> {
        if name.is_empty()
            || name.trim() != name
            || name.len() > MAX_FIELD_BYTES
            || name.contains(['[', ']'])
            || name.chars().any(char::is_control)
        {
            return Err("Enter a service name of up to 256 bytes".into());
        }
        Ok(Self {
            name,
            overrides: Parameters::default(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Synchronous, for the existing service file picker's blocking worker.
    pub fn read(&self, selected: &Path) -> Result<ParsedPostgresService, String> {
        self.resolve(&service::read_text(selected)?)
    }

    pub fn resolve(&self, contents: &str) -> Result<ParsedPostgresService, String> {
        let base = service::section(contents, &self.name)?;
        self.overrides.apply(base)
    }
}

impl Parameters {
    fn put(&mut self, key: &str, value: String) -> Result<(), String> {
        if key.len() > MAX_QUERY_KEY_BYTES || value.chars().any(char::is_control) {
            return Err("Invalid PostgreSQL option name or control character in a value".into());
        }
        if key != "service" {
            service::check_option(key, &value)?;
        }
        if self.values.get(key).is_some_and(|old| old != &value) {
            return Err(CONFLICT.into());
        }
        self.values.insert(key.to_owned(), value);
        Ok(())
    }

    fn apply<'a>(
        &'a self,
        mut base: HashMap<&'a str, &'a str>,
    ) -> Result<ParsedPostgresService, String> {
        // A pasted endpoint or verifier must never redirect a service's
        // password, client certificate or ticket or weaken verification.
        let local_identity = base.contains_key("passfile")
            || base.get("require_auth") == Some(&"gss")
            || base.get("gssencmode") == Some(&"require")
            || base.contains_key("krbsrvname");
        let bound_login = local_identity
            || (!base.is_empty()
                && (self.values.contains_key("passfile")
                    || self
                        .values
                        .get("gssencmode")
                        .is_some_and(|v| v == "require")
                    || self.values.get("require_auth").is_some_and(|v| v == "gss")));
        let has_identity = local_identity
            || base.contains_key("password")
            || base.contains_key("sslcert")
            || base.contains_key("sslkey");
        for (key, value) in &self.values {
            let key = key.as_str();
            let previous = base.get(key).copied();
            let security = matches!(
                key,
                "sslmode"
                    | "passfile"
                    | "sslnegotiation"
                    | "ssl_min_protocol_version"
                    | "ssl_max_protocol_version"
                    | "requiressl"
                    | "sslrootcert"
                    | "sslcert"
                    | "sslkey"
                    | "sslcertmode"
                    | "require_auth"
                    | "krbsrvname"
                    | "gssdelegation"
                    | "gsslib"
                    | "gssencmode"
                    | "channel_binding"
            );
            let destination = matches!(key, "host" | "hostaddr" | "port" | "user");
            let default_port = key == "port" && previous.is_none() && value == "5432";
            let changed = previous != Some(value.as_str()) && !default_port;
            let protected = if bound_login && (destination || matches!(key, "dbname" | "password"))
            {
                true
            } else if key == "options" {
                previous.is_some()
            } else if security {
                has_identity || previous.is_some()
            } else {
                has_identity && destination
            };
            let strengthens = previous.is_none()
                && matches!(
                    (key, value.as_str()),
                    ("sslmode", "verify-full") | ("channel_binding", "require")
                );
            if changed && protected && !strengthens {
                return Err(
                    "The pasted destination or TLS options conflict with the selected service"
                        .into(),
                );
            }
            base.insert(key, value);
        }
        let mut parsed = service::parse_options(&base)?;
        if parsed.read_only && self.read_only == Some(false) {
            return Err(CONFLICT.into());
        }
        parsed.read_only |= self.read_only.unwrap_or(false);
        if let Some(path) = &self.search_path {
            super::set_unique(&mut parsed.driver_options.default_search_path, path.clone())
                .map_err(|_| CONFLICT)?;
        }
        Ok(parsed)
    }

    fn finish(mut self) -> Result<PostgresImport, String> {
        if let Some(name) = self.values.remove("service") {
            let mut request = ServiceRequest::new(name)?;
            request.overrides = self;
            return Ok(PostgresImport::Service(request));
        }
        self.apply(HashMap::new())
            .map(|parsed| PostgresImport::Settings(Box::new(parsed)))
    }
}

pub fn parse_postgres_connection(input: &str) -> Result<PostgresImport, String> {
    if input.len() > MAX_URI_BYTES {
        return Err("PostgreSQL connection string exceeds 16 KiB".into());
    }
    if input.trim().is_empty() {
        return Err("Copy a PostgreSQL connection string first".into());
    }
    let trimmed = input.trim_matches(' ');
    if let Some(jdbc) = trimmed.strip_prefix(JDBC) {
        return parse_jdbc(jdbc)?.finish();
    }
    if trimmed
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains('='))
    {
        if let Some(options) = extended_uri(trimmed)? {
            return options.finish();
        }
        let uri = parse_postgres_uri(input).map_err(|e| e.to_string())?;
        // The lower-level URI reader also serves callers that inspect
        // omissions. A prefill must not apply an incomplete security policy.
        if uri.ignored_params.iter().any(|name| {
            let key = name.to_ascii_lowercase();
            [
                "ssl",
                "gss",
                "krb",
                "kerberos",
                "auth",
                "require",
                "channel",
                "socket",
                "oauth",
                "service",
                "pass",
                "options",
                "tcp",
                "keepalive",
                "replication",
                "scram",
                "host",
                "port",
                "connect_timeout",
                "load_balance",
                "target_session",
            ]
            .into_iter()
            .any(|prefix| key.starts_with(prefix))
        }) {
            return Err(
                "Unsupported security, transport or service option in the PostgreSQL URI".into(),
            );
        }
        return Ok(PostgresImport::Uri(Box::new(uri)));
    }
    keywords(input)?.finish()
}

fn authority_options(options: &mut Parameters, authority: &str) -> Result<(), String> {
    if authority.is_empty() {
        return Ok(());
    }
    if authority.split(',').count() > 9 {
        return Err("Use up to nine PostgreSQL hosts".into());
    }
    let mut hosts = Vec::new();
    let mut ports = Vec::new();
    let mut explicit_port = false;
    for address in authority.split(',') {
        let (host, port) = parse_authority(address, None).map_err(|e| e.to_string())?;
        if host.starts_with('/') {
            if host.contains(',') {
                return Err("A socket directory cannot contain a comma".into());
            }
        } else {
            super::validate_host(&host).map_err(|e| e.to_string())?;
        }
        explicit_port |= address.contains(':') && !address.ends_with(']');
        hosts.push(host);
        ports.push(port.to_string());
    }
    options.put("host", hosts.join(","))?;
    if explicit_port {
        options.put("port", ports.join(","))?;
    }
    Ok(())
}

/// URI prefill with settings that need the native TLS or driver fields.
/// Preserve the lower-level URI reader's omission-reporting contract.
fn extended_uri(input: &str) -> Result<Option<Parameters>, String> {
    let Some((base, query)) = input.split_once('?') else {
        return Ok(None);
    };
    let mut pairs = Vec::new();
    let mut extended = false;
    for raw in query.split('&').filter(|p| !p.is_empty()) {
        if pairs.len() >= MAX_QUERY_PAIRS {
            return Err("Use at most 32 PostgreSQL URI parameters".into());
        }
        let (key, value) = raw.split_once('=').unwrap_or((raw, ""));
        let key = super::decode_component(key).map_err(|e| e.to_string())?;
        let value = super::decode_component(value).map_err(|e| e.to_string())?;
        extended |= matches!(
            key.as_str(),
            "password"
                | "passfile"
                | "service"
                | "sslcert"
                | "sslkey"
                | "options"
                | "keepalives"
                | "client_encoding"
                | "requiressl"
                | "gssencmode"
                | "gssdelegation"
                | "gsslib"
                | "krbsrvname"
                | "require_auth"
                | "replication"
                | "sslsni"
                | "sslcompression"
                | "sslnegotiation"
                | "ssl_min_protocol_version"
                | "ssl_max_protocol_version"
                | "sslcertmode"
        ) || (key == "sslrootcert" && value != "system")
            || (key == "hostaddr" && value.contains(','));
        pairs.push((key, value));
    }
    if !extended {
        return Ok(None);
    }
    if input.contains('#') || input.chars().any(char::is_control) {
        return Err("Invalid PostgreSQL URI".into());
    }
    let (scheme, location) = base.split_once("://").ok_or("Invalid PostgreSQL URI")?;
    let (authority, path) = location.split_once('/').unwrap_or((location, ""));
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let prefix = &authority[..authority.len() - hosts.len()];
    // Reuse strict credential, path and scheme validation, including the
    // query-only host and service forms that have no authority at all.
    let identity = parse_postgres_uri(&format!("{scheme}://{prefix}placeholder/{path}"))
        .map_err(|e| e.to_string())?;
    let mut options = Parameters::default();
    authority_options(&mut options, hosts)?;
    if !identity.user.is_empty() {
        options.put("user", identity.user)?;
    }
    if prefix.contains(':') {
        options.put("password", identity.password.unwrap_or_default())?;
    }
    if !identity.database.is_empty() {
        options.put("dbname", identity.database)?;
    }
    for (key, value) in pairs {
        if key == "ssl" && value == "true" {
            options.put("sslmode", "require".into())?;
        } else {
            options.put(&key, value)?;
        }
    }
    Ok(Some(options))
}

fn keywords(input: &str) -> Result<Parameters, String> {
    let mut options = Parameters::default();
    let mut chars = input.chars().peekable();
    let mut pairs = 0;
    loop {
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        if chars.peek().is_none() {
            return Ok(options);
        }
        pairs += 1;
        if pairs > MAX_QUERY_PAIRS {
            return Err("Use at most 32 PostgreSQL connection options".into());
        }
        let mut key = String::new();
        while chars
            .peek()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        {
            key.push(chars.next().ok_or(INVALID)?);
        }
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        if key.is_empty() || chars.next() != Some('=') {
            return Err(INVALID.into());
        }
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        let quoted = chars.next_if_eq(&'\'').is_some();
        let mut value = String::new();
        loop {
            match chars.next() {
                Some('\\') => value.push(chars.next().ok_or(INVALID)?),
                Some('\'') if quoted && chars.peek().is_none_or(char::is_ascii_whitespace) => break,
                Some('\'') => return Err(INVALID.into()),
                Some(ch) if !quoted && ch.is_ascii_whitespace() => break,
                Some(ch) => value.push(ch),
                None if quoted => return Err(INVALID.into()),
                None => break,
            }
        }
        options.put(&key, value)?;
    }
}

fn jdbc_text(input: &str) -> Result<String, String> {
    super::decode_component(&input.replace('+', " ")).map_err(|e| e.to_string())
}

fn boolean(value: &str) -> Result<bool, String> {
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(INVALID_JDBC.into())
    }
}

fn jdbc_option(options: &mut Parameters, key: &str, value: String) -> Result<(), String> {
    let canonical = match key {
        "user" | "password" | "sslcert" | "sslkey" | "sslrootcert" | "service" | "options" => key,
        "host" | "PGHOST" => "host",
        "port" | "PGPORT" => "port",
        "dbname" | "PGDBNAME" => "dbname",
        "ApplicationName" => "application_name",
        "channelBinding" => "channel_binding",
        "connectTimeout" => "connect_timeout",
        "tcpKeepAlive" => {
            return options.put(
                "keepalives",
                if boolean(&value)? { "1" } else { "0" }.into(),
            )
        }
        "sslNegotiation" => "sslnegotiation",
        // dbunk import aliases. JDBC protocolVersion selects the PostgreSQL
        // wire protocol and must never be interpreted as a TLS constraint.
        "sslMinProtocolVersion" | "ssl_min_protocol_version" => "ssl_min_protocol_version",
        "sslMaxProtocolVersion" | "ssl_max_protocol_version" => "ssl_max_protocol_version",
        "gssEncMode" => "gssencmode",
        "sslmode" => return options.put("sslmode", value.to_ascii_lowercase()),
        "ssl" => {
            // ssl=false does not override a separate sslmode. Explicitly
            // requesting ssl=true, however, must never lose verification.
            let enabled = value.is_empty() || boolean(&value)?;
            super::set_unique(&mut options.jdbc_ssl, enabled).map_err(|_| CONFLICT)?;
            if enabled {
                options.put("sslmode", "verify-full".into())?;
            }
            return Ok(());
        }
        "targetServerType" => {
            let target = match value.as_str() {
                "primary" | "master" => "primary",
                "secondary" | "slave" => "standby",
                "preferSecondary" | "preferSlave" => "prefer-standby",
                "any" => "any",
                _ => return Err("Unsupported JDBC targetServerType".into()),
            };
            return options.put("target_session_attrs", target.into());
        }
        "loadBalanceHosts" => {
            return options.put(
                "load_balance_hosts",
                if boolean(&value)? {
                    "random"
                } else {
                    "disable"
                }
                .into(),
            )
        }
        "currentSchema" => {
            return super::set_unique(&mut options.search_path, service::schema_list(&value)?)
                .map_err(|_| CONFLICT.into())
        }
        "readOnly" => {
            return super::set_unique(&mut options.read_only, boolean(&value)?)
                .map_err(|_| CONFLICT.into())
        }
        "sslfactory" if value == "org.postgresql.ssl.LibPQFactory" => return Ok(()),
        _ if ["ssl", "gss", "socket", "kerberos", "authentication", "jaas"]
            .into_iter()
            .any(|prefix| key.starts_with(prefix)) =>
        {
            return Err("Unsupported PostgreSQL JDBC TLS, authentication or socket property".into())
        }
        _ => return Err("Unsupported PostgreSQL JDBC property. Check the pasted settings".into()),
    };
    options.put(canonical, value)
}

fn parse_jdbc(input: &str) -> Result<Parameters, String> {
    if input.contains('#') || input.chars().any(char::is_control) {
        return Err(INVALID_JDBC.into());
    }
    let (location, query) = input.split_once('?').unwrap_or((input, ""));
    let mut options = Parameters::default();
    let database = if let Some(rest) = location.strip_prefix("//") {
        let (authority, path) = if rest.is_empty() {
            ("", "")
        } else {
            rest.split_once('/').ok_or(INVALID_JDBC)?
        };
        if authority.contains(['%', '@']) {
            return Err(INVALID_JDBC.into());
        }
        authority_options(&mut options, authority)?;
        path
    } else {
        location
    };
    if database.contains('/') {
        return Err(INVALID_JDBC.into());
    }
    if !database.is_empty() {
        options.put("dbname", jdbc_text(database)?)?;
    }
    for (i, pair) in query.split('&').filter(|s| !s.is_empty()).enumerate() {
        if i >= MAX_QUERY_PAIRS {
            return Err("Use at most 32 PostgreSQL JDBC options".into());
        }
        let (key, raw) = pair.split_once('=').unwrap_or((pair, ""));
        jdbc_option(&mut options, key, jdbc_text(raw)?)?;
    }
    if options
        .values
        .get("host")
        .is_some_and(|host| host.trim_start().starts_with('/'))
    {
        return Err("Use libpq keyword syntax for a PostgreSQL Unix socket".into());
    }
    if !options.values.contains_key("host") && !options.values.contains_key("service") {
        options.put("host", "localhost".into())?;
    }
    Ok(options)
}
