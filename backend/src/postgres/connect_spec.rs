mod kerberos;
mod passfile;
pub(crate) use passfile::validate_path as validate_passfile_path;
pub(super) use passfile::ToolPassword;
mod routing;
pub(crate) use routing::{validate_routing, Routes, Target, Verdict, NO_MATCH, PROBE_FAILED};
mod socket;
pub(crate) use socket::{Peer, Socket};

use crate::postgres::tls::ResolvedTls;
use crate::{PgDriverOptions, PgStoredConnection, StoredConnection};
use std::time::Duration;

/// Deadline applied when a connection sets no `connect_timeout_ms`. Every
/// one-shot connect (diagnosis, Test Connection) is bounded by this so an
/// unreachable host cannot hold the caller until the OS TCP timeout.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const UNSTABLE_TARGET: &str =
    "A transaction pooler cannot guarantee PostgreSQL target_session_attrs across requests";

/// Parse the saved comma-separated fallback list. A missing port inherits
/// the primary endpoint's port. Brackets disambiguate IPv6 with a port.
pub(crate) fn alternates(value: &str, default_port: u16) -> Result<Vec<(&str, u16)>, String> {
    let mut hosts = Vec::new();
    if value.len() > 4096 || value.split(',').count() > 8 {
        return Err("Use up to eight PostgreSQL alternate hosts".into());
    }
    for entry in value.split(',').map(str::trim) {
        let (host, port) = if entry.parse::<std::net::Ipv6Addr>().is_ok() || entry.ends_with(']') {
            (entry, default_port)
        } else if let Some((host, port)) = entry.rsplit_once(':') {
            let port = port
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("PostgreSQL alternate port must be between 1 and 65535")?;
            (host, port)
        } else {
            (entry, default_port)
        };
        let name = host
            .strip_prefix('[')
            .and_then(|v| v.strip_suffix(']'))
            .unwrap_or(host);
        if name.is_empty()
            || name.len() > 253
            || rustls_pki_types::ServerName::try_from(name).is_err()
        {
            return Err("Enter a valid PostgreSQL alternate hostname or IP address".into());
        }
        if !hosts.contains(&(name, port)) {
            hosts.push((name, port));
        }
    }
    Ok(hosts)
}

/// A version bound is a transport requirement. Allow and Prefer can both
/// finish without TLS, so neither may carry a requested bound.
pub(crate) fn validate_protocol_versions(
    min: Option<&str>,
    max: Option<&str>,
    mode: crate::PgTlsMode,
) -> Result<(), String> {
    let max = max.filter(|v| !v.is_empty());
    if min.is_none() && max.is_none() {
        return Ok(());
    }
    if [min, max]
        .into_iter()
        .flatten()
        .any(|v| !matches!(v, "TLSv1.2" | "TLSv1.3"))
    {
        return Err("Use TLSv1.2 or TLSv1.3 for PostgreSQL protocol bounds".into());
    }
    if min == Some("TLSv1.3") && max == Some("TLSv1.2") {
        return Err("PostgreSQL minimum TLS version exceeds the maximum".into());
    }
    if !matches!(
        mode,
        crate::PgTlsMode::Require | crate::PgTlsMode::VerifyCa | crate::PgTlsMode::VerifyFull
    ) {
        return Err(
            "PostgreSQL TLS version bounds require Require, Verify CA or Verify full".into(),
        );
    }
    Ok(())
}

