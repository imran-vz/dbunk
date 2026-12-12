//! Direct native diagnosis. Socket tasks remain owned through cancellation and
//! joined cleanup; the legacy Tauri diagnosis keeps its existing behavior.
//!
//! The deadline bounds asynchronous stages, not a hard wall-clock return time:
//! Tokio's platform DNS resolver and synchronous TLS-file/platform-root reads
//! can involve uninterruptible platform I/O. Cancelling DNS does not prove its
//! internal blocking resolver has stopped. Protocol socket drivers are owned
//! separately and always joined before this runner returns.
use super::*;
use crate::postgres::dedicated::wire::{Observed, WireState};
use crate::postgres::dedicated::{self, DriverJoins};
use std::future::Future;
use tokio::sync::watch;
mod types;
pub use types::*;
#[cfg(test)]
mod tests;

const MAX_DURATION: Duration = Duration::from_secs(10);
pub const CHANNEL_BINDING_LIMITATION: &str = "The probe and query sessions use the same SCRAM settings. Required channel binding uses the dedicated PostgreSQL driver.";

struct Probe<'a> {
    deadline: tokio::time::Instant,
    cancellation: watch::Receiver<bool>,
    drivers: &'a DriverJoins,
}
#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    Deadline,
}
impl Probe<'_> {
    async fn wait<T>(&mut self, future: impl Future<Output = T>) -> Result<T, Stop> {
        if *self.cancellation.borrow() || self.cancellation.has_changed().is_err() {
            return Err(Stop::Cancelled);
        }
        tokio::select! {
            biased;
            _ = async {
                loop {
                    if *self.cancellation.borrow() || self.cancellation.changed().await.is_err() { break; }
                }
            } => Err(Stop::Cancelled),
            _ = tokio::time::sleep_until(self.deadline) => Err(Stop::Deadline),
            result = future => Ok(result),
        }
    }
}
impl Drop for Probe<'_> {
    fn drop(&mut self) {
        self.drivers.abort_all();
    }
}

/// `drivers` must be a probe-local child of the backend shutdown owner. A
/// cancelled waiter may drop this future; the parent still owns every join.
#[cfg(test)]
pub(crate) async fn run(
    pg: &crate::PgStoredConnection,
    drivers: &DriverJoins,
    cancellation: watch::Receiver<bool>,
) -> Result<NativeDiagnosis, String> {
    run_routed(pg, TunnelStage::Direct, drivers, cancellation).await
}

/// Outcome of the caller-owned SSH route. The caller keeps the route guard
/// alive until this runner returns, then drops it to join the forward.
pub(crate) enum TunnelStage {
    Direct,
    Routed {
        started: Instant,
        local_endpoint: String,
    },
    Failed {
        started: Instant,
        message: String,
    },
}

