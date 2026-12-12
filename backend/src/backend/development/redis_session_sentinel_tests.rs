//! Local RESP fixtures. No Redis installation, credentials or external service.
use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicU16, Ordering},
    Arc, Mutex,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Node {
    port: u16,
    target: AtomicU16,
    demoted: AtomicBool,
    log: Mutex<Vec<String>>,
}

impl Node {
    async fn start() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let node = Arc::new(Self {
            port: listener.local_addr().unwrap().port(),
            ..Self::default()
        });
        let handle = node.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle.clone().serve(stream));
            }
        });
        node
    }

    fn point_to(&self, primary: &Node) {
        self.target.store(primary.port, Ordering::SeqCst);
    }

    fn count(&self, head: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| cmd.starts_with(head))
            .count()
    }

    async fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let mut multi = false;
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                return;
            }
            let n: usize = line[1..].trim().parse().unwrap();
            let mut args = Vec::new();
            for _ in 0..n {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                let len: usize = line[1..].trim().parse().unwrap();
                let mut arg = vec![0; len + 2];
                stream.read_exact(&mut arg).await.unwrap();
                args.push(String::from_utf8(arg[..len].to_vec()).unwrap());
            }
            self.log.lock().unwrap().push(args.join(" "));
            let response = match args[0].as_str() {
                "CLIENT" if args[1] == "SETNAME" && args[2] == "denied" => {
                    "-NOPERM SETNAME blocked\r\n".into()
                }
                "PING" if args.get(1).is_some_and(|word| word == "slow") => {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    "+PONG\r\n".into()
                }
                "SENTINEL" => {
                    let port = self.target.load(Ordering::SeqCst).to_string();
                    format!("*2\r\n$9\r\n127.0.0.1\r\n${}\r\n{port}\r\n", port.len())
                }
                "MULTI" => {
                    multi = true;
                    "+OK\r\n".into()
                }
                "EXEC" | "DISCARD" => {
                    multi = false;
                    "+OK\r\n".into()
                }
                _ if multi => "+QUEUED\r\n".into(),
                "ROLE" if self.demoted.load(Ordering::SeqCst) => "*1\r\n$5\r\nslave\r\n".into(),
                "ROLE" => "*3\r\n$6\r\nmaster\r\n:0\r\n*0\r\n".into(),
                "SET" if args[1] == "lost" => return,
                "SET" if args[1] == "race" => "-READONLY node is now a replica\r\n".into(),
                _ => "+OK\r\n".into(),
            };
            if stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    }

    async fn session(&self) -> RedisSession {
        self.session_with("127.0.0.1").await
    }

    async fn session_with(&self, hosts: &str) -> RedisSession {
        let record = serde_json::from_value(serde_json::json!({
            "id":"test", "name":"test", "role":"", "host":hosts, "port":self.port,
            "user":"", "password":"", "options":{"redisSentinel":"orders"}
        }))
        .unwrap();
        RedisSession::connect(record, None).await.unwrap()
    }
}

#[tokio::test]
async fn conflicting_control_sockets_cannot_redirect_or_authorize_a_write() {
    let first = Node::start().await;
    let second = Node::start().await;
    let old = Node::start().await;
    let candidate = Node::start().await;
    first.point_to(&old);
    second.point_to(&old);
    let session = first
        .session_with(&format!("127.0.0.1,127.0.0.1:{}", second.port))
        .await;
    second.point_to(&candidate);
    assert!(matches!(session.run(command("SET k v"), true).await,
        Err(RedisSessionError::Lost(reason)) if reason.contains("disagree")));
    assert_eq!(old.count("SET"), 0);
    assert_eq!(candidate.count("ROLE"), 0);
}

fn command(text: &str) -> Vec<Vec<u8>> {
    text.split_whitespace()
        .map(|word| word.as_bytes().to_vec())
        .collect()
}

