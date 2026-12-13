use super::*;
use sha2::{Digest, Sha256};

fn string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as i32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn header() -> Vec<u8> {
    let mut bytes = b"H\0\0\0\x01".to_vec();
    string(&mut bytes, "city");
    string(&mut bytes, "nvarchar");
    bytes
}

fn limits() -> Limits {
    Limits {
        max_rows: 3,
        max_bytes: 4096,
    }
}

#[test]
fn snapshot_is_private_pinned_and_removed_on_drop() {
    let original = tempfile::tempdir().unwrap();
    let source = original.path().join("profile.PFX");
    let path = source.to_str().unwrap();
    let bytes = b"sample encrypted keystore";
    std::fs::write(path, bytes).unwrap();
    let pin = format!("{:x}", Sha256::digest(bytes));
    let workspace = process::Workspace::snapshot(Some((path, &pin)), None).unwrap();
    let directory = workspace.directory.path().to_owned();
    assert_eq!(workspace.keystore, "keys.p12");
    let snapshot = directory.join(workspace.keystore);
    std::fs::write(path, b"changed").unwrap();
    assert_eq!(std::fs::read(&snapshot).unwrap().as_slice(), bytes);
    assert!(process::Workspace::snapshot(Some((path, &pin)), None).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [&directory, &snapshot] {
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }
    drop(workspace);
    assert!(!directory.exists());
}

#[test]
fn launcher_uses_bundled_code_and_an_owned_child() {
    let command = process::runtime(&super::super::tests::azure_endpoint());
    assert!(command.get_kill_on_drop());
    let java = command.as_std();
    assert_eq!(java.get_program(), "/usr/bin/java");
    assert_eq!(java.get_envs().count(), 0);
    let args: Vec<_> = java.get_args().map(|arg| arg.to_str().unwrap()).collect();
    assert!(!args.iter().any(|arg| arg.contains("jgss")));
    assert!(args.ends_with(&[
        "-cp",
        "mssql-jdbc.jar",
        "--source",
        "17",
        "AlwaysEncrypted.java"
    ]));
}

#[test]
fn jdbc_restricts_the_jsse_client_offer_in_the_private_jvm() {
    use crate::TlsVersion::{V12, V13};
    let mut endpoint = super::super::tests::azure_endpoint();
    for (min, max, offer) in [
        (None, None, None),
        (Some(V13), None, Some("TLSv1.3")),
        (Some(V12), Some(V12), Some("TLSv1.2")),
        (None, Some(V12), Some("TLSv1.2")),
        (Some(V12), Some(V13), Some("TLSv1.3,TLSv1.2")),
    ] {
        endpoint.tls_min_version = min;
        endpoint.tls_max_version = max;
        let command = process::runtime(&endpoint);
        let configured = command
            .as_std()
            .get_args()
            .find_map(|arg| arg.to_str()?.strip_prefix("-Djdk.tls.client.protocols="));
        assert_eq!(configured, offer);
    }
}

#[test]
fn encrypted_kerberos_binds_the_verified_tcp_identity_before_requesting_a_ticket() {
    use super::super::{tests::azure_endpoint, validate};
    let mut profile = azure_endpoint();
    profile.sql_azure_redirect = false;
    profile.sql_kerberos = true;
    profile.sql_keystore = Some("/tmp/dbunk-test.jks".into());
    profile.sql_keystore_sha256 = Some("ab".repeat(32));
    profile.sql_key_alias = Some("test".into());
    profile.host = "127.0.0.1".into();
    profile.port = 1444;
    assert!(validate(&profile).is_err());
    profile.server_name = Some("service.example.test".into());
    assert_eq!(validate(&profile).is_ok(), cfg!(target_os = "macos"));
    profile.sql_strict = true;
    assert_eq!(validate(&profile).is_ok(), cfg!(target_os = "macos"));
    profile.password = "other".into();
    assert!(validate(&profile).is_err());
    profile.password.clear();
    profile.aad_token = true;
    assert!(validate(&profile).is_err());
    profile.aad_token = false;
    profile.verify = false;
    profile.sql_strict = false;
    assert!(validate(&profile).is_err());
    profile.verify = true;
    profile.host = r"service.example.test\instance".into();
    profile.port = 1433;
    assert_eq!(validate(&profile).is_ok(), cfg!(target_os = "macos"));
    profile.port = 1444;
    assert!(validate(&profile).is_err());
}

#[tokio::test]
async fn ticket_login_sends_no_database_secret_and_rejects_ambiguous_principals() {
    let mut endpoint = super::super::tests::azure_endpoint();
    endpoint.sql_kerberos = true;
    let command = process::runtime(&endpoint);
    let java = command.as_std();
    assert_eq!(java.get_envs().count(), 0);
    assert!(java
        .get_args()
        .any(|arg| arg == "-Dsun.security.jgss.lib=/System/Library/Frameworks/GSS.framework/GSS"));
    let mut fields = [""; 18];
    fields[0] = "127.0.0.1";
    fields[1] = "1444";
    fields[5] = "service.example.test";
    fields[14] = "gss";
    let mut sent = Vec::new();
    wire::login(&mut sent, &mut &b"K"[..], fields)
        .await
        .unwrap();
    let mut expected = Vec::new();
    for field in fields {
        string(&mut expected, field);
    }
    assert_eq!(sent, expected);
    for (index, value) in [
        (3, "user"),
        (4, "password"),
        (1, "0"),
        (5, ""),
        (5, "bad@realm.example"),
        (5, "alias.example:1444"),
        (15, "machine\nother"),
        (16, "511"),
        (16, "16384"),
        (17, "0"),
        (17, "121"),
    ] {
        let mut invalid = fields;
        invalid[index] = value;
        sent.clear();
        assert!(wire::login(&mut sent, &mut &b"K"[..], invalid)
            .await
            .is_err());
        assert!(sent.is_empty());
    }
    let mut denied = vec![b'E'];
    string(&mut denied, "KERBEROS");
    let message = wire::login(&mut sent, &mut denied.as_slice(), fields)
        .await
        .unwrap_err();
    assert!(message.contains("Kerberos"));
}

#[tokio::test]
async fn commands_preserve_null_empty_and_multibyte_values_without_sql_interpolation() {
    let params = [None, Some(""), Some("雪;\na")].map(|value| EncryptedParameter {
        sql_type: "nvarchar".into(),
        value: value.map(str::to_owned),
    });
    let mut output = Vec::new();
    wire::request(&mut output, "SELECT ?, ?, ?", &params)
        .await
        .unwrap();
    let mut expected = Vec::new();
    string(&mut expected, "SELECT ?, ?, ?");
    expected.extend_from_slice(&3i32.to_be_bytes());
    string(&mut expected, "nvarchar");
    expected.extend_from_slice(&(-1i32).to_be_bytes());
    string(&mut expected, "nvarchar");
    string(&mut expected, "");
    string(&mut expected, "nvarchar");
    string(&mut expected, "雪;\na");
    assert_eq!(output, expected);
    let mut oversized = params;
    oversized[2].value = Some("x".repeat(1024 * 1024 + 1));
    output.clear();
    assert!(wire::request(&mut output, "SELECT ?, ?, ?", &oversized)
        .await
        .is_err());
    assert!(output.is_empty());
}

#[tokio::test]
async fn row_and_memory_allowances_are_shared_across_results() {
    let mut bytes = header();
    bytes.push(b'R');
    string(&mut bytes, "京都");
    bytes.extend(header());
    bytes.push(b'R');
    string(&mut bytes, "");
    bytes.extend_from_slice(b"R\xff\xff\xff\xffD");
    let rows = wire::collect(&mut bytes.as_slice(), limits(), None)
        .await
        .unwrap();
    assert_eq!(rows.rows[0][0].as_deref(), Some("京都"));
    assert_eq!(
        rows.additional[0].rows,
        [vec![Some(String::new())], vec![None]]
    );
    assert!(!rows.truncated);
    for limits in [
        Limits {
            max_rows: 2,
            ..limits()
        },
        Limits {
            max_bytes: rows.bytes + rows.additional[0].bytes - 1,
            ..limits()
        },
    ] {
        let rows = wire::collect(&mut bytes.as_slice(), limits, None)
            .await
            .unwrap();
        assert!(rows.truncated && rows.additional[0].truncated);
        assert_eq!(rows.additional[0].rows.len(), 1);
    }
}

#[tokio::test]
async fn malformed_or_interrupted_results_never_look_complete_or_expose_helper_text() {
    for bytes in [
        b"RD".to_vec(),
        b"H\xff\xff\xff\xff".to_vec(),
        b"H\0\0\0\x01\xff\xff\xff\xff".to_vec(),
        [header(), b"R\xff\xff\xff\xfe".to_vec()].concat(),
        [header(), b"R\x7f\xff\xff\xff".to_vec()].concat(),
        [header(), b"R\0\0\0\x01\xffD".to_vec()].concat(),
        [header(), b"R\0\0\0\x01v".to_vec()].concat(),
        [header(), b"R\0\0\0\x01vE\0\0\0\x06secret".to_vec()].concat(),
    ] {
        let error = wire::collect(&mut bytes.as_slice(), limits(), None)
            .await
            .unwrap_err();
        assert!(!error.contains("secret"));
    }
}

#[tokio::test]
async fn export_streams_beyond_the_grid_and_requires_the_final_done() {
    let mut bytes = header();
    for i in 0..350 {
        bytes.push(b'R');
        string(&mut bytes, &i.to_string());
    }
    for complete in [false, true] {
        if complete {
            bytes.push(b'D');
        }
        let (sink, mut input) = crate::backend::table_stream::channel(Default::default());
        let consume = async {
            let mut count = 0;
            while let Some(batch) = input.recv().await {
                assert_eq!(batch.columns, ["city"]);
                for row in batch.rows {
                    assert_eq!(row, [Some(count.to_string())]);
                    count += 1;
                }
            }
            count
        };
        let mut source = bytes.as_slice();
        let (result, count) = tokio::join!(wire::export(&mut source, sink, None), consume);
        assert_eq!(result.is_ok(), complete);
        if complete {
            assert_eq!(count, 350);
        } else {
            assert!(count > 0 && count < 350);
        }
    }
}

#[tokio::test]
async fn login_requires_acknowledgement_and_only_accepts_known_safe_error_codes() {
    let fields = [
        "db.test",
        "1433",
        "demo",
        "me",
        "sql password",
        "",
        "",
        "keys.jks",
        "store password",
        "alias",
        "1",
        "dbunk",
        "ReadWrite",
        "",
        "sql",
        "client-雪",
        "8192",
        "12",
    ];
    let mut sent = Vec::new();
    wire::login(&mut sent, &mut &b"K"[..], fields)
        .await
        .unwrap();
    let mut expected = Vec::new();
    for field in fields {
        string(&mut expected, field);
    }
    assert_eq!(sent, expected);
    for code in ["KEYSTORE", "sql password", "store password"] {
        let mut bytes = vec![b'E'];
        string(&mut bytes, code);
        let message = wire::login(&mut Vec::new(), &mut bytes.as_slice(), fields)
            .await
            .unwrap_err();
        assert_eq!(message.contains("trusted alias"), code == "KEYSTORE");
        assert!(!message.contains("sql password") && !message.contains("store password"));
    }
}

#[tokio::test]
async fn token_login_is_explicit_and_malformed_combinations_write_nothing() {
    let mut fields = [""; 18];
    fields[0] = "sales.database.windows.net";
    fields[1] = "1433";
    fields[4] = "example.fake.access-token";
    fields[14] = "token";
    let mut sent = Vec::new();
    wire::login(&mut sent, &mut &b"K"[..], fields)
        .await
        .unwrap();
    let mut expected = Vec::new();
    for field in fields {
        string(&mut expected, field);
    }
    assert_eq!(sent, expected);
    let oversized = "t".repeat(65_537);
    for (index, value) in [
        (3, "client-id"),
        (4, ""),
        (4, "secret\nother"),
        (4, oversized.as_str()),
        (14, "sql"),
        (14, "other"),
    ] {
        let mut invalid = fields;
        invalid[index] = value;
        sent.clear();
        let error = wire::login(&mut sent, &mut &b"K"[..], invalid)
            .await
            .unwrap_err();
        assert!(sent.is_empty());
        assert!(!error.contains("secret") && !error.contains("access-token"));
    }
}

#[tokio::test]
async fn encrypted_token_authentication_keeps_endpoint_and_key_trust_checks() {
    use super::super::{access_token, tests::azure_endpoint, validate};
    let mut endpoint = azure_endpoint();
    endpoint.sql_azure_redirect = false;
    endpoint.sql_keystore = Some("/tmp/sample.jks".into());
    endpoint.sql_keystore_sha256 = Some("ab".repeat(32));
    endpoint.sql_key_alias = Some("sample".into());
    endpoint.sql_keystore_password = "test-only".into();
    endpoint.aad_token = true;
    // Validation accepts a saved profile before hydration. Login must not
    // substitute the key password when the database credential is absent.
    validate(&endpoint).unwrap();
    assert!(access_token(&endpoint).await.is_err());
    endpoint.password = "t".repeat(2048);
    validate(&endpoint).unwrap();
    assert_eq!(
        access_token(&endpoint).await.unwrap().unwrap().as_str(),
        endpoint.password.as_str()
    );
    endpoint.user = "reader".into();
    assert!(validate(&endpoint).is_err());
    endpoint.user.clear();
    endpoint.sql_azure_redirect = true;
    assert!(validate(&endpoint).is_err());
    endpoint.sql_azure_redirect = false;
    endpoint.verify = false;
    assert!(validate(&endpoint).is_err());
    endpoint.verify = true;
    endpoint.sql_keystore_sha256 = None;
    assert!(validate(&endpoint).is_err());
}

#[test]
fn encrypted_cloud_login_uses_only_a_verified_direct_public_azure_endpoint() {
    use super::super::{tests::azure_endpoint, validate};
    for managed in [false, true] {
        let mut endpoint = azure_endpoint();
        endpoint.sql_azure_redirect = false;
        endpoint.sql_azure_cli = !managed;
        endpoint.sql_managed_identity = managed;
        if managed {
            endpoint.user = uuid::Uuid::new_v4().to_string();
        }
        endpoint.sql_vault_key = Some(
            "https://db-test.vault.azure.net/keys/Orders/abcde12345abcde12345abcde12345ff".into(),
        );
        endpoint.sql_vault_tenant = Some(uuid::Uuid::new_v4().to_string());
        validate(&endpoint).unwrap();
        endpoint.aad_token = true;
        assert!(validate(&endpoint).is_err());
        endpoint.aad_token = false;
        endpoint.sql_azure_redirect = true;
        assert!(validate(&endpoint).is_err());
        endpoint.sql_azure_redirect = false;
        endpoint.ca_path = Some("custom.pem".into());
        assert!(validate(&endpoint).is_err());
        endpoint.ca_path = None;
        endpoint.host = "sales.database.windows.net.invalid".into();
        assert!(validate(&endpoint).is_err());
    }
}

#[tokio::test]
async fn local_keystores_cannot_start_a_vault_exchange() {
    let mut unsolicited = &b"VU\0\0\0\x01xD"[..];
    assert!(wire::collect(&mut unsolicited, limits(), None)
        .await
        .is_err());
    let mut fields = [""; 18];
    fields[3] = "reader";
    fields[7] = "AZURE_KEY_VAULT";
    fields[14] = "sql";
    let mut fake = &b"VU\0\0\0\x01xK"[..];
    assert!(wire::login(&mut Vec::new(), &mut fake, fields)
        .await
        .is_err());
    let workspace = process::Workspace::snapshot(None, None).unwrap();
    assert_eq!(workspace.keystore, "AZURE_KEY_VAULT");
    for name in ["keys.p12", "keys.jks"] {
        assert!(!workspace.directory.path().join(name).exists());
    }
}

#[tokio::test]
async fn named_instance_pins_the_responder_and_preserves_the_tls_service_name() {
    use super::super::{browser, tests::azure_endpoint, validated_target};
    let mut profile = azure_endpoint();
    profile.sql_azure_redirect = false;
    profile.host = r"127.0.0.1\sales".into();
    profile.user = "user".into();
    profile.server_name = Some("service.example.test".into());
    profile.sql_keystore = Some("/tmp/dbunk-test.jks".into());
    profile.sql_keystore_sha256 = Some("ab".repeat(32));
    profile.sql_key_alias = Some("test".into());
    let (host, instance) = validated_target(&profile).unwrap();
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let answer = async {
        let mut request = [0; 64];
        let (n, peer) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            socket.recv_from(&mut request),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&request[..n], b"\x04sales\0");
        let data = b"ServerName;ignored.example.test;InstanceName;SALES;tcp;49212;;";
        let mut reply = vec![5, data.len() as u8, 0];
        reply.extend(data);
        socket.send_to(&reply, peer).await.unwrap();
    };
    let (addr, _) = tokio::join!(browser::resolve_at(host, instance.unwrap(), port), answer);
    let addr = addr.unwrap();
    assert_eq!(
        jdbc_target(host, &profile, Some(addr)),
        ("127.0.0.1".into(), 49212, "service.example.test".into())
    );
    profile.server_name = None;
    assert_eq!(
        jdbc_target("service.example.test", &profile, Some(addr)).2,
        "service.example.test"
    );
    profile.verify = false;
    assert!(validated_target(&profile).is_err());
}

