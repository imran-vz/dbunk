use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
fn pg(port: u16, mode: PgTlsMode, timeout: u32) -> crate::PgStoredConnection {
    crate::PgStoredConnection {
        organization: Default::default(),
        id: "owned-unit-probe".into(),
        name: "Owned unit probe".into(),
        database: "test".into(),
        host: "127.0.0.1".into(),
        port,
        user: "test".into(),
        password: "secret-must-not-appear".into(),
        role: String::new(),
        environment: Default::default(),
        safe_mode: Default::default(),
        read_only: false,
        last_activity_at: None,
        ssl: mode != PgTlsMode::Disable,
        tls_options: Some(crate::PgTlsOptions {
            mode,
            ..Default::default()
        }),
        driver_options: Some(crate::PgDriverOptions {
            connect_timeout_ms: Some(timeout),
            ..Default::default()
        }),
        ssh_tunnel: Default::default(),
    }
}
async fn startup_packet(stream: &mut (impl tokio::io::AsyncRead + Unpin)) {
    let length = stream.read_u32().await.unwrap() as usize;
    assert!((9..8192).contains(&length));
    let mut payload = vec![0; length - 4];
    stream.read_exact(&mut payload).await.unwrap();
    assert!(matches!(&payload[..4], [0, 3, 0, 0 | 2]));
}
async fn ready(stream: &mut TcpStream) {
    stream
        .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
        .await
        .unwrap();
}
async fn closed(mut stream: TcpStream) {
    let mut bytes = [0; 4096];
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match stream.read(&mut bytes).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("owned probe socket must close before joined completion");
}

#[cfg(unix)]
#[tokio::test]
async fn missing_passfile_entry_fails_before_startup_without_disclosing_the_path_or_value() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut profile = pg(
        listener.local_addr().unwrap().port(),
        PgTlsMode::Disable,
        2000,
    );
    profile.password.clear();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "other.example:*:*:*:SECRET").unwrap();
    profile.driver_options.as_mut().unwrap().passfile = Some(file.path().to_str().unwrap().into());
    let (_cancel, receiver) = watch::channel(false);
    let result = run(&profile, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(2), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.read(&mut [0u8; 1]).await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(sent, 0);
    assert!(matches!(
        result.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Authentication
        }
    ));
    let NativeStageResult::Failed { message, .. } = &result.stages[4].result else {
        panic!("expected failed authentication")
    };
    assert!(message.contains("password file"));
    assert!(!message.contains("SECRET") && !message.contains(file.path().to_str().unwrap()));
}
#[tokio::test]
async fn database_deadline_is_not_misattributed_and_driver_is_joined() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        startup_packet(&mut stream).await;
        ready(&mut stream).await;
        closed(stream).await;
    });
    let (_cancel, receiver) = watch::channel(false);
    let drivers = DriverJoins::default();
    let report = run(&pg(port, PgTlsMode::Disable, 150), &drivers, receiver)
        .await
        .unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Database
        }
    ));
    assert!(matches!(
        report.stages[4].result,
        NativeStageResult::Passed { .. }
    ));
    assert!(matches!(
        report.stages[5].result,
        NativeStageResult::Failed {
            kind: NativeFailureKind::TimedOut,
            ..
        }
    ));
    server.await.unwrap();
    assert!(report.checked_heap_bytes().is_some());
}
#[tokio::test]
async fn cancellation_after_startup_closes_and_joins_driver() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (entered, started) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        startup_packet(&mut stream).await;
        ready(&mut stream).await;
        let mut byte = [0];
        stream.read_exact(&mut byte).await.unwrap();
        let _ = entered.send(());
        closed(stream).await;
    });
    let (cancel, receiver) = watch::channel(false);
    let drivers = DriverJoins::default();
    let probe =
        tokio::spawn(
            async move { run(&pg(port, PgTlsMode::Disable, 2000), &drivers, receiver).await },
        );
    started.await.unwrap();
    cancel.send(true).unwrap();
    assert!(probe.await.unwrap().unwrap_err().contains("cancelled"));
    server.await.unwrap();
}
#[tokio::test]
async fn failed_authentication_does_not_echo_server_or_password() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        startup_packet(&mut stream).await;
        let body = b"SERROR\0C28P01\0Mserver-secret-echo\0\0";
        let mut packet = vec![b'E'];
        packet.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        packet.extend_from_slice(body);
        stream.write_all(&packet).await.unwrap();
    });
    let (_cancel, receiver) = watch::channel(false);
    let report = run(
        &pg(port, PgTlsMode::Disable, 2000),
        &DriverJoins::default(),
        receiver,
    )
    .await
    .unwrap();
    server.await.unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Authentication
        }
    ));
    assert!(matches!(
        report.stages[5].result,
        NativeStageResult::Skipped {
            reason: NativeSkipReason::BlockedByEarlierFailure
        }
    ));
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("server-secret-echo"));
    assert!(!json.contains("secret-must-not-appear"));
}
#[tokio::test]
async fn prefer_fallback_remains_visible_after_authentication_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 8];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
        stream.write_all(b"N").await.unwrap();
        startup_packet(&mut stream).await;
        let body = b"SERROR\0C28P01\0Mauthentication refused\0\0";
        let mut packet = vec![b'E'];
        packet.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        packet.extend_from_slice(body);
        stream.write_all(&packet).await.unwrap();
        closed(stream).await;
    });
    let (_cancel, receiver) = watch::channel(false);
    let report = run(
        &pg(port, PgTlsMode::Prefer, 2000),
        &DriverJoins::default(),
        receiver,
    )
    .await
    .unwrap();
    server.await.unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Authentication
        }
    ));
    assert!(matches!(
        report.stages[3].result,
        NativeStageResult::Passed {
            detail: Some(NativeStageDetail::Tls {
                encrypted: false,
                certificate_verified: false,
                hostname_verified: false,
                client_certificate_presented: false,
                ..
            }),
            ..
        }
    ));
    assert!(report
        .warnings
        .contains(&NativeDiagnosisWarning::NotEncrypted));
}

