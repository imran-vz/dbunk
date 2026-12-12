//! Only DNS/TCP failures and a successful, negative target check advance
//! the list. Authentication, TLS and probe errors terminate selection.
use super::{
    alternates, DialProgress, ResolvedPostgresConnectSpec as Spec, Socket, DEFAULT_CONNECT_TIMEOUT,
};
use futures_util::TryStreamExt;
use rand::seq::SliceRandom;
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, ErrorKind},
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio_postgres::{Client, SimpleQueryMessage};

pub(crate) const NO_MATCH: &str = "No reachable PostgreSQL server satisfied target_session_attrs";
pub(crate) const PROBE_FAILED: &str = "Could not verify PostgreSQL target_session_attrs";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Any,
    ReadWrite,
    ReadOnly,
    Primary,
    Standby,
    PreferStandby,
}

impl Target {
    fn parse(target: Option<&str>) -> Result<Self, String> {
        match target {
            None | Some("any") => Ok(Self::Any),
            Some("read-write") => Ok(Self::ReadWrite),
            Some("read-only") => Ok(Self::ReadOnly),
            Some("primary") => Ok(Self::Primary),
            Some("standby") => Ok(Self::Standby),
            Some("prefer-standby") => Ok(Self::PreferStandby),
            _ => Err("PostgreSQL target_session_attrs must be any, read-write, read-only, primary, standby or prefer-standby".into()),
        }
    }

