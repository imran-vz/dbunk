use super::*;
use std::io::Write;
use tiberius::{numeric::Numeric, time};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::compat::TokioAsyncWriteCompatExt;

pub(super) fn azure_endpoint() -> Endpoint {
    Endpoint {
        host: "sales.database.windows.net".into(),
        port: 1433,
        user: String::new(),
        password: String::new(),
        database: String::new(),
        tls: true,
        tls_min_version: None,
        tls_max_version: None,
        verify: true,
        ca_path: None,
        client_cert: None,
        client_key: None,
        server_name: None,
        read_only: false,
        aad_token: false,
        sql_application_name: None,
        sql_workstation_id: None,
        sql_packet_size: None,
        sql_connect_timeout_ms: None,
        sql_startup: String::new(),
        sql_azure_cli: false,
        sql_managed_identity: false,
        sql_strict: false,
        sql_vault_key: None,
        sql_vault_tenant: None,
        sql_vault_identity: None,
        sql_enclave_hgs: None,
        sql_keystore: None,
        sql_keystore_sha256: None,
        sql_key_alias: None,
        sql_keystore_password: String::new(),
        sql_kerberos: false,
        sql_azure_redirect: true,
        local_dc: None,
        cassandra_peers: None,
        cassandra_seeds_only: false,
        cassandra_bundle: None,
        cassandra_bundle_sha256: None,
        cassandra_rack: None,
        cassandra_page_size: None,
        cassandra_keepalive_secs: None,
        cassandra_settings: Default::default(),
        consistency: None,
        serial_consistency: None,
        compression: None,
    }
}

#[test]
fn values_keep_null_sign_scale_and_offset() {
    use values::render;

    let number = |value, scale| {
        render(ColumnData::Numeric(Some(Numeric::new_with_scale(
            value, scale,
        ))))
        .unwrap()
        .unwrap()
    };
    assert_eq!(number(-12, 4), "-0.0012");
    assert_eq!(number(-1200, 2), "-12.00");
    assert_eq!(
        number(10_i128.pow(37) + 1, 0),
        "10000000000000000000000000000000000001"
    );
    assert_eq!(render(ColumnData::String(None)).unwrap(), None);
    assert_eq!(
        render(ColumnData::String(Some("".into())))
            .unwrap()
            .as_deref(),
        Some("")
    );
    assert_eq!(
        render(ColumnData::Binary(Some(vec![0, 0xff].into())))
            .unwrap()
            .as_deref(),
        Some("0x00ff")
    );
    let utc = time::DateTime2::new(time::Date::new(0), time::Time::new(1234567, 7));
    let local = time::DateTimeOffset::new(utc, 330);
    let value = render(ColumnData::DateTimeOffset(Some(local)))
        .unwrap()
        .unwrap();
    assert_eq!(value, "0001-01-01 05:30:00.123456700 +05:30");
}

#[test]
fn bad_ca_is_rejected_before_connecting() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n")
        .unwrap();
    assert!(ca_snapshot(file.path().to_str().unwrap()).is_err());
}

// Use a memory stream so we exercise Tiberius' actual metadata and row decoder
// without a database, DNS or any network sockets.
async fn respond(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    expected: u8,
    body: &[u8],
) -> Vec<u8> {
    let mut header = [0; 8];
    io.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], expected);
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    let mut request = vec![0; len - 8];
    io.read_exact(&mut request).await.unwrap();
    let [hi, lo] = ((body.len() + 8) as u16).to_be_bytes();
    io.write_all(&[4, 1, hi, lo, 0, 0, 1, 0]).await.unwrap();
    io.write_all(body).await.unwrap();
    io.flush().await.unwrap();
    request
}

async fn two_sets(limits: Limits) -> Rows {
    let (socket, mut server) = tokio::io::duplex(4096);
    let peer = async {
        // VERSION, ENCRYPTION (no TLS), then a final DONE for LOGIN7.
        respond(
            &mut server,
            0x12,
            &[0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 255, 15, 0, 0, 0, 0, 0, 2],
        )
        .await;
        let mut done = [0; 13];
        done[0] = 0xfd;
        respond(&mut server, 0x10, &done).await;
        let int_column = |name| [0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x38, 1, name, 0];
        let mut results = int_column(b'a').to_vec();
        results.extend([0xd1, 42, 0, 0, 0]);
        done[1] = 1; // more results
        results.extend(done);
        results.extend(int_column(b'b'));
        results.extend([0xd1, 7, 0, 0, 0]);
        done[1] = 0;
        results.extend(done);
        respond(&mut server, 0x01, &results).await;
    };
    let client = async {
        let mut config = Config::new();
        config.encryption(EncryptionLevel::NotSupported);
        let mut client = tiberius::Client::connect(config, socket.compat_write())
            .await
            .unwrap();
        let stream = client
            .simple_query("SELECT 42 AS a; SELECT 7 AS b")
            .await
            .unwrap();
        let (rows, complete) = collect(stream, limits).await.unwrap();
        assert!(complete);
        rows
    };
    let ((), rows) = tokio::join!(peer, client);
    rows
}

