//! The plaintext leg of sslmode=allow. Both probes wrap the entire exchange
//! and any redial in the original connection deadline.
use super::*;
use crate::postgres::dedicated::{
    wire::{Observed, WireState},
    DriverJoins,
};
use std::sync::Arc;
use tokio_postgres::{error::SqlState, Client};

pub(super) enum Attempt {
    Plain(Result<(Client, Arc<WireState>), tokio_postgres::Error>),
    Require(connect_spec::Socket),
    Failed,
}

pub(super) async fn attempt(
    stream: connect_spec::Socket,
    spec: &ResolvedPostgresConnectSpec,
    report: &mut Report,
    drivers: Option<&DriverJoins>,
) -> Attempt {
    let started = Instant::now();
    let Ok(peer) = stream.tcp_peer() else {
        report.fail(
            DiagnosisStageKind::Tls,
            started,
            FailureKind::Other,
            "The PostgreSQL TCP peer could not be determined".into(),
        );
        return Attempt::Failed;
    };
    // Record the actual transport before waiting. A timeout or dropped
    // connection on this leg must still report plaintext authentication.
    let warning_count = report.warnings.len();
    report.warn(DiagnosisWarning::NotEncrypted);
    report.pass(
        DiagnosisStageKind::Tls,
        started,
        Some(tls_detail(
            false,
            None,
            None,
            false,
            spec.tls.mode,
            tls::pool_hostname_verification(&spec.tls, &spec.host),
        )),
    );
    let mut config = spec.tokio_config();
    config.ssl_mode(tokio_postgres::config::SslMode::Disable);
    let wire = WireState::new();
    let stream = Observed::socket(stream, wire.clone());
    match config.connect_raw(stream, NoTls).await {
        Ok((client, connection)) => {
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            if let Some(drivers) = drivers {
                drivers.track_task(task);
            }
            return Attempt::Plain(Ok((client, wire)));
        }
        // The first response must be an ErrorResponse with 28000. A
        // challenge, AuthenticationOk, wrong password or I/O error is final.
        Err(error)
            if wire.allow_tls_retry()
                && error.code() == Some(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION) => {}
        Err(error) => return Attempt::Plain(Err(error)),
    }

    // Keep the tunnel and DNS stages. The selected transport is now a
    // distinct TCP connection to exactly the same peer, with TLS required.
    report.stages.truncate(2);
    report.warnings.truncate(warning_count);
    let started = Instant::now();
    match connect_spec::Socket::redial_tcp(peer).await {
        Ok(stream) => {
            report.pass(DiagnosisStageKind::Tcp, started, None);
            Attempt::Require(stream)
        }
        Err(error) => {
            report.fail(
                DiagnosisStageKind::Tcp,
                started,
                tcp_failure(&error),
                "Could not reconnect to the selected PostgreSQL endpoint for TLS".into(),
            );
            Attempt::Failed
        }
    }
}