pub(crate) fn validate_keepalives(
    enabled: Option<bool>,
    idle: Option<u32>,
    interval: Option<u32>,
    count: Option<u32>,
) -> Result<(), String> {
    if enabled == Some(false)
        && (idle.is_some_and(|s| s > 0) || interval.is_some() || count.is_some())
    {
        return Err("Remove TCP keepalive settings when keepalives are disabled".into());
    }
    if interval == Some(0)
        || count == Some(0)
        || [idle, interval, count]
            .into_iter()
            .flatten()
            .any(|n| n > i32::MAX as u32)
    {
        return Err(
            "Use positive TCP keepalive intervals and probe counts within the socket integer range"
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn validate_driver_options(options: &PgDriverOptions) -> Result<(), String> {
    validate_keepalives(
        options.keepalives,
        options.keepalive_seconds,
        options.keepalive_interval_seconds,
        options.keepalive_count,
    )?;
    if let Some(path) = options.passfile.as_deref() {
        validate_passfile_path(path)?;
        if options.kerberos_service.is_some() {
            return Err("Choose either a PostgreSQL password file or Kerberos".into());
        }
    }
    kerberos::validate_options(options)?;
    if !matches!(
        options.ssl_negotiation.as_deref(),
        None | Some("postgres" | "direct")
    ) {
        return Err("Use postgres or direct for TLS negotiation".into());
    }
    validate_routing(
        options.target_session_attrs.as_deref(),
        options.load_balance_hosts.as_deref(),
    )?;
    if let Some(hosts) = &options.alternate_hosts {
        alternates(hosts, 5432)?;
    }
    if !matches!(
        options.channel_binding.as_deref(),
        None | Some("disable" | "prefer" | "require")
    ) {
        return Err("PostgreSQL channel binding must be disable, prefer or require".into());
    }
    Ok(())
}

/// libpq and SQLx expect a socket directory. PostgreSQL includes the port
/// number in the socket filename even when TCP is disabled.
pub(crate) fn socket_path(host: &str, port: u16) -> Result<std::path::PathBuf, String> {
    if !cfg!(unix) {
        return Err("PostgreSQL Unix sockets are unavailable on this platform".into());
    }
    let directory = std::path::Path::new(host);
    if !host.starts_with('/')
        || host.contains(',')
        || host.chars().any(char::is_control)
        || directory
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".s.PGSQL."))
    {
        return Err(
            "Enter an absolute PostgreSQL socket directory, without the socket filename".into(),
        );
    }
    let path = directory.join(format!(".s.PGSQL.{port}"));
    let capacity = if cfg!(any(target_os = "linux", target_os = "android")) {
        108
    } else {
        104
    };
    if path.as_os_str().len() >= capacity {
        return Err("The PostgreSQL socket path exceeds this platform's limit".into());
    }
    Ok(path)
}

pub(crate) fn validate_connection(pg: &PgStoredConnection) -> Result<(), String> {
    if pg.resolved_tls_mode() == crate::PgTlsMode::Allow {
        let tls = ResolvedTls::from_postgres(pg);
        // SSH forwards attach the original host to the rewritten endpoint.
        let explicit_name = !pg.ssh_tunnel.enabled
            && pg
                .tls_options
                .as_ref()
                .and_then(|t| t.server_name.as_deref())
                .is_some_and(|name| !name.trim().is_empty());
        if tls.root_cert_path.is_some() || explicit_name {
            return Err(
                "Choose a verifying TLS mode for a PostgreSQL root certificate or server name override"
                    .into(),
            );
        }
    }
    if pg.host.starts_with('/') {
        socket_path(&pg.host, pg.effective_port())?;
        if pg.ssh_tunnel.enabled
            || pg
                .driver_options
                .as_ref()
                .is_some_and(|o| o.alternate_hosts.is_some())
        {
            return Err("PostgreSQL Unix sockets cannot use SSH or alternate TCP hosts".into());
        }
        let tls = ResolvedTls::from_postgres(pg);
        if tls.mode != crate::PgTlsMode::Disable
            || tls.root_cert_path.is_some()
            || tls.client_auth_configured()
            || tls.server_name_differs_from(&pg.host)
        {
            return Err(
                "Use SSL mode Disable and remove TLS settings for a local PostgreSQL socket".into(),
            );
        }
    }
    if let Some(options) = &pg.driver_options {
        validate_driver_options(options)?;
        validate_protocol_versions(
            options.ssl_min_protocol_version.as_deref(),
            options.ssl_max_protocol_version.as_deref(),
            pg.resolved_tls_mode(),
        )?;
        if options.passfile.is_some() {
            if pg.ssh_tunnel.enabled {
                return Err(
                    "PostgreSQL password files require a direct TCP or socket connection".into(),
                );
            }
            passfile::validate_login(&pg.host, &pg.database, &pg.user, &pg.password)?;
        }
        if options.ssl_negotiation.as_deref() == Some("direct")
            && !matches!(
                pg.resolved_tls_mode(),
                crate::PgTlsMode::Require
                    | crate::PgTlsMode::VerifyCa
                    | crate::PgTlsMode::VerifyFull
            )
        {
            return Err("Direct TLS requires Require, Verify CA or Verify full".into());
        }
        if options.kerberos_service.is_some() {
            if pg.ssh_tunnel.enabled {
                return Err("PostgreSQL Kerberos requires a direct TCP connection".into());
            }
            kerberos::validate_target(
                &ResolvedTls::from_postgres(pg),
                options.gss_encryption,
                &pg.host,
                &pg.user,
                &pg.password,
            )?;
        }
        if options.load_balance_hosts.as_deref() == Some("random")
            && (pg.host.starts_with('/') || pg.ssh_tunnel.enabled)
        {
            return Err("Random PostgreSQL host order requires a direct TCP connection".into());
        }
        if pg.ssh_tunnel.enabled && options.alternate_hosts.is_some() {
            return Err("PostgreSQL alternate hosts require a direct connection".into());
        }
        if options.channel_binding.as_deref() == Some("require")
            && matches!(
                pg.resolved_tls_mode(),
                crate::PgTlsMode::Disable | crate::PgTlsMode::Allow
            )
        {
            return Err("Required PostgreSQL channel binding needs TLS".into());
        }
    }
    Ok(())
}

/// A DSN is a single static address, so it cannot perform per-login
/// credential selection, shuffling or target checks.
pub(crate) fn validate_sqlx(pg: &PgStoredConnection) -> Result<(), String> {
    validate_pool(pg)?;
    if pg
        .driver_options
        .as_ref()
        .is_some_and(|options| options.passfile.is_some() || selects_host(options))
    {
        return Err(
            "Use a typed PostgreSQL connection for password files and host selection".into(),
        );
    }
    Ok(())
}

pub(super) fn selects_host(options: &PgDriverOptions) -> bool {
    options.alternate_hosts.is_some()
        || options
            .target_session_attrs
            .as_deref()
            .is_some_and(|v| v != "any")
        || options.load_balance_hosts.as_deref() == Some("random")
}

/// DSN generation cannot safely include file credentials. The typed SQLx
/// path can bind a fresh secret for exactly one host after validation.
pub(super) fn validate_pool(pg: &PgStoredConnection) -> Result<(), String> {
    if pg
        .driver_options
        .as_ref()
        .is_some_and(|options| options.kerberos_service.is_some())
    {
        return Err("PostgreSQL Kerberos requires the dedicated query driver".into());
    }
    validate_connection(pg)?;
    if pg
        .driver_options
        .as_ref()
        .is_some_and(|o| o.ssl_negotiation.as_deref() == Some("direct"))
    {
        return Err("Direct PostgreSQL TLS requires the dedicated connection driver".into());
    }
    let tls = ResolvedTls::from_postgres(pg);
    super::tls::validate_sqlx_mode(tls.mode)?;
    if tls.mode.verifies_hostname() && tls.server_name_differs_from(&pg.host) {
        return Err("The SQLx metadata driver cannot verify a separate PostgreSQL TLS name".into());
    }
    if let Some(options) = &pg.driver_options {
        if options.ssl_min_protocol_version.is_some()
            || options
                .ssl_max_protocol_version
                .as_deref()
                .is_some_and(|v| !v.is_empty())
        {
            return Err("PostgreSQL TLS version bounds require the dedicated driver".into());
        }
        if options.channel_binding.as_deref() == Some("require") {
            return Err(
                "Required PostgreSQL channel binding needs the dedicated query driver".into(),
            );
        }
        // An explicit TLS alias equal to the first host still applies when
        // connecting to replicas. SQLx cannot send that SNI to another host.
        if options.alternate_hosts.is_some()
            && pg
                .tls_options
                .as_ref()
                .and_then(|o| o.server_name.as_deref())
                .is_some_and(|name| !name.trim().is_empty())
        {
            return Err(
                "A separate TLS name across PostgreSQL hosts requires the dedicated driver".into(),
            );
        }
    }
    Ok(())
}

pub(super) async fn pool_spec(
    pg: &PgStoredConnection,
) -> Result<ResolvedPostgresConnectSpec, String> {
    validate_pool(pg)?;
    let mut spec = ResolvedPostgresConnectSpec::from_postgres(pg);
    if let Some(path) = spec.driver_options.passfile.as_deref() {
        let passwords = passfile::Passwords::load(&spec, path).await?;
        passwords.bind(&mut spec)?;
    }
    Ok(spec)
}

/// The staged diagnosis and actual driver share the same DNS/TCP selection.
/// Keep the last resolved host's addresses so a refused socket is reported
/// separately from an unresolvable host, even on a cancelled probe.
#[derive(Default)]
pub(crate) struct DialProgress {
    pub local: bool,
    pub addresses: Vec<std::net::SocketAddr>,
    pub tcp_started: Option<std::time::Instant>,
}

/// A libpq job receives only its selected endpoint and, when applicable,
/// a private passfile record scoped to that endpoint.
pub(crate) struct ToolTarget {
    pub host: String,
    pub port: u16,
    pub tls: ResolvedTls,
    pub role: Option<String>,
    pub password: Option<ToolPassword>,
}

#[derive(Clone)]
pub(crate) struct ResolvedPostgresConnectSpec {
    pub connection_id: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    /// One TLS decision shared by every driver (ADR-0006).
    pub tls: ResolvedTls,
    pub connect_timeout: Option<Duration>,
    /// TCP keepalive idle time (ADR-0006 `keepalive_seconds`). Applied on
    /// the dedicated driver; the SQLx pool cannot set it.
    pub keepalive: Option<Duration>,
    pub driver_options: PgDriverOptions,
    pub safety_policy: crate::safety::policy::ResolvedSafetyPolicy,
}

impl ResolvedPostgresConnectSpec {
    pub(crate) fn has_target(&self) -> bool {
        self.driver_options
            .target_session_attrs
            .as_deref()
            .is_some_and(|value| value != "any")
    }

    pub(crate) fn from_connection(connection: &StoredConnection) -> Result<Self, ()> {
        let StoredConnection::PostgreSQL(pg) = connection else {
            return Err(());
        };
        validate_connection(pg).map_err(|_| ())?;
        Ok(Self::from_postgres(pg))
    }
    pub(crate) fn from_postgres(pg: &PgStoredConnection) -> Self {
        let mut driver_options = pg.driver_options.clone().unwrap_or_default();
        driver_options.tls_name_override = pg
            .tls_options
            .as_ref()
            .and_then(|tls| tls.server_name.as_deref())
            .is_some_and(|name| !name.trim().is_empty());
        let mut tls = ResolvedTls::from_postgres(pg);
        if driver_options.channel_binding.as_deref() == Some("require")
            && tls.mode == crate::PgTlsMode::Prefer
        {
            tls.mode = crate::PgTlsMode::Require;
        }
        Self {
            connection_id: pg.id.clone(),
            host: pg.host.clone(),
            port: pg.effective_port(),
            database: pg.database.clone(),
            user: pg.user.clone(),
            password: pg.password.clone(),
            tls,
            connect_timeout: driver_options
                .connect_timeout_ms
                .map(|ms| Duration::from_millis(ms.into())),
            keepalive: driver_options
                .keepalive_seconds
                .filter(|seconds| *seconds > 0)
                .map(|seconds| Duration::from_secs(seconds.into())),
            driver_options,
            safety_policy: crate::safety::policy::resolve_policy(crate::ConnectionPolicy {
                environment: pg.environment,
                safe_mode: pg.safe_mode,
                read_only: pg.read_only,
            }),
        }
    }
    pub(crate) fn direct_tls(&self) -> bool {
        self.driver_options.ssl_negotiation.as_deref() == Some("direct")
    }

    pub(crate) fn configure_tls(
        &self,
        mut config: std::sync::Arc<rustls::ClientConfig>,
    ) -> std::sync::Arc<rustls::ClientConfig> {
        if self.direct_tls() {
            std::sync::Arc::make_mut(&mut config).alpn_protocols = vec![b"postgresql".to_vec()];
        }
        config
    }

    /// The caller opens the socket first. The selected endpoint's logical name
    /// remains available to TLS for SNI and certificate verification.
    pub(crate) fn tokio_config(&self) -> tokio_postgres::Config {
        use tokio_postgres::config::ChannelBinding;
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.tls.server_name)
            .port(self.port)
            .dbname(&self.database)
            .user(&self.user);
        if self.direct_tls() {
            config.ssl_negotiation(tokio_postgres::config::SslNegotiation::Direct);
        }
        config.channel_binding(match self.driver_options.channel_binding.as_deref() {
            Some("disable") => ChannelBinding::Disable,
            None | Some("prefer") => ChannelBinding::Prefer,
            _ => ChannelBinding::Require,
        });
        if let Some(name) = &self.driver_options.application_name {
            config.application_name(name);
        }
        if !self.password.is_empty() {
            config.password(&self.password);
        }
        if let Some(enabled) = self.driver_options.keepalives {
            config.keepalives(enabled);
        }
        if let Some(idle) = self.keepalive {
            config.keepalives_idle(idle);
        }
        if let Some(seconds) = self.driver_options.keepalive_interval_seconds {
            config.keepalives_interval(Duration::from_secs(seconds.into()));
        }
        if let Some(count) = self.driver_options.keepalive_count {
            config.keepalives_retries(count);
        }
        config
    }
}