#[tokio::test]
async fn tls_deadline_and_dropped_control_are_explicit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        closed(stream).await;
    });
    let (_cancel, receiver) = watch::channel(false);
    let report = run(
        &pg(port, PgTlsMode::Require, 150),
        &DriverJoins::default(),
        receiver,
    )
    .await
    .unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Tls
        }
    ));
    server.await.unwrap();
    let (sender, receiver) = watch::channel(false);
    drop(sender);
    assert!(run(
        &pg(port, PgTlsMode::Disable, 2000),
        &DriverJoins::default(),
        receiver
    )
    .await
    .unwrap_err()
    .contains("cancelled"));
}
#[test]
fn report_bound_accounts_actual_capacity() {
    let mut report = Report::new(DatabaseEngine::PostgreSQL);
    report.fail(
        DiagnosisStageKind::Tunnel,
        Instant::now(),
        FailureKind::Other,
        "bounded".into(),
    );
    let mut report = NativeDiagnosis::from_legacy(report.finish());
    assert!(report.checked_heap_bytes().is_some());
    if let NativeStageResult::Failed { message, .. } = &mut report.stages[0].result {
        message.reserve(MAX_DIAGNOSIS_BYTES);
    }
    assert!(report.checked_heap_bytes().is_none());
}

#[tokio::test]
async fn session_option_failure_is_database_failure_and_never_reachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        startup_packet(&mut stream).await;
        ready(&mut stream).await;
        assert_eq!(stream.read_u8().await.unwrap(), b'Q');
        let size = stream.read_u32().await.unwrap();
        assert!(size < 4096);
        let mut sql = vec![0; size as usize - 4];
        stream.read_exact(&mut sql).await.unwrap();
        assert_eq!(sql, b"SET ROLE \"missing-role\"\0");
        let body = b"SERROR\0C42704\0Mprivate-server-detail\0\0";
        stream.write_u8(b'E').await.unwrap();
        stream.write_u32((body.len() + 4) as u32).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.write_all(b"Z\0\0\0\x05I").await.unwrap();
        closed(stream).await;
    });
    let mut connection = pg(port, PgTlsMode::Disable, 2000);
    connection.driver_options.as_mut().unwrap().default_role = Some("missing-role".into());
    let (_cancel, receiver) = watch::channel(false);
    let report = run(&connection, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    server.await.unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Database
        }
    ));
    assert!(matches!(
        report.stages[4].result,
        NativeStageResult::Passed { .. }
    ));
    assert!(
        matches!(&report.stages[5].result, NativeStageResult::Failed { message, .. } if message == "Configured PostgreSQL session options could not be applied")
    );
}