/// `pg` is the resolved copy: for a routed connection its endpoint is already
/// the owned loopback forward.
pub(crate) async fn run_routed(
    pg: &crate::PgStoredConnection,
    tunnel: TunnelStage,
    drivers: &DriverJoins,
    cancellation: watch::Receiver<bool>,
) -> Result<NativeDiagnosis, String> {
    let mut report = Report::new(DatabaseEngine::PostgreSQL);
    match tunnel {
        TunnelStage::Direct => {
            if pg.ssh_tunnel.enabled {
                return Err("SSH-routed diagnosis requires an owned tunnel route".into());
            }
            report.skip(DiagnosisStageKind::Tunnel, SkipReason::NoTunnel);
        }
        TunnelStage::Routed {
            started,
            local_endpoint,
        } => report.pass(
            DiagnosisStageKind::Tunnel,
            started,
            Some(StageDetail::Tunnel { local_endpoint }),
        ),
        TunnelStage::Failed { started, message } => {
            report.fail(
                DiagnosisStageKind::Tunnel,
                started,
                FailureKind::TunnelFailed,
                message,
            );
            let report = NativeDiagnosis::from_legacy(report.finish());
            report
                .checked_heap_bytes()
                .ok_or_else(|| "Diagnosis report exceeds its bounded allowance".to_string())?;
            return Ok(report);
        }
    }
    connect_spec::validate_connection(pg)?;
    let mut spec = ResolvedPostgresConnectSpec::from_postgres(pg);
    let duration = spec
        .connect_timeout
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT)
        .min(MAX_DURATION);
    spec.connect_timeout = Some(duration);
    let mut probe = Probe {
        deadline: tokio::time::Instant::now() + duration,
        cancellation,
        drivers,
    };
    let result = diagnose(pg, &spec, &mut probe, &mut report).await;
    drivers.abort_all();
    drivers.drain().await;
    result?;
    if *probe.cancellation.borrow() || probe.cancellation.has_changed().is_err() {
        return Err("Connection diagnosis cancelled".into());
    }
    let report = NativeDiagnosis::from_legacy(report.finish());
    report
        .checked_heap_bytes()
        .ok_or_else(|| "Diagnosis report exceeds its bounded allowance".to_string())?;
    Ok(report)
}
fn stopped<T: Default>(
    stop: Stop,
    report: &mut Report,
    stage: DiagnosisStageKind,
    started: Instant,
) -> Result<T, String> {
    match stop {
        Stop::Cancelled => Err("Connection diagnosis cancelled".into()),
        Stop::Deadline => {
            report.fail(
                stage,
                started,
                FailureKind::TimedOut,
                "The diagnosis deadline expired during this stage".into(),
            );
            Ok(T::default())
        }
    }
}
fn fail(
    report: &mut Report,
    stage: DiagnosisStageKind,
    started: Instant,
    kind: FailureKind,
    message: &'static str,
) {
    report.fail(stage, started, kind, message.into());
}
async fn diagnose(
    pg: &crate::PgStoredConnection,
    spec: &ResolvedPostgresConnectSpec,
    probe: &mut Probe<'_>,
    report: &mut Report,
) -> Result<(), String> {
    let overall = Instant::now();
    postgres_transport_warnings(report, pg, spec);
    let mut routes = connect_spec::Routes::new(spec)?;
    let mut choice = DiagnosisChoice::default();
    let ((client, wire), selected) = loop {
        let mut progress = connect_spec::DialProgress::default();
        let result = match probe.wait(routes.dial(&mut progress)).await {
            Ok(result) => result,
            Err(Stop::Deadline) => Err(io::ErrorKind::TimedOut.into()),
            Err(Stop::Cancelled) => return Err("Connection diagnosis cancelled".into()),
        };
        if result.is_err() && choice.tried {
            let Some(candidate) = choice.finish(report, overall) else {
                return Ok(());
            };
            break candidate;
        }
        choice.reset(report);
        let Some((stream, mut selected)) = report_dial(report, overall, progress, result) else {
            return Ok(());
        };
        let started = Instant::now();
        match probe.wait(routes.bind_passfile(&mut selected)).await {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                passfile_failure(report, started, FailureKind::InvalidLocalMaterial, message);
                return Ok(());
            }
            Err(stop) => {
                report.skip(DiagnosisStageKind::Tls, SkipReason::NotApplicable);
                return stopped(stop, report, DiagnosisStageKind::Authentication, started);
            }
        }
        let Some(started) = diagnose_startup(stream, &selected, probe, report).await? else {
            return Ok(());
        };
        let verdict = match probe.wait(routes.target.check(&started.0)).await {
            Ok(Ok(verdict)) => verdict,
            Ok(Err(())) => {
                fail(
                    report,
                    DiagnosisStageKind::Database,
                    overall,
                    FailureKind::Other,
                    connect_spec::PROBE_FAILED,
                );
                return Ok(());
            }
            Err(stop) => return stopped(stop, report, DiagnosisStageKind::Database, overall),
        };
        if let Some(candidate) = choice.consider(report, (started, selected), verdict) {
            break candidate;
        }
    };
    database(&client, &wire, &selected, probe, report, overall).await
}