impl std::fmt::Debug for ResolvedPostgresConnectSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedPostgresConnectSpec")
            .field("connection_id", &self.connection_id)
            .field("port", &self.port)
            .field("tls_mode", &self.tls.mode)
            .field("tls_server_name", &self.tls.server_name)
            .field("connect_timeout", &self.connect_timeout)
            .field("keepalive", &self.keepalive)
            .field("read_only", &self.safety_policy.read_only)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PgTlsMode, PgTlsOptions, SshTunnelConfig};

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_password_is_bound_to_the_logical_route_not_tls_or_a_previous_host() {
        use std::borrow::Cow;
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        std::fs::write(
            path,
            concat!(
                "localhost:5432:postgres:postgres:primary\n",
                "db2:6432:postgres:postgres:alternate\n",
                "tls.example:*:*:*:wrong\n",
            ),
        )
        .unwrap();
        let mut pg = connection(Some(PgDriverOptions {
            passfile: Some(path.into()),
            alternate_hosts: Some("db2:6432,other".into()),
            ..Default::default()
        }));
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        let mut spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        spec.tls.server_name = "tls.example".into();
        let mut routes = Routes::new(&spec).unwrap();
        let mut primary = Cow::Borrowed(&spec);
        routes.bind_passfile(&mut primary).await.unwrap();
        assert_eq!(primary.password, "primary");
        assert!(spec.password.is_empty());
        std::fs::write(path, "*:*:*:*:replaced").unwrap();
        let mut alternate = Cow::Borrowed(&spec);
        alternate.to_mut().host = "db2".into();
        alternate.to_mut().port = 6432;
        routes.bind_passfile(&mut alternate).await.unwrap();
        assert_eq!(
            alternate.tokio_config().get_password(),
            Some(b"alternate".as_slice())
        );
        let diagnostic = format!("{alternate:?}");
        assert!(!diagnostic.contains(path) && !diagnostic.contains("alternate"));
        for (host, port, user, db) in [
            ("other", 5432, "postgres", "postgres"),
            ("db2", 5432, "postgres", "postgres"),
            ("db2", 6432, "other", "postgres"),
            ("db2", 6432, "postgres", "other"),
        ] {
            let mut changed = Cow::Borrowed(&spec);
            let next = changed.to_mut();
            next.host = host.into();
            next.port = port;
            next.user = user.into();
            next.database = db.into();
            assert!(routes.bind_passfile(&mut changed).await.is_err());
            assert!(changed.password.is_empty());
        }
        let mut fresh = Cow::Borrowed(&spec);
        Routes::new(&spec)
            .unwrap()
            .bind_passfile(&mut fresh)
            .await
            .unwrap();
        assert_eq!(fresh.password, "replaced");
        pg.password = "conflict".into();
        assert!(validate_connection(&pg).is_err());
        pg.password.clear();
        pg.ssh_tunnel.enabled = true;
        assert!(validate_connection(&pg).is_err());
    }

    fn connection(driver_options: Option<PgDriverOptions>) -> PgStoredConnection {
        PgStoredConnection {
            organization: Default::default(),
            id: "connection".into(),
            name: "Connection".into(),
            database: "postgres".into(),
            host: "localhost".into(),
            port: 5432,
            user: "postgres".into(),
            password: String::new(),
            role: String::new(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            read_only: false,
            last_activity_at: None,
            ssl: false,
            tls_options: None,
            driver_options,
            ssh_tunnel: SshTunnelConfig::default(),
        }
    }

    #[test]
    fn keepalive_seconds_is_applied_to_the_dedicated_driver() {
        let spec = ResolvedPostgresConnectSpec::from_postgres(&connection(Some(PgDriverOptions {
            keepalive_seconds: Some(15),
            ..PgDriverOptions::default()
        })));
        assert_eq!(spec.keepalive, Some(Duration::from_secs(15)));
        let config = spec.tokio_config();
        assert!(config.get_keepalives());
        assert_eq!(config.get_keepalives_idle(), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn tcp_keepalives_apply_to_the_connected_socket_and_can_be_disabled() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let socket = Socket::Tcp(stream);
        let mut spec =
            ResolvedPostgresConnectSpec::from_postgres(&connection(Some(PgDriverOptions {
                keepalives: Some(true),
                keepalive_seconds: Some(17),
                keepalive_interval_seconds: Some(7),
                keepalive_count: Some(4),
                ..Default::default()
            })));
        socket.prepare(&spec).unwrap();
        let Socket::Tcp(ref stream) = socket else {
            unreachable!()
        };
        let tcp = socket2::SockRef::from(stream);
        assert!(tcp.keepalive().unwrap());
        assert_eq!(tcp.tcp_keepalive_time().unwrap(), Duration::from_secs(17));
        assert_eq!(
            tcp.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(7)
        );
        assert_eq!(tcp.tcp_keepalive_retries().unwrap(), 4);
        spec.driver_options = PgDriverOptions {
            keepalives: Some(false),
            ..Default::default()
        };
        spec.keepalive = None;
        socket.prepare(&spec).unwrap();
        assert!(!tcp.keepalive().unwrap());
    }

    #[test]
    fn absent_or_zero_keepalive_leaves_the_driver_default() {
        for options in [
            None,
            Some(PgDriverOptions {
                keepalive_seconds: Some(0),
                ..PgDriverOptions::default()
            }),
        ] {
            let spec = ResolvedPostgresConnectSpec::from_postgres(&connection(options));
            assert_eq!(spec.keepalive, None);
            assert_eq!(
                spec.tokio_config().get_keepalives_idle(),
                Duration::from_secs(2 * 60 * 60)
            );
        }
    }

    #[test]
    fn tokio_config_uses_the_tls_server_name_as_host() {
        let mut pg = connection(None);
        pg.tls_options = Some(PgTlsOptions {
            mode: PgTlsMode::VerifyFull,
            server_name: Some("db.example".into()),
            ..Default::default()
        });
        let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        assert_eq!(spec.tls.mode, PgTlsMode::VerifyFull);
        assert!(spec.tls.server_name_differs_from(&spec.host));
        let hosts = spec.tokio_config().get_hosts().to_vec();
        assert!(matches!(&hosts[..], [tokio_postgres::config::Host::Tcp(h)] if h == "db.example"));
    }

    #[test]
    fn allow_is_explicit_tcp_only_and_never_silently_becomes_plaintext_in_a_pool() {
        let mut pg = connection(None);
        pg.tls_options = Some(PgTlsOptions {
            mode: PgTlsMode::Allow,
            ..Default::default()
        });
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        pg.tls_options.as_mut().unwrap().server_name = Some("db.test".into());
        assert!(validate_connection(&pg).is_err());
        pg.tls_options.as_mut().unwrap().server_name = None;
        pg.driver_options = Some(PgDriverOptions {
            channel_binding: Some("require".into()),
            ..Default::default()
        });
        assert!(validate_connection(&pg).is_err());
        pg.driver_options = None;
        pg.host = "/tmp".into();
        assert!(validate_connection(&pg).is_err());
    }

    #[test]
    fn protocol_bounds_cannot_downgrade_via_plaintext_or_sqlx() {
        let mut pg = connection(Some(PgDriverOptions {
            ssl_min_protocol_version: Some("TLSv1.3".into()),
            ssl_max_protocol_version: Some(String::new()),
            ..Default::default()
        }));
        for mode in [
            PgTlsMode::Disable,
            PgTlsMode::Allow,
            PgTlsMode::Prefer,
            PgTlsMode::Require,
            PgTlsMode::VerifyCa,
            PgTlsMode::VerifyFull,
        ] {
            pg.tls_options = Some(PgTlsOptions {
                mode,
                ..Default::default()
            });
            assert_eq!(
                validate_connection(&pg).is_ok(),
                matches!(
                    mode,
                    PgTlsMode::Require | PgTlsMode::VerifyCa | PgTlsMode::VerifyFull
                )
            );
            assert!(validate_pool(&pg).is_err());
            assert!(validate_sqlx(&pg).is_err());
        }
        pg.driver_options.as_mut().unwrap().ssl_max_protocol_version = Some("TLSv1.2".into());
        assert!(validate_connection(&pg).is_err());
        pg.driver_options.as_mut().unwrap().ssl_min_protocol_version = None;
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        pg.driver_options.as_mut().unwrap().ssl_max_protocol_version =
            Some("TLSv1.2 sslmode=disable".into());
        assert!(validate_connection(&pg).is_err());
    }

    #[test]
    fn direct_requires_explicit_tls_and_a_capable_driver() {
        let mut pg = connection(Some(PgDriverOptions {
            ssl_negotiation: Some("direct".into()),
            ..Default::default()
        }));
        for mode in [
            PgTlsMode::Disable,
            PgTlsMode::Allow,
            PgTlsMode::Prefer,
            PgTlsMode::Require,
            PgTlsMode::VerifyCa,
            PgTlsMode::VerifyFull,
        ] {
            pg.tls_options = Some(PgTlsOptions {
                mode,
                ..Default::default()
            });
            assert_eq!(
                validate_connection(&pg).is_ok(),
                matches!(
                    mode,
                    PgTlsMode::Require | PgTlsMode::VerifyCa | PgTlsMode::VerifyFull
                )
            );
            assert!(validate_sqlx(&pg).is_err());
        }
    }

    #[test]
    fn channel_binding_never_falls_back_to_unencrypted_startup() {
        use tokio_postgres::config::ChannelBinding;
        let mut pg = connection(Some(PgDriverOptions {
            channel_binding: Some("require".into()),
            ..Default::default()
        }));
        assert!(validate_connection(&pg).is_err());
        pg.ssl = true;
        assert!(validate_connection(&pg).is_ok());
        let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        assert_eq!(spec.tls.mode, PgTlsMode::Require);
        assert_eq!(
            spec.tokio_config().get_channel_binding(),
            ChannelBinding::Require
        );
        assert!(validate_sqlx(&pg).is_err());
        pg.driver_options.as_mut().unwrap().channel_binding = Some("disable".into());
        let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        assert_eq!(
            spec.tokio_config().get_channel_binding(),
            ChannelBinding::Disable
        );
        assert!(validate_sqlx(&pg).is_ok());
    }

    #[test]
    fn alternate_hosts_are_bounded_and_never_bypass_an_ssh_route() {
        assert_eq!(
            alternates("second, third:5433, [::1]:5544", 6000).unwrap(),
            [("second", 6000), ("third", 5433), ("::1", 5544)]
        );
        for bad in [
            "db,,db",
            "host:0",
            "a,b,c,d,e,f,g,h,i",
            "u:p@host",
            "host/path",
        ] {
            assert!(alternates(bad, 5432).is_err());
        }
        let mut pg = connection(Some(PgDriverOptions {
            alternate_hosts: Some("standby:5432".into()),
            ..Default::default()
        }));
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        pg.ssh_tunnel.enabled = true;
        assert!(validate_connection(&pg).is_err());
    }

    #[test]
    fn zero_port_defaults_to_5432() {
        let mut pg = connection(None);
        pg.port = 0;
        assert_eq!(ResolvedPostgresConnectSpec::from_postgres(&pg).port, 5432);
    }

    #[cfg(unix)]
    #[test]
    fn socket_directory_requires_local_transport_and_no_tls() {
        let mut pg = connection(None);
        pg.host = "/tmp".into();
        assert!(validate_sqlx(&pg).is_ok());
        assert_eq!(
            socket_path(&pg.host, pg.port).unwrap(),
            std::path::Path::new("/tmp/.s.PGSQL.5432")
        );
        assert!(socket_path("/tmp/.s.PGSQL.5544", pg.port).is_err());
        assert!(socket_path(&format!("/{}", "a".repeat(120)), pg.port).is_err());
        pg.ssh_tunnel.enabled = true;
        assert!(validate_connection(&pg).is_err());
        pg.ssh_tunnel.enabled = false;
        pg.ssl = true;
        assert!(validate_connection(&pg).is_err());
        pg.ssl = false;
        pg.driver_options = Some(PgDriverOptions {
            alternate_hosts: Some("other".into()),
            ..Default::default()
        });
        assert!(validate_connection(&pg).is_err());
    }

    #[test]
    fn sqlx_never_ignores_target_or_random_host_settings() {
        let mut pg = connection(Some(PgDriverOptions {
            target_session_attrs: Some("read-write".into()),
            ..Default::default()
        }));
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        pg.driver_options.as_mut().unwrap().target_session_attrs = Some("any".into());
        assert!(validate_sqlx(&pg).is_ok());
        pg.driver_options.as_mut().unwrap().load_balance_hosts = Some("random".into());
        assert!(validate_connection(&pg).is_ok());
        assert!(validate_sqlx(&pg).is_err());
        pg.ssh_tunnel.enabled = true;
        assert!(validate_connection(&pg).is_err());
    }

    #[test]
    fn gss_transport_must_be_explicit_and_can_never_open_a_plain_or_pooled_session() {
        let mut pg = connection(Some(PgDriverOptions {
            kerberos_service: Some("postgres".into()),
            gss_encryption: true,
            ..Default::default()
        }));
        pg.host = "db.example.test".into();
        pg.tls_options = Some(PgTlsOptions {
            mode: PgTlsMode::Disable,
            ..Default::default()
        });
        assert_eq!(validate_connection(&pg).is_ok(), cfg!(target_os = "macos"));
        assert!(validate_sqlx(&pg).is_err());
        let edits: [fn(&mut PgStoredConnection); 9] = [
            |pg| pg.driver_options.as_mut().unwrap().kerberos_service = None,
            |pg| pg.driver_options.as_mut().unwrap().passfile = Some("/no/read".into()),
            |pg| pg.driver_options.as_mut().unwrap().channel_binding = Some("require".into()),
            |pg| pg.tls_options.as_mut().unwrap().mode = PgTlsMode::VerifyFull,
            |pg| pg.tls_options.as_mut().unwrap().root_cert_path = Some("root.pem".into()),
            |pg| pg.tls_options.as_mut().unwrap().client_key_path = Some("key.pem".into()),
            |pg| pg.password = "secret".into(),
            |pg| pg.host = "127.0.0.1".into(),
            |pg| pg.ssh_tunnel.enabled = true,
        ];
        for edit in edits {
            let mut bad = pg.clone();
            edit(&mut bad);
            assert!(validate_connection(&bad).is_err());
            if !bad.ssh_tunnel.enabled {
                let spec = ResolvedPostgresConnectSpec::from_postgres(&bad);
                assert!(Routes::new(&spec).is_err());
            }
        }
    }

    #[test]
    fn kerberos_requires_one_verified_server_and_a_passwordless_database_role() {
        let mut pg = connection(Some(PgDriverOptions {
            kerberos_service: Some("postgres".into()),
            ..Default::default()
        }));
        pg.host = "db.example.test".into();
        pg.tls_options = Some(PgTlsOptions {
            mode: PgTlsMode::VerifyFull,
            ..Default::default()
        });
        assert_eq!(validate_connection(&pg).is_ok(), cfg!(target_os = "macos"));
        assert!(validate_sqlx(&pg).is_err());
        for service in ["", "-postgres", "pg@db.example", "pg/host", "pg value"] {
            let mut bad = pg.clone();
            bad.driver_options.as_mut().unwrap().kerberos_service = Some(service.into());
            assert!(validate_connection(&bad).is_err());
        }
        for bad_host in ["127.0.0.1", "::1", "localhost", "db_name.example", "a.b."] {
            let mut bad = pg.clone();
            bad.host = bad_host.into();
            let spec = ResolvedPostgresConnectSpec::from_postgres(&bad);
            assert!(Routes::new(&spec).is_err());
        }
        let edits: [fn(&mut PgStoredConnection); 8] = [
            |pg| pg.password = "secret".into(),
            |pg| pg.user.clear(),
            |pg| pg.ssh_tunnel.enabled = true,
            |pg| {
                pg.driver_options.as_mut().unwrap().alternate_hosts =
                    Some("db2.example.test".into())
            },
            |pg| pg.driver_options.as_mut().unwrap().channel_binding = Some("require".into()),
            |pg| pg.tls_options.as_mut().unwrap().mode = PgTlsMode::VerifyCa,
            |pg| pg.tls_options.as_mut().unwrap().server_name = Some("other.example.test".into()),
            |pg| pg.tls_options.as_mut().unwrap().client_key_path = Some("cert.key".into()),
        ];
        for edit in edits {
            let mut bad = pg.clone();
            edit(&mut bad);
            assert!(validate_connection(&bad).is_err());
        }
    }
}
