//! A private Unix listener emulates just the RESP replies needed for a
//! capabilities probe. No Redis server or network interface is involved.
use super::{info, open, tests::base, Connector};
use crate::redis::{capabilities, topology};
use redis::{ConnectionAddr, ProtocolVersion};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

#[test]
fn unix_transport_preserves_raw_paths_acl_database_and_protocol() {
    let mut stored = base();
    stored.host = "/tmp/redis local,?#%雪.sock".into();
    stored.db_number = 14;
    stored.user = "operator#1".into();
    stored.password = "p@ss?%".into();
    stored.options.redis_resp3 = true;
    for port in [0, 6379, 65535] {
        stored.port = port;
        topology::validate_topology(&stored).unwrap();
        let config = info(&stored).unwrap();
        assert_eq!(
            config.addr,
            ConnectionAddr::Unix(stored.host.clone().into())
        );
        assert_eq!(config.redis.db, 14);
        assert_eq!(config.redis.protocol, ProtocolVersion::RESP3);
        assert_eq!(config.redis.username.as_deref(), Some(stored.user.as_str()));
        assert_eq!(
            config.redis.password.as_deref(),
            Some(stored.password.as_str())
        );
    }
}

#[tokio::test]
async fn invalid_routes_and_malformed_paths_are_refused_before_connection() {
    let mut stored = base();
    for host in [
        "/",
        "/tmp/",
        "/../redis.sock",
        "./redis.sock",
        "[//tmp/file]",
        "/tmp/bad\0path",
        "/tmp/a\nb",
        "/tmp//redis.sock",
        &format!("/{}", "雪".repeat(36)),
    ] {
        stored.host = host.to_owned();
        assert!(topology::validate_topology(&stored).is_err());
        assert!(info(&stored).is_err());
    }
    stored.host = "/tmp/redis.sock".into();
    for case in 0..9 {
        let mut invalid = stored.clone();
        match case {
            0 => invalid.use_tls = true,
            1 => invalid.options.ca_path = Some("ca".into()),
            2 => invalid.options.server_name = Some("server".into()),
            3 => invalid.ssh_tunnel.enabled = true,
            4 => invalid.options.tunnel_server_name = Some("tunnel".into()),
            5 => invalid.options.redis_sentinel = Some("service".into()),
            6 => invalid.options.redis_sentinel_user = Some("user".into()),
            7 => invalid.sentinel_password = "secret".into(),
            _ => invalid.options.redis_cluster = true,
        }
        assert!(topology::validate_topology(&invalid).is_err());
        assert!(info(&invalid).is_err());
        assert!(Connector::prepare(&invalid).await.is_err());
        assert!(open(&invalid).await.is_err());
    }
}

async fn command(reader: &mut BufReader<UnixStream>) -> Vec<String> {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let count = line
        .trim_end()
        .strip_prefix('*')
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!((1..=8).contains(&count));
    let mut args = Vec::new();
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let size = line
            .trim_end()
            .strip_prefix('$')
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(size <= 256);
        let mut bytes = vec![0; size + 2];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes[size..], b"\r\n");
        bytes.truncate(size);
        args.push(String::from_utf8(bytes).unwrap());
    }
    args
}

#[tokio::test]
async fn probe_uses_one_local_connection_for_auth_select_and_capabilities() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("redis test.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let mut stored = base();
    stored.host = path.to_str().unwrap().to_owned();
    stored.port = 1; // not a TCP fallback
    stored.user = "alice".into();
    stored.password = "redis-test".into();
    stored.db_number = 4;
    // The legacy manager, pub/sub and SCAN path uses this typed client.
    assert_eq!(
        open(&stored).await.unwrap().get_connection_info().addr,
        ConnectionAddr::Unix(path)
    );
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(stream);
        assert_eq!(command(&mut socket).await, ["AUTH", "alice", "redis-test"]);
        assert_eq!(command(&mut socket).await, ["SELECT", "4"]);
        socket.get_mut().write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        loop {
            let args = command(&mut socket).await;
            let reply: &[u8] = match args[0].as_str() {
                "CLIENT" => b"+OK\r\n",
                "PING" => b"+PONG\r\n",
                "INFO" if args[1] == "server" => b"+redis_version:7.2.1\r\n",
                "INFO" => b"+role:master\r\n",
                "MODULE" | "CONFIG" => b"*0\r\n",
                "DBSIZE" => b":17\r\n",
                _ => panic!("unexpected probe command"),
            };
            socket.get_mut().write_all(reply).await.unwrap();
            if args[0] == "CONFIG" {
                break;
            }
        }
    };
    let ((), probe) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(server, capabilities::probe(&stored))
    })
    .await
    .unwrap();
    let (_, caps) = probe.unwrap();
    assert_eq!(caps.db_size, Some(17));
    assert_eq!(caps.server_version.as_deref(), Some("7.2.1"));
    assert_eq!(caps.role.as_deref(), Some("master"));
}

#[tokio::test]
async fn refuses_non_sockets_and_never_authenticates_to_a_replacement_listener() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("redis.sock");
    let mut stored = base();
    stored.host = path.to_str().unwrap().into();
    stored.password = "private".into();
    std::fs::write(&path, b"regular file").unwrap();
    assert!(open(&stored).await.is_err());
    assert!(Connector::prepare(&stored).await.is_err());
    std::fs::remove_file(&path).unwrap();
    let _original = UnixListener::bind(&path).unwrap();
    let prepared = Connector::prepare(&stored).await.unwrap().unwrap();
    std::fs::rename(&path, dir.path().join("original")).unwrap();
    let replacement = UnixListener::bind(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        let inspect = async {
            let (mut stream, _) = replacement.accept().await.unwrap();
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        };
        let (attempt, ()) = tokio::join!(prepared.connect(), inspect);
        assert!(attempt.is_err());
    })
    .await
    .unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(path, &link).unwrap();
    stored.host = link.to_str().unwrap().into();
    assert!(open(&stored).await.is_err());
}