#[tokio::test]
async fn verified_replacement_preserves_select_but_never_dispatches_the_pending_write() {
    let sentinel = Node::start().await;
    let old = Node::start().await;
    let new = Node::start().await;
    sentinel.point_to(&old);
    let profile = serde_json::from_value(serde_json::json!({
        "id":"test","name":"test","role":"","host":"127.0.0.1","port":sentinel.port,
        "user":"","password":"","options":{"redisSentinel":"orders","redisClientName":"dbunk-test","redisConnectTimeoutMs":9000}
    })).unwrap();
    let session = RedisSession::connect(profile, None).await.unwrap();
    assert_eq!(old.count("CLIENT SETNAME dbunk-test"), 2);
    let cursor = session
        .active
        .read()
        .await
        .next_cursor(0, "7")
        .await
        .unwrap()
        .unwrap();
    session.run(command("SELECT 3"), true).await.unwrap();
    // The old node still believes it is a master.
    sentinel.point_to(&new);
    let result = session.run(command("SET k v"), true).await;
    assert!(matches!(result, Err(RedisSessionError::Failed(reason)) if reason == SWITCHED));
    assert_eq!(old.count("SET"), 0);
    assert_eq!(new.count("SET"), 0);
    assert_eq!(new.count("SELECT 3"), 2);
    assert_eq!(new.count("CLIENT SETNAME dbunk-test"), 2);
    assert_eq!(sentinel.count("CLIENT SETNAME"), 0);
    assert_eq!(session.default_db(), 0);
    assert!(session.active.read().await.parse_cursor(&cursor).is_err());
    assert!(matches!(
        session.run(command("SET k v"), true).await.unwrap(),
        RedisConsoleOutcome::Reply { db: 3, .. }
    ));
    assert_eq!(new.count("SET"), 1);
}

#[tokio::test]
async fn an_undiscovered_demotion_never_receives_the_write() {
    let sentinel = Node::start().await;
    let old = Node::start().await;
    sentinel.point_to(&old);
    let session = sentinel.session().await;
    old.demoted.store(true, Ordering::SeqCst);
    let result = session.run(command("SET k v"), true).await;
    assert!(matches!(result, Err(RedisSessionError::Lost(reason)) if reason == DEMOTED));
    assert_eq!(old.count("SET"), 0);
}

#[tokio::test]
async fn a_switch_does_not_transfer_watch_transaction_or_client_state() {
    let sentinel = Node::start().await;
    let old = Node::start().await;
    let new = Node::start().await;
    for setup in ["WATCH k", "MULTI", "CLIENT SETNAME caller"] {
        sentinel.point_to(&old);
        let session = sentinel.session().await;
        session.run(command(setup), true).await.unwrap();
        if setup == "MULTI" {
            // The ROLE probe must never be queued on this socket.
            session.run(command("SET k v"), true).await.unwrap();
        }
        sentinel.point_to(&new);
        assert!(matches!(
            session.run(command("EXEC"), true).await,
            Err(RedisSessionError::Lost(_))
        ));
    }
    assert_eq!(old.count("EXEC"), 0);
    assert_eq!(new.count("ROLE"), 0);
    assert_eq!(new.count("EXEC"), 0);
}

#[tokio::test]
async fn ambiguous_and_readonly_replies_latch_loss_even_if_a_new_primary_is_available() {
    let sentinel = Node::start().await;
    let old = Node::start().await;
    let new = Node::start().await;
    for write in ["SET lost v", "SET race v"] {
        sentinel.point_to(&old);
        let session = sentinel.session().await;
        let first = session.run(command(write), true).await;
        assert!(matches!(first, Err(RedisSessionError::Lost(_))));
        sentinel.point_to(&new);
        assert_eq!(session.run(command("PING"), true).await, first);
        assert_eq!(old.count(write), 1);
        assert_eq!(new.count(write), 0);
    }
}

#[tokio::test]
async fn denied_client_name_refuses_session_and_a_command_deadline_latches_loss() {
    let node = Node::start().await;
    let mut profile: RedisStoredConnection = serde_json::from_value(serde_json::json!({
        "id":"test","name":"test","role":"","host":"127.0.0.1","port":node.port,
        "user":"","password":"","options":{"redisClientName":"denied","redisCommandTimeoutMs":100}
    }))
    .unwrap();
    assert!(
        matches!(RedisSession::connect(profile.clone(),None).await,Err(reason) if reason.contains("CLIENT SETNAME"))
    );
    profile.options.redis_client_name = Some("accepted".into());
    let session = RedisSession::connect(profile, None).await.unwrap();
    assert_eq!(node.count("CLIENT SETNAME accepted"), 2);
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        session.run(command("PING slow"), true),
    )
    .await
    .unwrap();
    assert!(matches!(response,Err(RedisSessionError::Lost(reason)) if reason.contains("100 ms")));
    assert!(matches!(
        session.run(command("PING"), true).await,
        Err(RedisSessionError::Lost(_))
    ));
    assert_eq!(node.count("PING"), 1);
}