async fn diagnose_startup(
    mut stream: connect_spec::Socket,
    spec: &ResolvedPostgresConnectSpec,
    probe: &mut Probe<'_>,
    report: &mut Report,
) -> Result<Option<Started>, String> {
    let prepare = |socket: &connect_spec::Socket| {
        socket
            .prepare(spec)
            .map_err(|_| "Could not configure the PostgreSQL socket".to_string())
    };
    prepare(&stream)?;
    let mut transport = spec.tls.clone();
    if transport.mode == PgTlsMode::Allow {
        let started = Instant::now();
        let attempt = allow::attempt(stream, spec, report, Some(probe.drivers));
        match probe.wait(attempt).await {
            Err(stop) => {
                let stage = STAGE_ORDER[report.stages.len()];
                return stopped(stop, report, stage, started);
            }
            Ok(allow::Attempt::Plain(result)) => {
                return finish_startup(Ok(result), None, false, report, started);
            }
            Ok(allow::Attempt::Require(retry)) => {
                transport.mode = PgTlsMode::Require;
                prepare(&retry)?;
                stream = retry;
            }
            Ok(allow::Attempt::Failed) => return Ok(None),
        }
    }
    let mode = transport.mode;
    let verification = tls::pool_hostname_verification(&transport, &spec.host);
    let tls_started = Instant::now();
    let tls_config = match tls::native::postgres_config(&transport, &spec.driver_options) {
        Ok(config) => config,
        Err(_) => {
            fail(
                report,
                DiagnosisStageKind::Tls,
                tls_started,
                FailureKind::InvalidLocalMaterial,
                "Local certificate or private-key material could not be used",
            );
            return Ok(None);
        }
    };
    let mut config = spec.tokio_config();
    config.ssl_mode(tokio_postgres::config::SslMode::Disable);
    let client_cert = spec.tls.client_auth_configured();
    let mut handshake = None;
    let auth_started;
    let startup = if spec.driver_options.gss_encryption {
        let result = probe
            .wait(async {
                let target = kerberos::transport::target(spec)?;
                kerberos::transport::protect(stream, target).await
            })
            .await;
        let secured = match result {
            Err(stop) => return stopped(stop, report, DiagnosisStageKind::Tls, tls_started),
            Ok(Err(_)) => {
                fail(
                    report,
                    DiagnosisStageKind::Tls,
                    tls_started,
                    FailureKind::HandshakeFailed,
                    kerberos::transport::FAILURE,
                );
                return Ok(None);
            }
            Ok(Ok(socket)) => socket,
        };
        handshake = Some((
            elapsed_ms(tls_started),
            tls_detail(true, Some("GSSAPI".into()), None, false, mode, verification),
        ));
        auth_started = Instant::now();
        startup(&config, secured, NoTls, probe).await
    } else if let Some(tls_config) = tls_config {
        let accepts = match probe.wait(stream.negotiate_tls(spec.direct_tls())).await {
            Err(stop) => return stopped(stop, report, DiagnosisStageKind::Tls, tls_started),
            Ok(Err(_)) => {
                fail(
                    report,
                    DiagnosisStageKind::Tls,
                    tls_started,
                    FailureKind::HandshakeFailed,
                    "The server did not complete the PostgreSQL TLS request",
                );
                return Ok(None);
            }
            Ok(Ok(accepts)) => accepts,
        };
        if !accepts {
            if mode != PgTlsMode::Prefer {
                fail(
                    report,
                    DiagnosisStageKind::Tls,
                    tls_started,
                    FailureKind::ServerRefusedTls,
                    "The server does not support TLS on this port",
                );
                return Ok(None);
            }
            report.warn(DiagnosisWarning::NotEncrypted);
            report.pass(
                DiagnosisStageKind::Tls,
                tls_started,
                Some(tls_detail(false, None, None, false, mode, verification)),
            );
            auth_started = Instant::now();
            startup(&config, stream, NoTls, probe).await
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
                    Err(_) => {
                        fail(
                            report,
                            DiagnosisStageKind::Tls,
                            tls_started,
                            FailureKind::InvalidLocalMaterial,
                            "The TLS server name is invalid",
                        );
                        return Ok(None);
                    }
                };
            let stream = match probe.wait(connector.connect(stream)).await {
                Err(stop) => return stopped(stop, report, DiagnosisStageKind::Tls, tls_started),
                Ok(Err(error)) => {
                    let view = connect_error::view_of_io(&error);
                    let kind = match connect_error::classify(&view, client_cert) {
                        ConnectFailure::Tls(kind) => kind,
                        _ => TlsFailureKind::HandshakeFailed,
                    };
                    fail(
                        report,
                        DiagnosisStageKind::Tls,
                        tls_started,
                        kind.into(),
                        "TLS verification or handshake failed; no server error text is retained",
                    );
                    return Ok(None);
                }
                Ok(Ok(stream)) => stream,
            };
            handshake = Some((
                elapsed_ms(tls_started),
                tls_detail(true, None, None, false, mode, verification),
            ));
            auth_started = Instant::now();
            let tls = established_tls(&mut config, spec);
            startup(&config, stream, tls, probe).await
        }
    } else {
        report.skip(DiagnosisStageKind::Tls, SkipReason::TlsDisabled);
        auth_started = Instant::now();
        startup(&config, stream, NoTls, probe).await
    };
    finish_startup(startup, handshake, client_cert, report, auth_started)
}