    // Run before user role, search path or read-only settings can obscure
    // the server's own defaults. Never run application SQL to select a host.
    pub(in crate::postgres) fn probe(self) -> Option<&'static str> {
        Some(match self {
            Self::Any => return None,
            Self::ReadWrite | Self::ReadOnly => "SHOW transaction_read_only",
            Self::Primary | Self::Standby | Self::PreferStandby => {
                "SELECT pg_catalog.pg_is_in_recovery()"
            }
        })
    }

    pub(crate) async fn check(self, client: &Client) -> Result<Verdict, ()> {
        let Some(sql) = self.probe() else {
            return Ok(Verdict::Accept);
        };
        let messages = client.simple_query_raw(sql).await.map_err(|_| ())?;
        tokio::pin!(messages);
        let mut result = None;
        while let Some(message) = messages.try_next().await.map_err(|_| ())? {
            if let SimpleQueryMessage::Row(row) = message {
                if result.is_some() || row.len() != 1 {
                    return Err(());
                }
                result = Some(self.verdict(row.try_get(0).map_err(|_| ())?.ok_or(())?)?);
            }
        }
        result.ok_or(())
    }

    pub(in crate::postgres) fn verdict(self, value: &str) -> Result<Verdict, ()> {
        match (self, value) {
            (Self::ReadWrite, "off")
            | (Self::ReadOnly, "on")
            | (Self::Primary, "f")
            | (Self::Standby | Self::PreferStandby, "t") => Ok(Verdict::Accept),
            (Self::ReadWrite, "on")
            | (Self::ReadOnly, "off")
            | (Self::Primary, "t")
            | (Self::Standby, "f") => Ok(Verdict::Reject),
            (Self::PreferStandby, "f") => Ok(Verdict::Reserve),
            _ => Err(()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Accept,
    Reject,
    /// Keep the first authenticated primary alive while looking for a
    /// standby. No second login or replay is needed if no standby exists.
    Reserve,
}

pub(crate) fn validate_routing(
    target: Option<&str>,
    balance: Option<&str>,
) -> Result<Target, String> {
    if !matches!(balance, None | Some("disable" | "random")) {
        return Err("PostgreSQL load_balance_hosts must be disable or random".into());
    }
    Target::parse(target)
}

/// One ordering per connection. A DNS name can itself resolve to a mixture
/// of primary and standby addresses, so remember untried IPs across probes.
pub(crate) struct Routes<'a> {
    spec: &'a Spec,
    hosts: VecDeque<(&'a str, u16)>,
    pending: Vec<SocketAddr>,
    budget: Duration,
    random: bool,
    passfile: Option<super::passfile::Passwords>,
    pub(crate) target: Target,
}

impl<'a> Routes<'a> {
    pub(crate) fn new(spec: &'a Spec) -> Result<Self, String> {
        let options = &spec.driver_options;
        if let Some(path) = &options.passfile {
            super::validate_passfile_path(path)?;
            super::passfile::validate_login(
                &spec.host,
                &spec.database,
                &spec.user,
                &spec.password,
            )?;
            if options.kerberos_service.is_some() {
                return Err("Choose either a PostgreSQL password file or Kerberos".into());
            }
        }
        if options.kerberos_service.is_some() || options.gss_encryption {
            super::kerberos::validate_options(options)?;
            super::kerberos::validate_target(
                &spec.tls,
                options.gss_encryption,
                &spec.host,
                &spec.user,
                &spec.password,
            )?;
        }
        let target = validate_routing(
            options.target_session_attrs.as_deref(),
            options.load_balance_hosts.as_deref(),
        )?;
        let random = options.load_balance_hosts.as_deref() == Some("random");
        if spec.host.starts_with('/') && (random || options.alternate_hosts.is_some()) {
            return Err("PostgreSQL Unix sockets cannot use TCP host selection".into());
        }
        let mut hosts = vec![(spec.host.as_str(), spec.port)];
        if let Some(value) = &options.alternate_hosts {
            for endpoint in alternates(value, spec.port)? {
                if !hosts.contains(&endpoint) {
                    hosts.push(endpoint);
                }
            }
        }
        if random {
            hosts.shuffle(&mut rand::thread_rng());
        }
        let budget = spec.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT) / hosts.len() as u32;
        Ok(Self {
            spec,
            hosts: hosts.into(),
            pending: Vec::new(),
            budget,
            random,
            passfile: None,
            target,
        })
    }

    fn for_endpoint(&self, host: &str, port: u16) -> Cow<'a, Spec> {
        if host == self.spec.host && port == self.spec.port {
            Cow::Borrowed(self.spec)
        } else {
            let mut selected = self.spec.clone();
            selected.host = host.to_owned();
            selected.port = port;
            if !self.spec.driver_options.tls_name_override {
                selected.tls.server_name = host.to_owned();
            }
            Cow::Owned(selected)
        }
    }

    /// SQLx owns DNS and TCP. Supply the logical name for TLS, passfile
    /// matching and the actual login, in the same order as the native route.
    pub(in crate::postgres) fn next_sqlx(&mut self) -> Option<Cow<'a, Spec>> {
        let (host, port) = self.hosts.pop_front()?;
        Some(self.for_endpoint(host, port))
    }

    /// Load once per connection. Match the logical endpoint picked by dial,
    /// never its DNS answer or an unrelated TLS server-name override.
    pub(crate) async fn bind_passfile(
        &mut self,
        selected: &mut Cow<'a, Spec>,
    ) -> Result<(), &'static str> {
        if let Some(path) = self.spec.driver_options.passfile.as_deref() {
            if self.passfile.is_none() {
                self.passfile = Some(super::passfile::Passwords::load(self.spec, path).await?);
            }
            self.passfile
                .as_ref()
                .expect("just loaded")
                .bind(selected.to_mut())?;
        }
        Ok(())
    }

    pub(crate) async fn dial(
        &mut self,
        progress: &mut DialProgress,
    ) -> io::Result<(Socket, Cow<'a, Spec>)> {
        let mut last = ErrorKind::NotFound;
        while let Some(&(host, port)) = self.hosts.front() {
            if host.starts_with('/') {
                self.hosts.pop_front();
                progress.local = true;
                progress.tcp_started = Some(Instant::now());
                #[cfg(unix)]
                {
                    if self.spec.tls.mode != crate::PgTlsMode::Disable
                        || self.spec.driver_options.alternate_hosts.is_some()
                    {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    let path = super::socket_path(host, port)
                        .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
                    return Ok((Socket::unix(path).await?, Cow::Borrowed(self.spec)));
                }
                #[cfg(not(unix))]
                return Err(ErrorKind::Unsupported.into());
            }
            let budget = self.budget;
            let attempt = async {
                if self.pending.is_empty() {
                    let mut addresses = tokio::net::lookup_host((host, port))
                        .await?
                        .take(33)
                        .collect::<Vec<_>>();
                    if addresses.is_empty() || addresses.len() > 32 {
                        return Err(io::Error::from(ErrorKind::InvalidData));
                    }
                    if self.random {
                        addresses.shuffle(&mut rand::thread_rng());
                    }
                    for address in addresses {
                        if !self.pending.contains(&address) {
                            self.pending.push(address);
                        }
                    }
                }
                progress.addresses.clone_from(&self.pending);
                progress.tcp_started = Some(Instant::now());
                tokio::net::TcpStream::connect(self.pending.as_slice()).await
            };
            let result = tokio::time::timeout(budget, attempt)
                .await
                .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()));
            match result {
                Ok(stream) => {
                    let peer = stream.peer_addr()?;
                    let index = self
                        .pending
                        .iter()
                        .position(|addr| *addr == peer)
                        .ok_or(ErrorKind::InvalidData)?;
                    self.pending.drain(..=index);
                    if self.pending.is_empty() {
                        self.hosts.pop_front();
                    }
                    let selected = self.for_endpoint(host, port);
                    return Ok((Socket::Tcp(stream), selected));
                }
                Err(error) => {
                    self.hosts.pop_front();
                    self.pending.clear();
                    last = error.kind();
                }
            }
        }
        Err(last.into())
    }
}