#[test]
fn local_keystore_over_ssh_verifies_the_service_and_dials_only_the_forward() {
    use crate::backend::remote::validate;
    let mut profile = crate::RemoteStoredConnection {
        id: "test".into(),
        name: "SQL Server".into(),
        database: "sales".into(),
        host: "db.example.test".into(),
        port: 1433,
        user: "reader".into(),
        password: String::new(),
        sql_keystore_password: String::new(),
        role: String::new(),
        environment: Default::default(),
        safe_mode: Default::default(),
        read_only: true,
        last_activity_at: None,
        organization: Default::default(),
        use_tls: true,
        verify_tls_cert: true,
        ssh_tunnel: crate::SshTunnelConfig {
            enabled: true,
            ..Default::default()
        },
        options: crate::AdapterOptions {
            sql_keystore: Some("/tmp/dbunk-test.jks".into()),
            sql_keystore_sha256: Some("ab".repeat(32)),
            sql_key_alias: Some("test".into()),
            ..Default::default()
        },
    };
    for name in [None, Some("cert.example.test")] {
        profile.options.server_name = name.map(String::from);
        let mut connection = crate::StoredConnection::SqlServer(profile.clone());
        validate(&connection).unwrap();
        connection
            .set_network_endpoint("127.0.0.1".into(), 49761)
            .unwrap();
        let endpoint = Endpoint::from_connection(&connection).unwrap();
        let (host, instance) = super::super::validated_target(&endpoint).unwrap();
        assert!(instance.is_none());
        assert_eq!(
            jdbc_target(host, &endpoint, None),
            (
                "127.0.0.1".into(),
                49761,
                name.unwrap_or("db.example.test").into()
            )
        );
    }
    profile.host = r"db.example.test\instance".into();
    assert!(validate(&crate::StoredConnection::SqlServer(profile.clone())).is_err());
    profile.host = "db.example.test".into();
    profile.verify_tls_cert = false;
    assert!(validate(&crate::StoredConnection::SqlServer(profile)).is_err());
}