fn test_tls_acceptor() -> tokio_rustls::TlsAcceptor {
    versioned_acceptor(rustls::DEFAULT_VERSIONS)
}

fn versioned_acceptor(
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> tokio_rustls::TlsAcceptor {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    use std::sync::Arc;
    let cert = CertificateDer::from_pem_file(tls::testdata("db-example.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(tls::testdata("client-key.pem")).unwrap();
    let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(versions)
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
}

#[tokio::test]
async fn dedicated_tls_floor_rejects_a_tls12_only_server() {
    let mut options = crate::PgDriverOptions::default();
    let transport = tls::ResolvedTls::with_mode("db.example", PgTlsMode::Require);
    for (minimum, accepted) in [("TLSv1.2", true), ("TLSv1.3", false)] {
        options.ssl_min_protocol_version = Some(minimum.into());
        let config = tls::postgres_config(&transport, &options).unwrap().unwrap();
        let client = tokio_rustls::TlsConnector::from(config);
        let server = versioned_acceptor(&[&rustls::version::TLS12]);
        let (a, b) = tokio::io::duplex(16 * 1024);
        let (client, server) = tokio::join!(
            client.connect("db.example".try_into().unwrap(), a),
            server.accept(b)
        );
        assert_eq!(client.is_ok(), accepted);
        assert_eq!(server.is_ok(), accepted);
    }
}

#[tokio::test]
async fn direct_tls_never_sends_startup_to_a_peer_without_postgres_alpn() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut settings = pg(
        listener.local_addr().unwrap().port(),
        PgTlsMode::Require,
        5000,
    );
    let options = settings.driver_options.as_mut().unwrap();
    options.ssl_negotiation = Some("direct".into());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // This endpoint accepts TLS but deliberately offers no ALPN.
        let mut tls = test_tls_acceptor().accept(stream).await.unwrap();
        let mut first = [0];
        assert!(!matches!(tls.read(&mut first).await, Ok(1)));
    });
    let (_cancel, receiver) = watch::channel(false);
    let report = run(&settings, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Tls
        }
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

/// A synthetic TLS peer advertises both SCRAM mechanisms, then stops at the
/// first SASL packet. This exercises the binding decision without a database.
#[tokio::test]
async fn staged_tls_preserves_channel_binding_on_the_selected_endpoint() {
    use tokio::net::{TcpListener, TcpSocket};
    let unavailable = TcpSocket::new_v4().unwrap();
    unavailable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let standby = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let standby_addr = standby.local_addr().unwrap();
    let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cert_path = tls::testdata("db-example.pem");
    let server = tokio::spawn(async move {
        let (mut stream, _) = standby.accept().await.unwrap();
        let mut request = [0; 8];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
        stream.write_all(b"S").await.unwrap();
        let mut tls = test_tls_acceptor().accept(stream).await.unwrap();
        assert_eq!(
            tls.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_2)
        );
        let len = tls.read_u32().await.unwrap() as usize;
        assert!((8..8192).contains(&len));
        tls.read_exact(&mut vec![0; len - 4]).await.unwrap();
        let mechanisms = b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0";
        tls.write_u8(b'R').await.unwrap();
        tls.write_u32((8 + mechanisms.len()) as u32).await.unwrap();
        tls.write_u32(10).await.unwrap();
        tls.write_all(mechanisms).await.unwrap();
        tls.flush().await.unwrap();
        assert_eq!(tls.read_u8().await.unwrap(), b'p');
        let len = tls.read_u32().await.unwrap() as usize;
        assert!((8..8192).contains(&len));
        let mut response = vec![0; len - 4];
        tls.read_exact(&mut response).await.unwrap();
        assert!(response.starts_with(b"SCRAM-SHA-256-PLUS\0"));
    });
    let mut settings = pg(
        unavailable.local_addr().unwrap().port(),
        PgTlsMode::VerifyFull,
        5000,
    );
    let tls = settings.tls_options.as_mut().unwrap();
    tls.root_cert_path = Some(cert_path.to_string_lossy().into_owned());
    tls.server_name = Some("db.example".into());
    let driver = settings.driver_options.as_mut().unwrap();
    driver.channel_binding = Some("require".into());
    driver.ssl_max_protocol_version = Some("TLSv1.2".into());
    driver.alternate_hosts = Some(format!("{standby_addr},{}", next.local_addr().unwrap()));
    let (_cancel, receiver) = watch::channel(false);
    let report = run(&settings, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Authentication
        }
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), next.accept())
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_diagnosis_skips_dns_and_tls_but_attributes_startup_failures() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let mut saved = pg(5439, PgTlsMode::Disable, 2000);
    saved.host = directory.path().to_str().unwrap().to_owned();
    let listener = tokio::net::UnixListener::bind(directory.path().join(".s.PGSQL.5439")).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        startup_packet(&mut stream).await;
        let body = b"SERROR\0C28P01\0Mauth failure\0\0";
        stream.write_u8(b'E').await.unwrap();
        stream.write_u32((body.len() + 4) as u32).await.unwrap();
        stream.write_all(body).await.unwrap();
    });
    let (_cancel, receiver) = watch::channel(false);
    let report = run(&saved, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    assert!(matches!(
        report.stages[1].result,
        NativeStageResult::Skipped {
            reason: NativeSkipReason::NotApplicable
        }
    ));
    assert!(matches!(
        report.stages[2].result,
        NativeStageResult::Passed { .. }
    ));
    assert!(matches!(
        report.stages[3].result,
        NativeStageResult::Skipped {
            reason: NativeSkipReason::TlsDisabled
        }
    ));
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Authentication
        }
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn an_unmatched_target_is_a_database_failure_before_role_setup() {
    use crate::postgres::dedicated::routing_tests::{endpoint, profile};
    let (first, server_one) = endpoint("f").await;
    let (second, server_two) = endpoint("f").await;
    let saved = profile(first, second, "standby");
    let (_cancel, receiver) = watch::channel(false);
    let report = run(&saved, &DriverJoins::default(), receiver)
        .await
        .unwrap();
    assert!(matches!(
        report.outcome,
        NativeDiagnosisOutcome::Failed {
            stage: NativeStageKind::Database
        }
    ));
    assert!(
        matches!(&report.stages[5].result, NativeStageResult::Failed{message, ..} if message == connect_spec::NO_MATCH)
    );
    server_one.await.unwrap();
    server_two.await.unwrap();
}

