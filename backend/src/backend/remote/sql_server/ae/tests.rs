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
    let command = process::runtime();
    assert!(command.get_kill_on_drop());
    let java = command.as_std();
    assert_eq!(java.get_program(), "/usr/bin/java");
    assert_eq!(java.get_envs().count(), 0);
    let args: Vec<_> = java.get_args().map(|arg| arg.to_str().unwrap()).collect();
    assert!(args.ends_with(&[
        "-cp",
        "mssql-jdbc.jar",
        "--source",
        "17",
        "AlwaysEncrypted.java"
    ]));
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
async fn local_keystores_cannot_start_a_vault_exchange() {
    let mut unsolicited = &b"VU\0\0\0\x01xD"[..];
    assert!(wire::collect(&mut unsolicited, limits(), None)
        .await
        .is_err());
    let mut fields = [""; 14];
    fields[7] = "AZURE_KEY_VAULT";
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