#[tokio::test]
async fn batch_limits_apply_across_result_sets() {
    let mut limits = Limits {
        max_rows: 2,
        max_bytes: 4096,
    };
    let all = two_sets(limits).await;
    assert!(!all.truncated);
    assert_eq!(all.columns, [("a".into(), "int".into())]);
    assert_eq!(all.rows[0][0].as_deref(), Some("42"));
    assert_eq!(all.additional[0].columns[0].0, "b");
    assert_eq!(all.additional[0].rows[0][0].as_deref(), Some("7"));

    limits.max_rows = 1;
    let partial = two_sets(limits).await;
    assert!(partial.truncated);
    assert!(partial.additional[0].rows.is_empty());

    limits.max_rows = 2;
    limits.max_bytes = all.bytes;
    let partial = two_sets(limits).await;
    assert!(partial.truncated);
    assert_eq!(partial.rows, all.rows);
    assert!(partial.additional.is_empty());
}

#[tokio::test]
async fn table_export_streams_past_batch_boundaries_and_keeps_empty_headers() {
    use crate::backend::table_stream;
    for count in [0_i32, 257] {
        let (socket, mut server) = tokio::io::duplex(4096);
        let peer = async {
            respond(
                &mut server,
                0x12,
                &[0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 255, 15, 0, 0, 0, 0, 0, 2],
            )
            .await;
            let mut done = [0; 13];
            done[0] = 0xfd;
            respond(&mut server, 0x10, &done).await;
            let mut body = vec![0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x38, 1, b'n', 0];
            for i in 0..count {
                body.push(0xd1);
                body.extend_from_slice(&i.to_le_bytes());
            }
            body.extend_from_slice(&done);
            respond(&mut server, 0x01, &body).await;
        };
        let (sink, mut input) = table_stream::channel(Default::default());
        let client = async {
            let mut config = Config::new();
            config.encryption(EncryptionLevel::NotSupported);
            let mut client = tiberius::Client::connect(config, socket.compat_write())
                .await
                .unwrap();
            let stream = client
                .simple_query("SELECT n FROM [dbo].[sample]")
                .await
                .unwrap();
            export_stream(stream, sink).await.unwrap();
        };
        let drain = async {
            let mut n = 0;
            let mut batches = 0;
            while let Some(batch) = input.recv().await {
                batches += 1;
                assert_eq!(batch.columns, ["n"]);
                for row in batch.rows {
                    assert_eq!(row, [Some(n.to_string())]);
                    n += 1;
                }
            }
            assert_eq!(n, count);
            assert!(batches >= if count == 0 { 1 } else { 2 });
        };
        tokio::join!(peer, client, drain);
    }
}

fn strict_profile() -> Endpoint {
    Endpoint {
        sql_strict: true,
        sql_azure_redirect: false,
        user: "alice".into(),
        password: "fixture-password".into(),
        host: "127.0.0.1".into(),
        server_name: Some("db.example".into()),
        ..azure_endpoint()
    }
}

#[test]
fn strict_needs_tls_verification_and_a_valid_identity_before_any_io() {
    let mut profile = strict_profile();
    validate(&profile).unwrap();
    profile.verify = false;
    assert!(validate(&profile).is_err());
    profile.verify = true;
    profile.tls = false;
    assert!(validate(&profile).is_err());
    profile.tls = true;
    profile.server_name = Some("*.example".into());
    assert!(validate(&profile).is_err());
}

fn strict_acceptor(
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> tokio_rustls::TlsAcceptor {
    use crate::postgres::tls::testdata;
    use rustls_pki_types::PrivateKeyDer;
    let leaf = CertificateDer::from_pem_file(testdata("db-example.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(testdata("client-key.pem")).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_protocol_versions(versions)
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf], key)
    .unwrap();
    config.alpn_protocols.push(b"tds/8.0".to_vec());
    tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config))
}

