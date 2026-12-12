//! Staged connection diagnosis (ADR-0006, Plan 011).
//!
//! The legacy `test_connection` command (removed by Plan 012) returned one
//! string from a driver the query editor does not use. This runs the
//! connect **stepwise** — tunnel, DNS, TCP,
//! TLS, authentication, database — so every failure lands on the stage
//! that produced it, and reports the server's own view of encryption
//! (`pg_stat_ssl`) rather than what the selected mode implies.
//!
//! PostgreSQL only gets the full ladder. Other engines get the tunnel
//! stage and one `database` stage wrapping today's ping.

mod allow;
#[cfg(feature = "isolated-profile")]
pub(crate) mod native;

use std::borrow::Cow;
use std::io;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::NoTls;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::postgres::connect_error::{self, ConnectFailure};
use crate::postgres::connect_spec::{self, ResolvedPostgresConnectSpec};
use crate::postgres::dedicated::kerberos;
use crate::postgres::tls::{self, PoolHostnameVerification};
use crate::{
    dispatch, postgres::connect_spec::DEFAULT_CONNECT_TIMEOUT, tunnel, CredentialStorageMode,
    DatabaseEngine, Environment, PgTlsMode, StoredConnection, TlsFailureKind,
};

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnoseConnectionPayload {
    pub connection: StoredConnection,
    /// When set and the payload's password is empty, the stored credential
    /// for this connection id is hydrated backend-side (edit-mode test).
    #[serde(default)]
    pub hydrate_credential_from: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionDiagnosis {
    pub engine: DatabaseEngine,
    /// Fixed order: tunnel, dns, tcp, tls, authentication, database.
    pub stages: Vec<DiagnosisStage>,
    pub outcome: DiagnosisOutcome,
    pub warnings: Vec<DiagnosisWarning>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnosisStage {
    pub stage: DiagnosisStageKind,
    pub result: StageResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DiagnosisStageKind {
    Tunnel,
    Dns,
    Tcp,
    Tls,
    Authentication,
    Database,
}

const STAGE_ORDER: [DiagnosisStageKind; 6] = [
    DiagnosisStageKind::Tunnel,
    DiagnosisStageKind::Dns,
    DiagnosisStageKind::Tcp,
    DiagnosisStageKind::Tls,
    DiagnosisStageKind::Authentication,
    DiagnosisStageKind::Database,
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum StageResult {
    Passed {
        elapsed_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<StageDetail>,
    },
    Failed {
        elapsed_ms: u64,
        kind: FailureKind,
        message: String,
    },
    Skipped {
        reason: SkipReason,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum StageDetail {
    Tunnel {
        local_endpoint: String,
    },
    Dns {
        addresses: Vec<String>,
    },
    Tls {
        /// From `pg_stat_ssl` when the session got that far, else from the
        /// handshake outcome. This includes fallback modes.
        encrypted: bool,
        protocol: Option<String>,
        cipher: Option<String>,
        certificate_verified: bool,
        hostname_verified: bool,
        client_certificate_presented: bool,
        pool_hostname_verification: PoolHostnameVerification,
    },
    Database {
        server_version: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FailureKind {
    TunnelFailed,
    DnsUnresolvable,
    ConnectionRefused,
    TimedOut,
    Unreachable,
    ServerRefusedTls,
    CertificateUntrusted,
    HostnameMismatch,
    ClientCertificateRejected,
    InvalidLocalMaterial,
    HandshakeFailed,
    AuthenticationFailed,
    DatabaseMissing,
    Other,
}

impl From<TlsFailureKind> for FailureKind {
    fn from(kind: TlsFailureKind) -> Self {
        match kind {
            TlsFailureKind::ServerRefusedTls => Self::ServerRefusedTls,
            TlsFailureKind::CertificateUntrusted => Self::CertificateUntrusted,
            TlsFailureKind::HostnameMismatch => Self::HostnameMismatch,
            TlsFailureKind::ClientCertificateRejected => Self::ClientCertificateRejected,
            TlsFailureKind::InvalidLocalMaterial => Self::InvalidLocalMaterial,
            TlsFailureKind::HandshakeFailed => Self::HandshakeFailed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SkipReason {
    NoTunnel,
    TlsDisabled,
    BlockedByEarlierFailure,
    NotApplicable,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum DiagnosisOutcome {
    Reachable { latency_ms: u64 },
    Failed { stage: DiagnosisStageKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DiagnosisWarning {
    NotEncrypted,
    PoolHostnameVerificationCaOnly,
    ProductionWithoutVerification,
    /// A transaction pooler: session state does not persist between
    /// transactions.
    TransactionPooler,
    /// Configured session options (timeouts, search path, role, read-only
    /// session) are not sent through a transaction pooler.
    SessionOptionsNotApplied,
}

// ---------------------------------------------------------------------------
// Report builder
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Report {
    engine: DatabaseEngine,
    stages: Vec<DiagnosisStage>,
    warnings: Vec<DiagnosisWarning>,
    failed: Option<DiagnosisStageKind>,
    latency_ms: u64,
}

impl Report {
    fn new(engine: DatabaseEngine) -> Self {
        Self {
            engine,
            stages: Vec::with_capacity(STAGE_ORDER.len()),
            warnings: Vec::new(),
            failed: None,
            latency_ms: 0,
        }
    }

    fn push(&mut self, stage: DiagnosisStageKind, result: StageResult) {
        debug_assert_eq!(STAGE_ORDER[self.stages.len()], stage, "stage order");
        self.stages.push(DiagnosisStage { stage, result });
    }

    fn pass(&mut self, stage: DiagnosisStageKind, started: Instant, detail: Option<StageDetail>) {
        self.push(
            stage,
            StageResult::Passed {
                elapsed_ms: elapsed_ms(started),
                detail,
            },
        );
    }

    fn skip(&mut self, stage: DiagnosisStageKind, reason: SkipReason) {
        self.push(stage, StageResult::Skipped { reason });
    }

    /// Record a failure and mark every remaining stage as blocked.
    fn fail(
        &mut self,
        stage: DiagnosisStageKind,
        started: Instant,
        kind: FailureKind,
        message: String,
    ) {
        self.record(
            stage,
            StageResult::Failed {
                elapsed_ms: elapsed_ms(started),
                kind,
                message,
            },
        );
    }

    /// Record an outcome whose timing was measured earlier — a TLS
    /// handshake whose verdict waited on the startup exchange, since
    /// PostgreSQL can surface TLS alerts after the handshake future itself
    /// has completed. A failure blocks every later stage.
    fn record(&mut self, stage: DiagnosisStageKind, result: StageResult) {
        let failed = matches!(result, StageResult::Failed { .. });
        self.push(stage, result);
        if !failed {
            return;
        }
        self.failed = Some(stage);
        while self.stages.len() < STAGE_ORDER.len() {
            let next = STAGE_ORDER[self.stages.len()];
            self.push(
                next,
                StageResult::Skipped {
                    reason: SkipReason::BlockedByEarlierFailure,
                },
            );
        }
    }

    fn warn(&mut self, warning: DiagnosisWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn finish(self) -> ConnectionDiagnosis {
        debug_assert_eq!(self.stages.len(), STAGE_ORDER.len(), "every stage reported");
        let outcome = match self.failed {
            Some(stage) => DiagnosisOutcome::Failed { stage },
            None => DiagnosisOutcome::Reachable {
                latency_ms: self.latency_ms,
            },
        };
        ConnectionDiagnosis {
            engine: self.engine,
            stages: self.stages,
            outcome,
            warnings: self.warnings,
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

/// Run the ladder. The outer `Err` is reserved for credential-store and
/// tunnel-validation failures; every probe failure lands in the report.
pub(crate) async fn run(
    context: &crate::credentials::Context,
    pool: &SqlitePool,
    mode: CredentialStorageMode,
    connection: &StoredConnection,
) -> Result<ConnectionDiagnosis, String> {
    if let StoredConnection::PostgreSQL(pg) = connection {
        connect_spec::validate_connection(pg)?;
    }
    let mut report = Report::new(connection.engine());
    let route = tunnel::EphemeralRoute::new("diag");

    let tunnel_enabled = connection.ssh_tunnel().is_some_and(|config| config.enabled);
    let resolved: Cow<'_, StoredConnection> = if tunnel_enabled {
        let started = Instant::now();
        match tunnel::resolve_connection(context, pool, mode, route.key(), connection).await {
            Ok(resolved) => {
                let local_endpoint = format!("{}:{}", resolved.host(), resolved.port());
                report.pass(
                    DiagnosisStageKind::Tunnel,
                    started,
                    Some(StageDetail::Tunnel { local_endpoint }),
                );
                Cow::Owned(resolved)
            }
            Err(message) => {
                report.fail(
                    DiagnosisStageKind::Tunnel,
                    started,
                    FailureKind::TunnelFailed,
                    message,
                );
                return Ok(report.finish());
            }
        }
    } else {
        report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        Cow::Borrowed(connection)
    };

    match resolved.as_ref() {
        StoredConnection::PostgreSQL(pg) => {
            diagnose_postgres(pg, &mut report).await;
        }
        other => diagnose_generic(other, &mut report).await,
    }
    Ok(report.finish())
}

async fn diagnose_generic(connection: &StoredConnection, report: &mut Report) {
    for stage in [
        DiagnosisStageKind::Dns,
        DiagnosisStageKind::Tcp,
        DiagnosisStageKind::Tls,
        DiagnosisStageKind::Authentication,
    ] {
        report.skip(stage, SkipReason::NotApplicable);
    }
    let started = Instant::now();
    match dispatch::ping_connection(connection).await {
        Ok(result) => {
            report.latency_ms = result.latency_ms;
            report.pass(DiagnosisStageKind::Database, started, None);
        }
        Err(message) => report.fail(
            DiagnosisStageKind::Database,
            started,
            FailureKind::Other,
            message,
        ),
    }
}

/// Keep stage attribution for all endpoints while using exactly the same
/// DNS/TCP selection and time budget as the query session.
fn report_dial<T>(
    report: &mut Report,
    started: Instant,
    progress: connect_spec::DialProgress,
    result: io::Result<T>,
) -> Option<T> {
    let Some(tcp_started) = progress.tcp_started else {
        let timeout = result.is_err_and(|e| e.kind() == io::ErrorKind::TimedOut);
        report.fail(
            DiagnosisStageKind::Dns,
            started,
            if timeout {
                FailureKind::TimedOut
            } else {
                FailureKind::DnsUnresolvable
            },
            if timeout {
                "PostgreSQL host lookup timed out"
            } else {
                "No PostgreSQL endpoint resolved to 1–32 addresses"
            }
            .into(),
        );
        return None;
    };
    if progress.local {
        report.skip(DiagnosisStageKind::Dns, SkipReason::NotApplicable);
    } else {
        report.record(
            DiagnosisStageKind::Dns,
            StageResult::Passed {
                elapsed_ms: tcp_started.saturating_duration_since(started).as_millis() as u64,
                detail: Some(StageDetail::Dns {
                    addresses: progress
                        .addresses
                        .iter()
                        .map(|address| address.ip().to_string())
                        .collect(),
                }),
            },
        );
    }
    match result {
        Ok(socket) => {
            report.pass(DiagnosisStageKind::Tcp, tcp_started, None);
            Some(socket)
        }
        Err(error) => {
            let kind = tcp_failure(&error);
            report.fail(
                DiagnosisStageKind::Tcp,
                tcp_started,
                kind,
                if progress.local {
                    match error.kind() {
                        io::ErrorKind::NotFound => {
                            "No PostgreSQL socket found in this directory for the selected port"
                        }
                        io::ErrorKind::PermissionDenied => {
                            "Permission denied opening the PostgreSQL socket"
                        }
                        _ => "Could not connect to the local PostgreSQL socket",
                    }
                } else {
                    "No PostgreSQL endpoint accepted the connection"
                }
                .into(),
            );
            None
        }
    }
}

fn tcp_failure(error: &io::Error) -> FailureKind {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => FailureKind::ConnectionRefused,
        io::ErrorKind::TimedOut => FailureKind::TimedOut,
        io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown => FailureKind::Unreachable,
        _ => FailureKind::Other,
    }
}

/// Hand off a stream already negotiated by the TLS stage. Direct mode tells
/// tokio-postgres to skip SSLRequest, but still use the real TLS channel
/// binding data for SCRAM-SHA-256-PLUS.
struct EstablishedTls;
impl<S: tokio_postgres::tls::TlsStream + Unpin> TlsConnect<S> for EstablishedTls {
    type Stream = S;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<Result<S, Self::Error>>;
    fn connect(self, stream: S) -> Self::Future {
        std::future::ready(Ok(stream))
    }
}

fn established_tls(
    config: &mut tokio_postgres::Config,
    spec: &ResolvedPostgresConnectSpec,
) -> kerberos::Connector<EstablishedTls> {
    use tokio_postgres::config::{SslMode, SslNegotiation};
    config
        .ssl_mode(SslMode::Require)
        .ssl_negotiation(SslNegotiation::Direct);
    kerberos::Connector::new(EstablishedTls, spec)
}

async fn diagnose_postgres(pg: &crate::PgStoredConnection, report: &mut Report) {
    if let Err(message) = connect_spec::validate_connection(pg) {
        report.fail(
            DiagnosisStageKind::Dns,
            Instant::now(),
            FailureKind::Other,
            message,
        );
        return;
    }
    let spec = ResolvedPostgresConnectSpec::from_postgres(pg);
    let connect_timeout = spec.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT);
    let mode = spec.tls.mode;
    let pool_hostname_verification = tls::pool_hostname_verification(&spec.tls, &spec.host);
    postgres_transport_warnings(report, pg, &spec);
    let overall = Instant::now();
    let mut routes = match connect_spec::Routes::new(&spec) {
        Ok(routes) => routes,
        Err(message) => {
            report.fail(
                DiagnosisStageKind::Dns,
                overall,
                FailureKind::Other,
                message,
            );
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + connect_timeout;
    let mut choice = DiagnosisChoice::default();
    let client = loop {
        let mut progress = connect_spec::DialProgress::default();
        let result = tokio::time::timeout_at(deadline, routes.dial(&mut progress))
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        if result.is_err() && choice.tried {
            let Some(client) = choice.finish(report, overall) else {
                return;
            };
            break client;
        }
        choice.reset(report);
        let Some((stream, mut selected)) = report_dial(report, overall, progress, result) else {
            return;
        };
        let started = Instant::now();
        match tokio::time::timeout_at(deadline, routes.bind_passfile(&mut selected)).await {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                return passfile_failure(
                    report,
                    started,
                    FailureKind::InvalidLocalMaterial,
                    message,
                )
            }
            Err(_) => {
                return passfile_failure(
                    report,
                    started,
                    FailureKind::TimedOut,
                    "Reading the PostgreSQL password file timed out",
                )
            }
        }
        let attempt = diagnose_startup(stream, &selected, report, connect_timeout);
        let client = match tokio::time::timeout_at(deadline, attempt).await {
            Ok(Some(client)) => client,
            Ok(None) => {
                if selected.driver_options.passfile.is_some() {
                    for stage in &mut report.stages {
                        if matches!(
                            stage.stage,
                            DiagnosisStageKind::Authentication | DiagnosisStageKind::Database
                        ) {
                            if let StageResult::Failed { message, .. } = &mut stage.result {
                                *message =
                                    "PostgreSQL startup failed with the selected password file"
                                        .into();
                            }
                        }
                    }
                }
                return;
            }
            Err(_) => {
                report.fail(
                    STAGE_ORDER[report.stages.len()],
                    overall,
                    FailureKind::TimedOut,
                    "PostgreSQL startup timed out".into(),
                );
                return;
            }
        };
        if selected.has_target()
            && crate::postgres::dedicated::known_pooling(&selected)
                .is_some_and(crate::ConnectionPooling::pools_transactions)
        {
            report.fail(
                DiagnosisStageKind::Database,
                overall,
                FailureKind::Other,
                connect_spec::UNSTABLE_TARGET.into(),
            );
            return;
        }
        let verdict = match tokio::time::timeout_at(deadline, routes.target.check(&client)).await {
            Ok(Ok(verdict)) => verdict,
            result => {
                let kind = if result.is_err() {
                    FailureKind::TimedOut
                } else {
                    FailureKind::Other
                };
                report.fail(
                    DiagnosisStageKind::Database,
                    overall,
                    kind,
                    connect_spec::PROBE_FAILED.into(),
                );
                return;
            }
        };
        if let Some(client) = choice.consider(report, client, verdict) {
            break client;
        }
    };
    // database -------------------------------------------------------------
    let started = Instant::now();
    let version = client
        .query_one("SELECT current_setting('server_version')", &[])
        .await
        .map(|row| row.get::<_, String>(0));
    let server_version = match version {
        Ok(version) => version,
        Err(error) => {
            let view = connect_error::view_of(&error);
            report.fail(
                DiagnosisStageKind::Database,
                started,
                FailureKind::Other,
                if spec.driver_options.passfile.is_some() {
                    "Could not read the PostgreSQL server version".into()
                } else {
                    view.db_message.unwrap_or(view.message)
                },
            );
            return;
        }
    };
    // pg_stat_ssl only describes TLS, never GSS encryption.
    if !spec.driver_options.gss_encryption {
        // Leave the handshake-derived values in place on old servers.
        const SSL_INFO: &str = "SELECT ssl, version, cipher, client_dn IS NOT NULL \
             FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
        if let Ok(row) = client.query_one(SSL_INFO, &[]).await {
            let ssl: bool = row.get(0);
            let protocol: Option<String> = row.get(1);
            let cipher: Option<String> = row.get(2);
            let client_cert: bool = row.get(3);
            if let Some(DiagnosisStage {
                result: StageResult::Passed { detail, .. },
                ..
            }) = report
                .stages
                .iter_mut()
                .find(|s| s.stage == DiagnosisStageKind::Tls)
            {
                *detail = Some(tls_detail(
                    ssl,
                    protocol,
                    cipher,
                    client_cert,
                    mode,
                    pool_hostname_verification,
                ));
            }
        }
    }
    report.latency_ms = elapsed_ms(overall);
    report.pass(
        DiagnosisStageKind::Database,
        started,
        Some(StageDetail::Database { server_version }),
    );
}

fn passfile_failure(report: &mut Report, started: Instant, kind: FailureKind, message: &str) {
    // Matching requires the selected endpoint. Stop before writing any
    // startup bytes if that endpoint cannot be given its own login.
    report.skip(DiagnosisStageKind::Tls, SkipReason::NotApplicable);
    report.fail(
        DiagnosisStageKind::Authentication,
        started,
        kind,
        message.into(),
    );
}

/// For prefer-standby, keep the first primary's connection and matching
/// transport report together. No login is repeated to select a fallback.
struct DiagnosisChoice<T> {
    fallback: Option<(T, Report)>,
    tried: bool,
    warning_count: usize,
}

impl<T> Default for DiagnosisChoice<T> {
    fn default() -> Self {
        Self {
            fallback: None,
            tried: false,
            warning_count: 0,
        }
    }
}

impl<T> DiagnosisChoice<T> {
    fn reset(&mut self, report: &mut Report) {
        if !self.tried {
            self.warning_count = report.warnings.len();
        }
        report.stages.truncate(1);
        report.warnings.truncate(self.warning_count);
    }

    fn consider(
        &mut self,
        report: &Report,
        candidate: T,
        verdict: connect_spec::Verdict,
    ) -> Option<T> {
        self.tried = true;
        match verdict {
            connect_spec::Verdict::Accept => return Some(candidate),
            connect_spec::Verdict::Reserve if self.fallback.is_none() => {
                self.fallback = Some((candidate, report.clone()))
            }
            _ => {}
        }
        None
    }

    fn finish(self, report: &mut Report, started: Instant) -> Option<T> {
        if let Some((candidate, snapshot)) = self.fallback {
            *report = snapshot;
            return Some(candidate);
        }
        report.fail(
            DiagnosisStageKind::Database,
            started,
            FailureKind::Other,
            connect_spec::NO_MATCH.into(),
        );
        None
    }
}

async fn diagnose_startup(
    stream: connect_spec::Socket,
    spec: &ResolvedPostgresConnectSpec,
    report: &mut Report,
    connect_timeout: Duration,
) -> Option<tokio_postgres::Client> {
    let mut transport = spec.tls.clone();
    let stream = if transport.mode == PgTlsMode::Allow {
        let started = Instant::now();
        match allow::attempt(stream, spec, report, None).await {
            allow::Attempt::Plain(result) => {
                return finish_startup(
                    result
                        .map(|(client, _)| client)
                        .map_err(StartupError::Postgres),
                    None,
                    false,
                    report,
                    started,
                );
            }
            allow::Attempt::Require(stream) => {
                transport.mode = PgTlsMode::Require;
                stream
            }
            allow::Attempt::Failed => return None,
        }
    } else {
        stream
    };
    let mode = transport.mode;
    let pool_hostname_verification = tls::pool_hostname_verification(&transport, &spec.host);
    // tls ------------------------------------------------------------------
    let tls_started = Instant::now();
    let tls_config = match tls::postgres_config(&transport, &spec.driver_options) {
        Ok(config) => config,
        Err(error) => {
            report.fail(
                DiagnosisStageKind::Tls,
                tls_started,
                FailureKind::InvalidLocalMaterial,
                error.to_string(),
            );
            return None;
        }
    };
    let client_cert_configured = spec.tls.client_auth_configured();
    let mut config = spec.tokio_config();
    // TLS is negotiated here, by hand, so the handshake is attributable;
    // tokio-postgres then speaks the plain protocol over whatever stream
    // it is handed.
    config.ssl_mode(tokio_postgres::config::SslMode::Disable);

    // A completed handshake is held back until the startup exchange confirms
    // it: PostgreSQL can deliver TLS alerts (unknown CA, rejected client
    // certificate) after the client's handshake future has resolved, and
    // those belong to this stage, with the handshake's own timing.
    let mut handshake: Option<(u64, StageDetail)> = None;
    let startup = match tls_config {
        None if spec.driver_options.gss_encryption => {
            let result = tokio::time::timeout(connect_timeout, async {
                let target = kerberos::transport::target(spec)?;
                kerberos::transport::protect(stream, target).await
            })
            .await;
            let protected = match result {
                Ok(Ok(stream)) => stream,
                other => {
                    let kind = if other.is_err() {
                        FailureKind::TimedOut
                    } else {
                        FailureKind::HandshakeFailed
                    };
                    report.fail(
                        DiagnosisStageKind::Tls,
                        tls_started,
                        kind,
                        kerberos::transport::FAILURE.into(),
                    );
                    return None;
                }
            };
            handshake = Some((
                elapsed_ms(tls_started),
                tls_detail(
                    true,
                    Some("GSSAPI".into()),
                    None,
                    false,
                    mode,
                    pool_hostname_verification,
                ),
            ));
            connect_startup(&config, protected, NoTls, connect_timeout).await
        }
        None => {
            report.skip(DiagnosisStageKind::Tls, SkipReason::TlsDisabled);
            connect_startup(&config, stream, NoTls, connect_timeout).await
        }
        Some(tls_config) => {
            let mut stream = stream;
            let server_accepts = match tokio::time::timeout(
                connect_timeout,
                stream.negotiate_tls(spec.direct_tls()),
            )
            .await
            {
                Ok(Ok(accepts)) => accepts,
                Ok(Err(error)) => {
                    report.fail(
                        DiagnosisStageKind::Tls,
                        tls_started,
                        FailureKind::HandshakeFailed,
                        format!("SSLRequest failed: {error}"),
                    );
                    return None;
                }
                Err(_) => {
                    report.fail(
                        DiagnosisStageKind::Tls,
                        tls_started,
                        FailureKind::TimedOut,
                        "SSLRequest timed out".into(),
                    );
                    return None;
                }
            };
            if !server_accepts {
                if mode == PgTlsMode::Prefer {
                    // libpq semantics: fall back to plaintext on the same socket.
                    report.warn(DiagnosisWarning::NotEncrypted);
                    report.pass(
                        DiagnosisStageKind::Tls,
                        tls_started,
                        Some(tls_detail(
                            false,
                            None,
                            None,
                            false,
                            mode,
                            pool_hostname_verification,
                        )),
                    );
                    connect_startup(&config, stream, NoTls, connect_timeout).await
                } else {
                    report.fail(
                        DiagnosisStageKind::Tls,
                        tls_started,
                        FailureKind::ServerRefusedTls,
                        connect_error::tls_failure_message(TlsFailureKind::ServerRefusedTls, ""),
                    );
                    return None;
                }
            } else {
                let mut make = MakeRustlsConnect::new(rustls::ClientConfig::clone(
                    &spec.configure_tls(tls_config),
                ));
                let connector =
                    match <MakeRustlsConnect as MakeTlsConnect<connect_spec::Socket>>::make_tls_connect(
                        &mut make,
                        &spec.tls.server_name,
                    ) {
                        Ok(connector) => connector,
                        Err(error) => {
                            report.fail(
                                DiagnosisStageKind::Tls,
                                tls_started,
                                FailureKind::InvalidLocalMaterial,
                                format!(
                                    "Invalid TLS server name \"{}\": {error}",
                                    spec.tls.server_name
                                ),
                            );
                            return None;
                        }
                    };
                match tokio::time::timeout(connect_timeout, connector.connect(stream)).await {
                    Ok(Ok(tls_stream)) => {
                        handshake = Some((
                            elapsed_ms(tls_started),
                            tls_detail(true, None, None, false, mode, pool_hostname_verification),
                        ));
                        let tls = established_tls(&mut config, spec);
                        connect_startup(&config, tls_stream, tls, connect_timeout).await
                    }
                    Ok(Err(error)) => {
                        let view = connect_error::view_of_io(&error);
                        let kind = match connect_error::classify(&view, client_cert_configured) {
                            ConnectFailure::Tls(kind) => kind,
                            _ => TlsFailureKind::HandshakeFailed,
                        };
                        report.fail(
                            DiagnosisStageKind::Tls,
                            tls_started,
                            kind.into(),
                            connect_error::tls_failure_message(kind, &view.message),
                        );
                        return None;
                    }
                    Err(_) => {
                        report.fail(
                            DiagnosisStageKind::Tls,
                            tls_started,
                            FailureKind::TimedOut,
                            "TLS handshake timed out".into(),
                        );
                        return None;
                    }
                }
            }
        }
    };

    finish_startup(
        startup,
        handshake,
        client_cert_configured,
        report,
        Instant::now(),
    )
}

fn finish_startup(
    startup: Result<tokio_postgres::Client, StartupError>,
    mut handshake: Option<(u64, StageDetail)>,
    client_cert_configured: bool,
    report: &mut Report,
    started: Instant,
) -> Option<tokio_postgres::Client> {
    let client = match startup {
        Ok(client) => {
            confirm_handshake(report, handshake.take());
            client
        }
        Err(StartupError::Timeout) => {
            confirm_handshake(report, handshake.take());
            report.fail(
                DiagnosisStageKind::Authentication,
                started,
                FailureKind::TimedOut,
                "Server did not complete startup in time".into(),
            );
            return None;
        }
        Err(StartupError::Postgres(error)) if kerberos::is_denied(&error) => {
            confirm_handshake(report, handshake.take());
            report.fail(
                DiagnosisStageKind::Authentication,
                started,
                FailureKind::AuthenticationFailed,
                kerberos::FAILURE.into(),
            );
            return None;
        }
        Err(StartupError::Postgres(error)) => {
            let view = connect_error::view_of(&error);
            let failure = connect_error::classify(&view, client_cert_configured);
            if let ConnectFailure::Tls(kind) = &failure {
                if let Some((handshake_ms, _)) = handshake.take() {
                    report.record(
                        DiagnosisStageKind::Tls,
                        StageResult::Failed {
                            elapsed_ms: handshake_ms,
                            kind: (*kind).into(),
                            message: connect_error::tls_failure_message(*kind, &view.message),
                        },
                    );
                    return None;
                }
            }
            confirm_handshake(report, handshake.take());
            match failure {
                ConnectFailure::Authentication { message } => {
                    report.fail(
                        DiagnosisStageKind::Authentication,
                        started,
                        FailureKind::AuthenticationFailed,
                        message,
                    );
                }
                ConnectFailure::DatabaseMissing { message } => {
                    report.pass(DiagnosisStageKind::Authentication, started, None);
                    report.fail(
                        DiagnosisStageKind::Database,
                        started,
                        FailureKind::DatabaseMissing,
                        message,
                    );
                }
                ConnectFailure::Database { code, message, .. } => {
                    report.pass(DiagnosisStageKind::Authentication, started, None);
                    report.fail(
                        DiagnosisStageKind::Database,
                        started,
                        FailureKind::Other,
                        match code {
                            Some(code) => format!("{code}: {message}"),
                            None => message,
                        },
                    );
                }
                ConnectFailure::Tls(kind) => {
                    // No handshake was pending, so the stream was plaintext;
                    // attribute the error to the exchange that produced it.
                    report.fail(
                        DiagnosisStageKind::Authentication,
                        started,
                        kind.into(),
                        connect_error::tls_failure_message(kind, &view.message),
                    );
                }
                ConnectFailure::Io(_, message) | ConnectFailure::Other(message) => {
                    report.fail(
                        DiagnosisStageKind::Authentication,
                        started,
                        FailureKind::Other,
                        format!("Connection dropped during startup: {message}"),
                    );
                }
            }
            return None;
        }
    };
    report.pass(DiagnosisStageKind::Authentication, started, None);

    Some(client)
}

/// Record transport facts known from configuration before DNS or startup so
/// a later authentication/database failure cannot hide them.
fn postgres_transport_warnings(
    report: &mut Report,
    pg: &crate::PgStoredConnection,
    spec: &ResolvedPostgresConnectSpec,
) {
    // TLS is disabled for GSS, but that policy requires a mutually
    // authenticated encrypted stream and never permits plain startup.
    if spec.driver_options.gss_encryption {
        return;
    }
    let mode = spec.tls.mode;
    record_known_transport_warnings(
        report,
        mode,
        tls::pool_hostname_verification(&spec.tls, &spec.host),
    );
    if pg.environment == Environment::Production && !mode.verifies_chain() {
        report.warn(DiagnosisWarning::ProductionWithoutVerification);
    }
}

fn record_known_transport_warnings(
    report: &mut Report,
    mode: PgTlsMode,
    pool_hostname_verification: PoolHostnameVerification,
) {
    if mode == PgTlsMode::Disable {
        report.warn(DiagnosisWarning::NotEncrypted);
    }
    if pool_hostname_verification == PoolHostnameVerification::CaOnly {
        report.warn(DiagnosisWarning::PoolHostnameVerificationCaOnly);
    }
}

/// Push a handshake that the startup exchange did not contradict.
fn confirm_handshake(report: &mut Report, handshake: Option<(u64, StageDetail)>) {
    if let Some((elapsed_ms, detail)) = handshake {
        report.record(
            DiagnosisStageKind::Tls,
            StageResult::Passed {
                elapsed_ms,
                detail: Some(detail),
            },
        );
    }
}

fn tls_detail(
    encrypted: bool,
    protocol: Option<String>,
    cipher: Option<String>,
    client_certificate_presented: bool,
    mode: PgTlsMode,
    pool_hostname_verification: PoolHostnameVerification,
) -> StageDetail {
    StageDetail::Tls {
        encrypted,
        protocol,
        cipher,
        certificate_verified: encrypted && mode.verifies_chain(),
        hostname_verified: encrypted && mode.verifies_hostname(),
        client_certificate_presented,
        pool_hostname_verification,
    }
}

enum StartupError {
    Timeout,
    Postgres(tokio_postgres::Error),
}

async fn connect_startup<S, T>(
    config: &tokio_postgres::Config,
    stream: S,
    tls: T,
    timeout: Duration,
) -> Result<tokio_postgres::Client, StartupError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: TlsConnect<S> + Send,
    T::Stream: Send + 'static,
    T::Future: Send,
{
    match tokio::time::timeout(timeout, config.connect_raw(stream, tls)).await {
        Ok(Ok((client, connection))) => {
            tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(client)
        }
        Ok(Err(error)) => Err(StartupError::Postgres(error)),
        Err(_) => Err(StartupError::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_blocks_every_later_stage_and_names_the_stage() {
        let mut report = Report::new(DatabaseEngine::PostgreSQL);
        report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        report.fail(
            DiagnosisStageKind::Dns,
            Instant::now(),
            FailureKind::DnsUnresolvable,
            "nope".into(),
        );
        let diagnosis = report.finish();
        assert_eq!(diagnosis.stages.len(), 6);
        assert_eq!(
            diagnosis.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Dns
            }
        );
        for stage in &diagnosis.stages[2..] {
            assert_eq!(
                stage.result,
                StageResult::Skipped {
                    reason: SkipReason::BlockedByEarlierFailure
                }
            );
        }
        assert!(matches!(
            diagnosis.stages[1].result,
            StageResult::Failed {
                kind: FailureKind::DnsUnresolvable,
                ..
            }
        ));
    }

    #[test]
    fn warnings_dedupe_and_reachable_carries_latency() {
        let mut report = Report::new(DatabaseEngine::PostgreSQL);
        for stage in STAGE_ORDER {
            report.pass(stage, Instant::now(), None);
        }
        report.latency_ms = 42;
        report.warn(DiagnosisWarning::NotEncrypted);
        report.warn(DiagnosisWarning::NotEncrypted);
        let diagnosis = report.finish();
        assert_eq!(
            diagnosis.outcome,
            DiagnosisOutcome::Reachable { latency_ms: 42 }
        );
        assert_eq!(diagnosis.warnings, vec![DiagnosisWarning::NotEncrypted]);
    }

    #[test]
    fn known_transport_warnings_survive_a_later_authentication_failure() {
        for (mode, pool_verification, expected) in [
            (
                PgTlsMode::Disable,
                PoolHostnameVerification::NotApplicable,
                DiagnosisWarning::NotEncrypted,
            ),
            (
                PgTlsMode::VerifyFull,
                PoolHostnameVerification::CaOnly,
                DiagnosisWarning::PoolHostnameVerificationCaOnly,
            ),
        ] {
            let mut report = Report::new(DatabaseEngine::PostgreSQL);
            record_known_transport_warnings(&mut report, mode, pool_verification);
            report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
            report.pass(DiagnosisStageKind::Dns, Instant::now(), None);
            report.pass(DiagnosisStageKind::Tcp, Instant::now(), None);
            if mode == PgTlsMode::Disable {
                report.skip(DiagnosisStageKind::Tls, SkipReason::TlsDisabled);
            } else {
                report.pass(DiagnosisStageKind::Tls, Instant::now(), None);
            }
            report.fail(
                DiagnosisStageKind::Authentication,
                Instant::now(),
                FailureKind::AuthenticationFailed,
                "wrong password".into(),
            );

            let diagnosis = report.finish();
            assert_eq!(diagnosis.warnings, vec![expected]);
            assert_eq!(
                diagnosis.outcome,
                DiagnosisOutcome::Failed {
                    stage: DiagnosisStageKind::Authentication,
                }
            );
        }
    }

    #[test]
    fn a_late_tls_error_keeps_the_handshake_timing_and_blocks_startup_stages() {
        let mut report = Report::new(DatabaseEngine::PostgreSQL);
        report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        report.pass(DiagnosisStageKind::Dns, Instant::now(), None);
        report.pass(DiagnosisStageKind::Tcp, Instant::now(), None);

        report.record(
            DiagnosisStageKind::Tls,
            StageResult::Failed {
                elapsed_ms: 7,
                kind: FailureKind::HandshakeFailed,
                message: "late TLS alert".into(),
            },
        );
        let diagnosis = report.finish();

        assert_eq!(
            diagnosis.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Tls
            }
        );
        assert!(matches!(
            result_of(&diagnosis, DiagnosisStageKind::Tls),
            StageResult::Failed {
                elapsed_ms: 7,
                kind: FailureKind::HandshakeFailed,
                ..
            }
        ));
        for stage in [
            DiagnosisStageKind::Authentication,
            DiagnosisStageKind::Database,
        ] {
            assert_eq!(
                result_of(&diagnosis, stage),
                &StageResult::Skipped {
                    reason: SkipReason::BlockedByEarlierFailure
                }
            );
        }
    }

    #[test]
    fn a_confirmed_handshake_is_recorded_with_its_own_timing() {
        let mut report = Report::new(DatabaseEngine::PostgreSQL);
        report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        report.pass(DiagnosisStageKind::Dns, Instant::now(), None);
        report.pass(DiagnosisStageKind::Tcp, Instant::now(), None);

        confirm_handshake(&mut report, None);
        assert_eq!(report.stages.len(), 3, "nothing pending, nothing recorded");
        confirm_handshake(
            &mut report,
            Some((
                3,
                tls_detail(
                    true,
                    None,
                    None,
                    false,
                    PgTlsMode::VerifyFull,
                    PoolHostnameVerification::Full,
                ),
            )),
        );
        report.pass(DiagnosisStageKind::Authentication, Instant::now(), None);
        report.pass(DiagnosisStageKind::Database, Instant::now(), None);
        let diagnosis = report.finish();

        assert!(matches!(
            result_of(&diagnosis, DiagnosisStageKind::Tls),
            StageResult::Passed {
                elapsed_ms: 3,
                detail: Some(StageDetail::Tls { .. }),
            }
        ));
    }

    #[test]
    fn tls_detail_derives_verification_flags_from_the_mode() {
        let StageDetail::Tls {
            certificate_verified,
            hostname_verified,
            ..
        } = tls_detail(
            true,
            None,
            None,
            false,
            PgTlsMode::VerifyCa,
            PoolHostnameVerification::NotApplicable,
        )
        else {
            panic!("tls detail");
        };
        assert!(certificate_verified && !hostname_verified);
        let StageDetail::Tls {
            certificate_verified,
            ..
        } = tls_detail(
            false,
            None,
            None,
            false,
            PgTlsMode::VerifyFull,
            PoolHostnameVerification::Full,
        )
        else {
            panic!("tls detail");
        };
        assert!(!certificate_verified, "plaintext verifies nothing");
    }

    #[test]
    fn wire_shape_uses_kebab_free_camel_case_tags() {
        let json = serde_json::to_string(&StageResult::Failed {
            elapsed_ms: 3,
            kind: FailureKind::ServerRefusedTls,
            message: "m".into(),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"status":"failed","elapsedMs":3,"kind":"serverRefusedTls","message":"m"}"#
        );
        let json = serde_json::to_string(&DiagnosisOutcome::Failed {
            stage: DiagnosisStageKind::Authentication,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"failed","stage":"authentication"}"#);
    }

    /// The frontend store sends `{ payload: { connection, hydrateCredentialFrom } }`
    /// (`src/lib/store/connections.ts::diagnoseConnection`), omitting the key
    /// when no hydration is requested. Both shapes must decode.
    #[test]
    fn payload_decodes_the_frontend_wire_shape() {
        let connection =
            serde_json::to_value(StoredConnection::PostgreSQL(pg(15433, None))).unwrap();
        let hydrated: DiagnoseConnectionPayload = serde_json::from_value(serde_json::json!({
            "connection": connection,
            "hydrateCredentialFrom": "conn-1",
        }))
        .unwrap();
        assert_eq!(hydrated.hydrate_credential_from.as_deref(), Some("conn-1"));
        assert_eq!(hydrated.connection.password(), "dbunk");

        let bare: DiagnoseConnectionPayload =
            serde_json::from_value(serde_json::json!({ "connection": connection })).unwrap();
        assert_eq!(bare.hydrate_credential_from, None);
    }

    // Live tests -----------------------------------------------------------

    fn pg(port: u16, tls_options: Option<crate::PgTlsOptions>) -> crate::PgStoredConnection {
        crate::PgStoredConnection {
            organization: Default::default(),
            id: "diag".into(),
            name: "diag".into(),
            database: "dbunk_demo".into(),
            host: "127.0.0.1".into(),
            port,
            user: "dbunk".into(),
            password: "dbunk".into(),
            role: String::new(),
            environment: Default::default(),
            safe_mode: Default::default(),
            read_only: false,
            last_activity_at: None,
            ssl: true,
            tls_options,
            driver_options: Some(crate::PgDriverOptions {
                connect_timeout_ms: Some(5_000),
                ..Default::default()
            }),
            ssh_tunnel: Default::default(),
        }
    }

    fn fixture_cert(name: &str) -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../infrastructure/test-db/postgres-tls/certs")
            .join(name)
            .display()
            .to_string()
    }

    async fn diagnose(pg: crate::PgStoredConnection) -> ConnectionDiagnosis {
        let mut report = Report::new(DatabaseEngine::PostgreSQL);
        report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        diagnose_postgres(&pg, &mut report).await;
        report.finish()
    }

    fn result_of(d: &ConnectionDiagnosis, stage: DiagnosisStageKind) -> &StageResult {
        &d.stages.iter().find(|s| s.stage == stage).unwrap().result
    }

    fn tls_of(d: &ConnectionDiagnosis) -> (bool, bool, bool, bool) {
        match result_of(d, DiagnosisStageKind::Tls) {
            StageResult::Passed {
                detail:
                    Some(StageDetail::Tls {
                        encrypted,
                        certificate_verified,
                        hostname_verified,
                        client_certificate_presented,
                        ..
                    }),
                ..
            } => (
                *encrypted,
                *certificate_verified,
                *hostname_verified,
                *client_certificate_presented,
            ),
            other => panic!("tls stage: {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres"]
    async fn diagnosis_live_wrong_password_lands_on_authentication() {
        let mut pg = pg(15432, None);
        pg.password = "wrong".into();
        let d = diagnose(pg).await;
        assert_eq!(
            d.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Authentication
            }
        );
        assert!(matches!(
            result_of(&d, DiagnosisStageKind::Dns),
            StageResult::Passed { .. }
        ));
        assert!(matches!(
            result_of(&d, DiagnosisStageKind::Tcp),
            StageResult::Passed { .. }
        ));
        assert!(matches!(
            result_of(&d, DiagnosisStageKind::Authentication),
            StageResult::Failed {
                kind: FailureKind::AuthenticationFailed,
                ..
            }
        ));
        assert!(d.warnings.contains(&DiagnosisWarning::NotEncrypted));
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres"]
    async fn diagnosis_live_missing_database_lands_on_database() {
        let mut pg = pg(15432, None);
        pg.database = "no_such_db".into();
        let d = diagnose(pg).await;
        assert_eq!(
            d.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Database
            }
        );
        assert!(matches!(
            result_of(&d, DiagnosisStageKind::Database),
            StageResult::Failed {
                kind: FailureKind::DatabaseMissing,
                ..
            }
        ));
        assert!(d.warnings.contains(&DiagnosisWarning::NotEncrypted));
    }

    #[tokio::test]
    #[ignore = "requires nothing listening on 15499"]
    async fn diagnosis_live_closed_port_lands_on_tcp() {
        let d = diagnose(pg(15499, None)).await;
        assert_eq!(
            d.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Tcp
            }
        );
        assert!(matches!(
            result_of(&d, DiagnosisStageKind::Tcp),
            StageResult::Failed {
                kind: FailureKind::ConnectionRefused,
                ..
            }
        ));
    }

    #[tokio::test]
    #[ignore = "requires network DNS"]
    async fn diagnosis_live_bad_host_lands_on_dns() {
        let mut pg = pg(5432, None);
        pg.host = "nonexistent.invalid".into();
        let d = diagnose(pg).await;
        assert_eq!(
            d.outcome,
            DiagnosisOutcome::Failed {
                stage: DiagnosisStageKind::Dns
            }
        );
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres"]
    async fn diagnosis_live_prefer_against_plaintext_reports_not_encrypted() {
        let d = diagnose(pg(15432, None)).await;
        assert!(matches!(d.outcome, DiagnosisOutcome::Reachable { .. }));
        assert!(!tls_of(&d).0);
        assert!(d.warnings.contains(&DiagnosisWarning::NotEncrypted));
        let mut disabled = pg(
            15432,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::Disable,
                ..Default::default()
            }),
        );
        disabled.environment = Environment::Production;
        let d = diagnose(disabled).await;
        assert_eq!(
            result_of(&d, DiagnosisStageKind::Tls),
            &StageResult::Skipped {
                reason: SkipReason::TlsDisabled
            }
        );
        assert!(d
            .warnings
            .contains(&DiagnosisWarning::ProductionWithoutVerification));
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres-tls"]
    async fn diagnosis_live_verify_full_with_ca_verifies_everything() {
        let d = diagnose(pg(
            15433,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::VerifyFull,
                root_cert_path: Some(fixture_cert("ca.crt")),
                ..Default::default()
            }),
        ))
        .await;
        assert!(
            matches!(d.outcome, DiagnosisOutcome::Reachable { .. }),
            "{d:?}"
        );
        assert_eq!(tls_of(&d), (true, true, true, false));
        assert!(d.warnings.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres-tls"]
    async fn diagnosis_live_verify_ca_without_ca_is_untrusted_and_wrong_name_mismatches() {
        let d = diagnose(pg(
            15433,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::VerifyCa,
                ..Default::default()
            }),
        ))
        .await;
        assert!(
            matches!(
                result_of(&d, DiagnosisStageKind::Tls),
                StageResult::Failed {
                    kind: FailureKind::CertificateUntrusted,
                    ..
                }
            ),
            "{d:?}"
        );
        let d = diagnose(pg(
            15433,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::VerifyFull,
                root_cert_path: Some(fixture_cert("ca.crt")),
                server_name: Some("wrong.example".into()),
                ..Default::default()
            }),
        ))
        .await;
        assert!(
            matches!(
                result_of(&d, DiagnosisStageKind::Tls),
                StageResult::Failed {
                    kind: FailureKind::HostnameMismatch,
                    ..
                }
            ),
            "{d:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires make -C infrastructure/test-db postgres-tls"]
    async fn diagnosis_live_client_certificate_authenticates_and_encrypted_key_is_refused() {
        let mut pg_cert = pg(
            15433,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::VerifyFull,
                root_cert_path: Some(fixture_cert("ca.crt")),
                client_cert_path: Some(fixture_cert("client.crt")),
                client_key_path: Some(fixture_cert("client.key")),
                ..Default::default()
            }),
        );
        pg_cert.user = "dbunk_cert".into();
        pg_cert.password = String::new();
        let d = diagnose(pg_cert).await;
        assert!(
            matches!(d.outcome, DiagnosisOutcome::Reachable { .. }),
            "{d:?}"
        );
        assert!(tls_of(&d).3);

        let d = diagnose(pg(
            15433,
            Some(crate::PgTlsOptions {
                mode: PgTlsMode::Require,
                client_cert_path: Some(fixture_cert("client.crt")),
                client_key_path: Some(fixture_cert("client-encrypted.key")),
                ..Default::default()
            }),
        ))
        .await;
        match result_of(&d, DiagnosisStageKind::Tls) {
            StageResult::Failed {
                kind: FailureKind::InvalidLocalMaterial,
                message,
                ..
            } => {
                assert!(message.contains("client-encrypted.key"));
            }
            other => panic!("expected invalid material: {other:?}"),
        }
    }
}