fn finish_startup(
    startup: Result<Result<Started, tokio_postgres::Error>, Stop>,
    mut handshake: Option<(u64, StageDetail)>,
    client_cert: bool,
    report: &mut Report,
    auth_started: Instant,
) -> Result<Option<Started>, String> {
    let client = match startup {
        Err(stop) => {
            confirm_handshake(report, handshake.take());
            return stopped(
                stop,
                report,
                DiagnosisStageKind::Authentication,
                auth_started,
            );
        }
        Ok(Err(error)) if kerberos::is_denied(&error) => {
            confirm_handshake(report, handshake.take());
            fail(
                report,
                DiagnosisStageKind::Authentication,
                auth_started,
                FailureKind::AuthenticationFailed,
                kerberos::FAILURE,
            );
            return Ok(None);
        }
        Ok(Err(error)) => {
            let failure = connect_error::classify(&connect_error::view_of(&error), client_cert);
            if let ConnectFailure::Tls(kind) = failure {
                if let Some((elapsed_ms, _)) = handshake.take() {
                    report.record(
                        DiagnosisStageKind::Tls,
                        StageResult::Failed {
                            elapsed_ms,
                            kind: kind.into(),
                            message: "The server rejected the TLS startup exchange".into(),
                        },
                    );
                    return Ok(None);
                }
            }
            confirm_handshake(report, handshake.take());
            match failure {
                ConnectFailure::Authentication { .. } => fail(
                    report,
                    DiagnosisStageKind::Authentication,
                    auth_started,
                    FailureKind::AuthenticationFailed,
                    "The server rejected authentication",
                ),
                ConnectFailure::DatabaseMissing { .. } => {
                    report.pass(DiagnosisStageKind::Authentication, auth_started, None);
                    fail(
                        report,
                        DiagnosisStageKind::Database,
                        Instant::now(),
                        FailureKind::DatabaseMissing,
                        "The requested database does not exist",
                    );
                }
                ConnectFailure::Database { .. } => {
                    report.pass(DiagnosisStageKind::Authentication, auth_started, None);
                    fail(
                        report,
                        DiagnosisStageKind::Database,
                        Instant::now(),
                        FailureKind::Other,
                        "The server refused database startup",
                    );
                }
                _ => fail(
                    report,
                    DiagnosisStageKind::Authentication,
                    auth_started,
                    FailureKind::Other,
                    "The connection ended during startup",
                ),
            }
            return Ok(None);
        }
        Ok(Ok(client)) => {
            confirm_handshake(report, handshake.take());
            client
        }
    };
    report.pass(DiagnosisStageKind::Authentication, auth_started, None);
    Ok(Some(client))
}

type Started = (tokio_postgres::Client, std::sync::Arc<WireState>);