#[tokio::test]
async fn verified_tls_precedes_prelogin_and_covers_login_and_data_without_renegotiation() {
    use crate::postgres::tls::testdata;
    let mut bundle = tempfile::NamedTempFile::new().unwrap();
    for name in ["ca.pem", "db-example.pem"] {
        bundle
            .write_all(&std::fs::read(testdata(name)).unwrap())
            .unwrap();
        bundle.write_all(b"\n").unwrap();
    }
    let path = bundle.path().to_str().unwrap();
    assert_eq!(ca_snapshot(path).unwrap().len(), 2);
    let mut profile = strict_profile();
    profile.ca_path = Some(path.into());
    profile.sql_workstation_id = Some("client-雪".into());
    profile.sql_packet_size = Some(8192);
    profile.tls_max_version = Some(crate::TlsVersion::V12);
    let tls12 = config(&profile, &profile.host).await.unwrap();
    profile.tls_max_version = None;
    profile.tls_min_version = Some(crate::TlsVersion::V13);
    let tls13 = config(&profile, &profile.host).await.unwrap();
    // A later replacement cannot affect login or a permitted redirect.
    drop(bundle);

    for (snapshot, expected, strict_ack) in [
        (&tls12, rustls::ProtocolVersion::TLSv1_2, true),
        (&tls13, rustls::ProtocolVersion::TLSv1_3, true),
        (&tls13, rustls::ProtocolVersion::TLSv1_3, false),
    ] {
        let (socket, server) = tokio::io::duplex(65536);
        let peer = async move {
            let mut tls = strict_acceptor(rustls::DEFAULT_VERSIONS)
                .accept(server)
                .await
                .unwrap();
            assert_eq!(tls.get_ref().1.protocol_version(), Some(expected));
            assert_eq!(tls.get_ref().1.server_name(), Some("db.example"));
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"tds/8.0".as_slice()));
            // The old encryption field must have no effect inside TLS.
            let prelogin = respond(
                &mut tls,
                0x12,
                &[0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 255, 16, 0, 0, 0, 0, 0, 2],
            )
            .await;
            assert_eq!(prelogin[0], 0);
            let mut ack = vec![0xad, 10, 0, 1];
            let version: u32 = if strict_ack { 0x08000000 } else { 0x74000004 };
            ack.extend(version.to_be_bytes());
            ack.extend([0, 16, 0, 0, 1]);
            // ENVCHANGE carries the negotiated size first, then the old
            // size. Neither is the value requested in LOGIN7.
            ack.extend([0xe3, 19, 0, 4]);
            for bytes in ["8170", "4096"] {
                ack.push(4);
                ack.extend(bytes.encode_utf16().flat_map(u16::to_le_bytes));
            }
            let mut done = [0; 13];
            done[0] = 0xfd;
            ack.extend(done);
            let login = respond(&mut tls, 0x10, &ack).await;
            assert_eq!(login[4..8], 0x08000000u32.to_le_bytes());
            assert_eq!(login[8..12], 8192u32.to_le_bytes());
            let host_offset = u16::from_le_bytes([login[36], login[37]]) as usize;
            let host_units = u16::from_le_bytes([login[38], login[39]]) as usize;
            let expected: Vec<_> = "client-雪"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            assert_eq!(&login[host_offset..host_offset + host_units * 2], expected);
            if strict_ack {
                let mut header = [0; 8];
                tls.read_exact(&mut header).await.unwrap();
                assert_eq!(&header[..2], &[0x01, 0]); // SQL batch, more follows.
                assert_eq!(u16::from_be_bytes([header[2], header[3]]), 8170);
                let mut payload = vec![0; 8170 - 8];
                tls.read_exact(&mut payload).await.unwrap();
                let mut reply = vec![
                    0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x38, 1, b'n', 0, 0xd1, 42, 0, 0, 0,
                ];
                reply.extend(done);
                respond(&mut tls, 0x01, &reply).await;
            }
        };
        let client = async {
            let result = tiberius::Client::connect(snapshot.clone(), socket.compat_write()).await;
            if !strict_ack {
                assert!(result.is_err());
                return;
            }
            let mut client = result.unwrap();
            let sql = format!("SELECT 42 AS n --{}", "x".repeat(4500));
            let result = client.simple_query(sql).await.unwrap();
            let row = result.into_row().await.unwrap().unwrap();
            assert_eq!(row.get::<i32, _>(0), Some(42));
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(peer, client)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn incompatible_tls_version_stops_before_tds_prelogin() {
    use crate::TlsVersion::{V12, V13};
    for (min, max, server_only) in [
        (Some(V13), None, &rustls::version::TLS12),
        (None, Some(V12), &rustls::version::TLS13),
    ] {
        let mut profile = strict_profile();
        profile.tls_min_version = min;
        profile.tls_max_version = max;
        profile.ca_path = Some(
            crate::postgres::tls::testdata("db-example.pem")
                .to_string_lossy()
                .into_owned(),
        );
        reject_before_prelogin(&profile, strict_acceptor(&[server_only])).await;
    }
}

#[tokio::test]
async fn strict_checks_both_server_name_and_trust_before_prelogin() {
    use crate::postgres::tls::testdata;
    for (name, root) in [
        ("wrong.example", "db-example.pem"),
        ("db.example", "ca.pem"),
    ] {
        let mut profile = strict_profile();
        profile.server_name = Some(name.into());
        profile.ca_path = Some(testdata(root).to_string_lossy().into_owned());
        reject_before_prelogin(&profile, strict_acceptor(rustls::DEFAULT_VERSIONS)).await;
    }
}

async fn reject_before_prelogin(profile: &Endpoint, acceptor: tokio_rustls::TlsAcceptor) {
    let config = config(profile, &profile.host).await.unwrap();
    let (socket, server) = tokio::io::duplex(65536);
    let (connected, accepted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            tiberius::Client::connect(config, socket.compat_write()),
            acceptor.accept(server)
        )
    })
    .await
    .unwrap();
    assert!(matches!(connected, Err(Error::Tls(_))));
    assert!(accepted.is_err());
}