async fn startup_rejection(stream: &mut (impl tokio::io::AsyncWrite + Unpin), code: &str) {
    let body = format!("SFATAL\0C{code}\0Mprivate authentication detail\0\0");
    stream.write_u8(b'E').await.unwrap();
    stream.write_u32((body.len() + 4) as u32).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

#[tokio::test]
async fn allow_retries_an_initial_access_rule_rejection_with_mandatory_tls_on_that_peer() {
    for accepts_tls in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let next = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut settings = pg(port, PgTlsMode::Allow, 2000);
        settings.driver_options.as_mut().unwrap().alternate_hosts =
            Some(next.local_addr().unwrap().to_string());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            startup_packet(&mut stream).await;
            startup_rejection(&mut stream, "28000").await;
            closed(stream).await;
            let (mut retry, _) = listener.accept().await.unwrap();
            let mut request = [0; 8];
            retry.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
            if accepts_tls {
                retry.write_all(b"S").await.unwrap();
                let mut tls = test_tls_acceptor().accept(retry).await.unwrap();
                startup_packet(&mut tls).await;
                startup_rejection(&mut tls, "28000").await;
            } else {
                retry.write_all(b"N").await.unwrap();
                assert_eq!(
                    retry.read_u8().await.unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            listener
        });
        let (_cancel, receiver) = watch::channel(false);
        let report = run(&settings, &DriverJoins::default(), receiver)
            .await
            .unwrap();
        if accepts_tls {
            assert!(
                matches!(
                    report.stages[3].result,
                    NativeStageResult::Passed {
                        detail: Some(NativeStageDetail::Tls {
                            encrypted: true,
                            certificate_verified: false,
                            hostname_verified: false,
                            ..
                        }),
                        ..
                    }
                ),
                "{report:?}"
            );
            assert!(matches!(
                report.stages[4].result,
                NativeStageResult::Failed {
                    kind: NativeFailureKind::AuthenticationFailed,
                    ..
                }
            ));
        } else {
            assert!(
                matches!(
                    report.stages[3].result,
                    NativeStageResult::Failed {
                        kind: NativeFailureKind::ServerRefusedTls,
                        ..
                    }
                ),
                "{report:?}"
            );
        }
        assert!(!report
            .warnings
            .contains(&NativeDiagnosisWarning::NotEncrypted));
        let listener = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        for endpoint in [listener, next] {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), endpoint.accept())
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn allow_does_not_replay_passwords_ambiguous_disconnects_or_late_errors() {
    for (authenticated, code) in [(false, Some("28P01")), (true, Some("28000")), (false, None)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            startup_packet(&mut stream).await;
            if authenticated {
                stream
                    .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0])
                    .await
                    .unwrap();
            }
            if let Some(code) = code {
                startup_rejection(&mut stream, code).await;
            }
            drop(stream);
            listener
        });
        let (_cancel, receiver) = watch::channel(false);
        let report = run(
            &pg(port, PgTlsMode::Allow, 2000),
            &DriverJoins::default(),
            receiver,
        )
        .await
        .unwrap();
        let listener = server.await.unwrap();
        assert!(
            matches!(
                report.outcome,
                NativeDiagnosisOutcome::Failed {
                    stage: NativeStageKind::Authentication
                }
            ),
            "{report:?}"
        );
        assert!(matches!(
            report.stages[3].result,
            NativeStageResult::Passed {
                detail: Some(NativeStageDetail::Tls {
                    encrypted: false,
                    ..
                }),
                ..
            }
        ));
        assert!(report
            .warnings
            .contains(&NativeDiagnosisWarning::NotEncrypted));
        assert!(!serde_json::to_string(&report)
            .unwrap()
            .contains("private authentication detail"));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn gss_diagnosis_refusal_closes_without_a_ticket_or_startup_message() {
    // Supply an already connected test stream so neither DNS nor a real
    // credential cache is needed. The peer never requests a GSS exchange.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut profile = pg(address.port(), PgTlsMode::Disable, 2000);
    profile.host = "db.example.test".into();
    profile.password.clear();
    profile.environment = Environment::Production;
    let options = profile.driver_options.as_mut().unwrap();
    options.kerberos_service = Some("postgres".into());
    options.gss_encryption = true;
    let spec = ResolvedPostgresConnectSpec::from_postgres(&profile);
    for answer in [b"N".as_slice(), b"Euntrusted server text"] {
        let socket = connect_spec::Socket::Tcp(TcpStream::connect(address).await.unwrap());
        let (mut server, _) = listener.accept().await.unwrap();
        let peer = async {
            let mut request = [0; 8];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 48]);
            server.write_all(answer).await.unwrap();
            let mut sent = Vec::new();
            let _ = server.read_to_end(&mut sent).await;
            assert!(sent.is_empty());
        };
        let client = async {
            let drivers = DriverJoins::default();
            let (_tx, cancellation) = watch::channel(false);
            let mut probe = Probe {
                deadline: tokio::time::Instant::now() + Duration::from_secs(2),
                cancellation,
                drivers: &drivers,
            };
            let mut report = Report::new(DatabaseEngine::PostgreSQL);
            postgres_transport_warnings(&mut report, &profile, &spec);
            assert!(report.warnings.is_empty());
            for stage in &STAGE_ORDER[..3] {
                report.skip(*stage, SkipReason::NotApplicable);
            }
            assert!(diagnose_startup(socket, &spec, &mut probe, &mut report)
                .await
                .unwrap()
                .is_none());
            let StageResult::Failed {
                kind: FailureKind::HandshakeFailed,
                message,
                ..
            } = &report.stages[3].result
            else {
                panic!("GSS failure was not reported at transport startup")
            };
            assert_eq!(message, kerberos::transport::FAILURE);
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(peer, client);
        })
        .await
        .unwrap();
    }
}
