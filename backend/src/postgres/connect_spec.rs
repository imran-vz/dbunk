mod socket;
pub(crate) use socket::{Peer, Socket};

use crate::postgres::tls::ResolvedTls;
use crate::{PgDriverOptions, PgStoredConnection, StoredConnection};
use std::time::Duration;

/// Deadline applied when a connection sets no `connect_timeout_ms`. Every
/// one-shot connect (diagnosis, Test Connection) is bounded by this so an
/// unreachable host cannot hold the caller until the OS TCP timeout.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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

pub(crate) fn validate_driver_options(options: &PgDriverOptions) -> Result<(), String> {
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
        if pg.ssh_tunnel.enabled && options.alternate_hosts.is_some() {
            return Err("PostgreSQL alternate hosts require a direct connection".into());
        }
        if options.channel_binding.as_deref() == Some("require")
            && pg.resolved_tls_mode() == crate::PgTlsMode::Disable
        {
            return Err("Required PostgreSQL channel binding needs TLS".into());
        }
    }
    Ok(())
}

/// SQLx 0.8 has no hostaddr, host selection or required channel binding.
/// Do not open a weaker or different connection for legacy pool operations.
pub(crate) fn validate_sqlx(pg: &PgStoredConnection) -> Result<(), String> {
    validate_connection(pg)?;
    let tls = ResolvedTls::from_postgres(pg);
    if tls.mode.verifies_hostname() && tls.server_name_differs_from(&pg.host) {
        return Err("The SQLx metadata driver cannot verify a separate PostgreSQL TLS name".into());
    }
    if let Some(options) = &pg.driver_options {
        if options.alternate_hosts.is_some()
            || options.channel_binding.as_deref() == Some("require")
        {
            return Err("PostgreSQL alternate hosts and required channel binding need the dedicated query driver".into());
        }
    }
    Ok(())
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

pub(crate) async fn dial<'a>(
    spec: &'a ResolvedPostgresConnectSpec,
    progress: &mut DialProgress,
) -> std::io::Result<(Socket, std::borrow::Cow<'a, ResolvedPostgresConnectSpec>)> {
    use std::borrow::Cow;
    use std::io::{Error, ErrorKind};
    if spec.host.starts_with('/') {
        progress.local = true;
        progress.tcp_started = Some(std::time::Instant::now());
        #[cfg(unix)]
        {
            if spec.tls.mode != crate::PgTlsMode::Disable
                || spec.driver_options.alternate_hosts.is_some()
            {
                return Err(ErrorKind::InvalidInput.into());
            }
            let path = socket_path(&spec.host, spec.port)
                .map_err(|msg| Error::new(ErrorKind::InvalidInput, msg))?;
            return Ok((Socket::unix(path).await?, Cow::Borrowed(spec)));
        }
        #[cfg(not(unix))]
        return Err(ErrorKind::Unsupported.into());
    }
    let mut hosts = vec![(spec.host.as_str(), spec.port)];
    if let Some(value) = &spec.driver_options.alternate_hosts {
        hosts.extend(
            alternates(value, spec.port)
                .map_err(|message| Error::new(ErrorKind::InvalidInput, message))?,
        );
    }
    let budget = spec.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT) / hosts.len() as u32;
    let multiple = hosts.len() > 1;
    let mut last = ErrorKind::NotFound;
    for (host, port) in hosts {
        let attempt = async {
            let addresses = tokio::net::lookup_host((host, port))
                .await?
                .take(33)
                .collect::<Vec<_>>();
            if addresses.is_empty() || addresses.len() > 32 {
                return Err(Error::from(ErrorKind::InvalidData));
            }
            progress.addresses = addresses;
            progress.tcp_started = Some(std::time::Instant::now());
            tokio::net::TcpStream::connect(progress.addresses.as_slice()).await
        };
        let result = if multiple {
            tokio::time::timeout(budget, attempt)
                .await
                .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()))
        } else {
            attempt.await
        };
        match result {
            Ok(stream) => {
                let selected = if host == spec.host && port == spec.port {
                    Cow::Borrowed(spec)
                } else {
                    let mut selected = spec.clone();
                    selected.host = host.to_owned();
                    selected.port = port;
                    if !spec.driver_options.tls_name_override {
                        selected.tls.server_name = host.to_owned();
                    }
                    Cow::Owned(selected)
                };
                return Ok((Socket::Tcp(stream), selected));
            }
            Err(error) => last = error.kind(),
        }
    }
    Err(last.into())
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
        if let Some(idle) = self.keepalive {
            config.keepalives(true).keepalives_idle(idle);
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
}
