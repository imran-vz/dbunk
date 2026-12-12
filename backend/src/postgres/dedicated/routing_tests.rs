//! Synthetic protocol endpoints. No PostgreSQL installation is required.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    buf.extend_from_slice(body);
}

/// Only accepts a startup and one target probe. No role/search path, user
/// query, or second authentication may be sent to this endpoint.
pub(crate) async fn endpoint(response: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let len = stream.read_u32().await.unwrap() as usize;
        assert!((8..8192).contains(&len));
        stream.read_exact(&mut vec![0; len - 4]).await.unwrap();
        let mut buf = Vec::new();
        if response == "auth-error" {
            frame(
                &mut buf,
                b'E',
                b"SERROR\0C28P01\0Mauthentication failed\0\0",
            );
            stream.write_all(&buf).await.unwrap();
            return;
        }
        frame(&mut buf, b'R', &0u32.to_be_bytes());
        frame(&mut buf, b'Z', b"I");
        stream.write_all(&buf).await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), b'Q');
        let length = stream.read_u32().await.unwrap() as usize;
        assert!((4..128).contains(&length));
        let mut query = vec![0; length - 4];
        stream.read_exact(&mut query).await.unwrap();
        let expected: &[u8] = if matches!(response, "on" | "off") {
            b"SHOW transaction_read_only\0"
        } else {
            b"SELECT pg_catalog.pg_is_in_recovery()\0"
        };
        assert_eq!(query, expected);
        buf.clear();
        let mut description = vec![0, 1, b'x', 0];
        // One column, text format. Simple-query results are textual.
        description.extend_from_slice(&[0; 6]);
        description.extend_from_slice(&25u32.to_be_bytes());
        description.extend_from_slice(&[255; 6]);
        description.extend_from_slice(&[0, 0]);
        frame(&mut buf, b'T', &description);
        let mut row = vec![0, 1];
        row.extend_from_slice(&(response.len() as u32).to_be_bytes());
        row.extend_from_slice(response.as_bytes());
        frame(&mut buf, b'D', &row);
        frame(&mut buf, b'C', b"SELECT 1\0");
        frame(&mut buf, b'Z', b"I");
        stream.write_all(&buf).await.unwrap();
        // A discarded peer can be closed abruptly or receive Terminate.
        if let Ok(tag) = stream.read_u8().await {
            assert_eq!(tag, b'X');
        }
    });
    (port, server)
}

pub(crate) fn profile(port: u16, next: u16, target: &str) -> crate::PgStoredConnection {
    let crate::StoredConnection::PostgreSQL(mut pg) =
        crate::app::test_postgres_connection("route", crate::SafeMode::Protected, false)
    else {
        unreachable!()
    };
    pg.ssl = false;
    pg.port = port;
    pg.driver_options = Some(crate::PgDriverOptions {
        target_session_attrs: Some(target.to_owned()),
        alternate_hosts: Some(format!("127.0.0.1:{next}")),
        default_role: Some("reporting".into()),
        connect_timeout_ms: Some(2000),
        ..Default::default()
    });
    pg
}

#[tokio::test]
async fn select_before_user_settings_and_reuse_the_reserved_primary() {
    for (target, first, second, prefer_first) in [
        ("read-write", "on", "off", false),
        ("read-only", "off", "on", false),
        ("standby", "f", "t", false),
        ("primary", "t", "f", false),
        ("prefer-standby", "f", "t", false),
        ("prefer-standby", "f", "f", true),
    ] {
        let (one, server_one) = endpoint(first).await;
        let (two, server_two) = endpoint(second).await;
        let pg = profile(one, two, target);
        let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        let (session, selected) = open(&spec, NoticeSink::Ignore, None).await.unwrap();
        assert_eq!(selected.port, if prefer_first { one } else { two });
        session.close().await;
        server_one.await.unwrap();
        server_two.await.unwrap();
    }
}

#[tokio::test]
async fn auth_and_protocol_failures_do_not_try_another_host() {
    for response in ["auth-error", "unexpected"] {
        let (first, server) = endpoint(response).await;
        let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        second.set_nonblocking(true).unwrap();
        let pg = profile(first, second.local_addr().unwrap().port(), "standby");
        let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
        assert!(open(&spec, NoticeSink::Ignore, None).await.is_err());
        assert_eq!(
            second.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn prefer_standby_never_masks_authentication_failure_with_a_primary() {
    let (one, server_one) = endpoint("f").await;
    let (two, server_two) = endpoint("auth-error").await;
    let pg = profile(one, two, "prefer-standby");
    let spec = ResolvedPostgresConnectSpec::from_postgres(&pg);
    assert!(
        matches!(open(&spec, NoticeSink::Ignore, None).await, Err(DedicatedError::Database{code:Some(code),..}) if code=="28P01")
    );
    server_one.await.unwrap();
    server_two.await.unwrap();
}
