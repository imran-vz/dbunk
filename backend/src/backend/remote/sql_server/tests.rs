use super::*;
use tiberius::{numeric::Numeric, time};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_util::compat::TokioAsyncWriteCompatExt;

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
async fn respond(io: &mut DuplexStream, expected: u8, body: &[u8]) {
    let mut header = [0; 8];
    io.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], expected);
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    io.read_exact(&mut vec![0; len - 8]).await.unwrap();
    let [hi, lo] = ((body.len() + 8) as u16).to_be_bytes();
    io.write_all(&[4, 1, hi, lo, 0, 0, 1, 0]).await.unwrap();
    io.write_all(body).await.unwrap();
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