/// TLS, if any, is already established on `stream`; the startup exchange is
/// observed so pooling can be classified.
async fn startup<S, T>(
    config: &tokio_postgres::Config,
    stream: S,
    tls: T,
    probe: &mut Probe<'_>,
) -> Result<Result<Started, tokio_postgres::Error>, Stop>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: TlsConnect<Observed<S>> + Send,
    T::Stream: Send + 'static,
    T::Future: Send,
{
    let drivers = probe.drivers;
    let wire = WireState::new();
    probe
        .wait(async move {
            let stream = Observed::socket(stream, wire.clone());
            let (client, connection) = config.connect_raw(stream, tls).await?;
            drivers.track_task(tokio::spawn(async move {
                let _ = connection.await;
            }));
            Ok((client, wire))
        })
        .await
}
async fn database(
    client: &tokio_postgres::Client,
    wire: &WireState,
    spec: &ResolvedPostgresConnectSpec,
    probe: &mut Probe<'_>,
    report: &mut Report,
    overall: Instant,
) -> Result<(), String> {
    let started = Instant::now();
    let pooling = match probe
        .wait(dedicated::detect_pooling(spec, client, wire))
        .await
    {
        Err(stop) => return stopped(stop, report, DiagnosisStageKind::Database, started),
        Ok(pooling) => pooling,
    };
    let mut options = crate::postgres::options::driver_option_sql(
        &spec.driver_options,
        spec.safety_policy.read_only,
    );
    if pooling.pools_transactions() && spec.has_target() {
        fail(
            report,
            DiagnosisStageKind::Database,
            started,
            FailureKind::Other,
            connect_spec::UNSTABLE_TARGET,
        );
        return Ok(());
    }
    if pooling.pools_transactions() {
        // A session SET would stay on a pooled server process for other
        // clients; the regular drivers do not send them either.
        report.warn(DiagnosisWarning::TransactionPooler);
        if !options.is_empty() {
            report.warn(DiagnosisWarning::SessionOptionsNotApplied);
        }
        options.clear();
    }
    // Preserve the earlier native Test action's session-option validation.
    // These statements affect only the disposable probe connection.
    for sql in options {
        match probe.wait(client.batch_execute(&sql)).await {
            Err(stop) => return stopped(stop, report, DiagnosisStageKind::Database, started),
            Ok(Err(_)) => {
                fail(
                    report,
                    DiagnosisStageKind::Database,
                    started,
                    FailureKind::Other,
                    "Configured PostgreSQL session options could not be applied",
                );
                return Ok(());
            }
            Ok(Ok(())) => {}
        }
    }
    let mode = spec.tls.mode;
    let verification = tls::pool_hostname_verification(&spec.tls, &spec.host);
    let result = probe
        .wait(client.query_one(
            "SELECT CASE WHEN octet_length(current_setting('server_version')) <= 1024 \
             THEN current_setting('server_version') END",
            &[],
        ))
        .await;
    let version = match result {
        Err(stop) => return stopped(stop, report, DiagnosisStageKind::Database, started),
        Ok(Err(_)) => {
            fail(
                report,
                DiagnosisStageKind::Database,
                started,
                FailureKind::Other,
                "The server version could not be read",
            );
            return Ok(());
        }
        Ok(Ok(row)) => match row.try_get::<_, Option<String>>(0) {
            Ok(Some(value)) if value.len() <= 1024 => value,
            _ => {
                fail(
                    report,
                    DiagnosisStageKind::Database,
                    started,
                    FailureKind::Other,
                    "The server version was missing or exceeded its limit",
                );
                return Ok(());
            }
        },
    };
    // pg_stat_ssl describes TLS only. It would report a GSS session as plaintext.
    if !spec.driver_options.gss_encryption {
        let ssl = probe
            .wait(client.query_one(
                "SELECT ssl, CASE WHEN octet_length(version)<=128 THEN version END, \
             CASE WHEN octet_length(cipher)<=128 THEN cipher END, client_dn IS NOT NULL \
             FROM pg_stat_ssl WHERE pid=pg_backend_pid()",
                &[],
            ))
            .await;
        match ssl {
            Err(stop) => return stopped(stop, report, DiagnosisStageKind::Database, started),
            Ok(Ok(row)) => {
                if let (Ok(encrypted), Ok(protocol), Ok(cipher), Ok(client_cert)) = (
                    row.try_get::<_, bool>(0),
                    row.try_get::<_, Option<String>>(1),
                    row.try_get::<_, Option<String>>(2),
                    row.try_get::<_, bool>(3),
                ) {
                    if protocol.as_ref().is_none_or(|value| value.len() <= 128)
                        && cipher.as_ref().is_none_or(|value| value.len() <= 128)
                    {
                        if let Some(stage) = report
                            .stages
                            .iter_mut()
                            .find(|stage| stage.stage == DiagnosisStageKind::Tls)
                        {
                            if matches!(stage.result, StageResult::Passed { .. }) {
                                stage.result = StageResult::Passed {
                                    elapsed_ms: match stage.result {
                                        StageResult::Passed { elapsed_ms, .. } => elapsed_ms,
                                        _ => 0,
                                    },
                                    detail: Some(tls_detail(
                                        encrypted,
                                        protocol,
                                        cipher,
                                        client_cert,
                                        mode,
                                        verification,
                                    )),
                                };
                            }
                        }
                    }
                }
            }
            Ok(Err(_)) => {} // Optional server observation; retain successful handshake facts.
        }
    }
    report.latency_ms = elapsed_ms(overall);
    report.pass(
        DiagnosisStageKind::Database,
        started,
        Some(StageDetail::Database {
            server_version: version,
        }),
    );
    Ok(())
}
