//! In-memory RESP peer. Validate command order, including paths that must
//! leave the browse connection without a WATCH or a queued write.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

type Exchange = (&'static str, &'static str);
const OK: &str = "+OK\r\n";
const QUEUED: &str = "+QUEUED\r\n";
const MEMORY: Exchange = ("JSON.DEBUG MEMORY doc", ":64\r\n");
const READ: Exchange = ("JSON.GET doc", "$7\r\n{\"n\":1}\r\n");
const WRITE: Exchange = ("JSON.SET doc . {\"n\":2} XX", QUEUED);

async fn fixture(script: Vec<Exchange>) -> (RedisSession, tokio::task::JoinHandle<()>) {
    let (client, server) = tokio::io::duplex(8192);
    let peer = tokio::spawn(async move {
        let mut input = BufReader::new(server);
        let mut script = script.into_iter();
        let mut line = String::new();
        loop {
            line.clear();
            if input.read_line(&mut line).await.unwrap() == 0 {
                assert!(
                    script.next().is_none(),
                    "commands missing from the request sequence"
                );
                break;
            }
            let count: usize = line[1..].trim().parse().unwrap();
            let mut args = Vec::new();
            for _ in 0..count {
                line.clear();
                input.read_line(&mut line).await.unwrap();
                let len: usize = line[1..].trim().parse().unwrap();
                let mut arg = vec![0; len + 2];
                input.read_exact(&mut arg).await.unwrap();
                args.push(String::from_utf8(arg[..len].to_vec()).unwrap());
            }
            let response = if args[0] == "CLIENT" {
                OK
            } else {
                let (expected, reply) = script.next().expect("unexpected extra request");
                assert_eq!(args.join(" "), expected);
                reply
            };
            if response.is_empty() {
                break;
            }
            input
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });
    let (conn, driver) = MultiplexedConnection::new(&Default::default(), client)
        .await
        .unwrap();
    tokio::spawn(driver);
    let profile: RedisStoredConnection = serde_json::from_value(serde_json::json!({
        "id":"test","name":"test","role":"","host":"offline.invalid","port":6379,
        "user":"","password":""
    }))
    .unwrap();
    let policy = RedisPolicy {
        read_only: false,
        confirm_writes: true,
    };
    let active = Connections::new(
        &profile,
        policy,
        None,
        vec![[(conn.clone(), None), (conn, None)]],
    );
    (
        RedisSession {
            connection_id: "test".into(),
            policy,
            default_db: 0,
            cluster_seed: None,
            sentinel: false,
            _route: None,
            active: tokio::sync::RwLock::new(active),
        },
        peer,
    )
}

async fn snapshot(session: &RedisSession) -> RedisJsonDocument {
    RedisJsonDocument {
        epoch: session.active.read().await.epoch,
        db: 0,
        key: "doc".into(),
        raw: r#"{"n":1}"#.into(),
    }
}

#[tokio::test]
async fn json_root_review_compares_exact_bytes_and_preserves_the_absolute_expiry() {
    let (session, peer) = fixture(vec![
        ("TYPE doc", "+ReJSON-RL\r\n"),
        ("TTL doc", ":30\r\n"),
        ("OBJECT ENCODING doc", "+raw\r\n"),
        MEMORY,
        READ,
        ("WATCH doc", OK),
        MEMORY,
        READ,
        ("PTTL doc", ":29632\r\n"),
        ("PEXPIRETIME doc", ":1999123456789\r\n"),
        ("MULTI", OK),
        WRITE,
        ("PEXPIREAT doc 1999123456789", QUEUED),
        ("EXEC", "*2\r\n+OK\r\n:1\r\n"),
    ])
    .await;
    let inspection = session.inspect(0, "doc".into()).await.unwrap();
    let RedisKeyValue::Json(doc) = inspection.value else {
        panic!("expected a JSON document");
    };
    assert_eq!(doc.text(), r#"{"n":1}"#);
    for invalid in ["{", r#"{"n":1}"#] {
        assert!(session.review_json(&doc, invalid.into()).is_err());
    }
    let review = session.review_json(&doc, r#"{"n":2}"#.into()).unwrap();
    assert_eq!(review.replacement(), r#"{"n":2}"#);
    session.apply_json(review).await.unwrap();
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn failed_checks_disarm_watch_and_never_send_an_unprotected_write() {
    for (script, expected) in [
        (
            vec![
                ("WATCH doc", OK),
                MEMORY,
                ("JSON.GET doc", "$4\r\nnull\r\n"),
                ("UNWATCH", OK),
            ],
            STALE,
        ),
        (
            vec![
                ("WATCH doc", OK),
                MEMORY,
                READ,
                ("PTTL doc", ":12\r\n"),
                ("PEXPIRETIME doc", "-ERR unknown command\r\n"),
                ("UNWATCH", OK),
            ],
            EXPIRY,
        ),
        (
            vec![
                ("WATCH doc", OK),
                MEMORY,
                READ,
                ("PTTL doc", ":-1\r\n"),
                ("MULTI", "-NOPERM denied\r\n"),
                ("UNWATCH", OK),
            ],
            "denied",
        ),
        (
            vec![
                ("WATCH doc", OK),
                MEMORY,
                READ,
                ("PTTL doc", ":-1\r\n"),
                ("MULTI", OK),
                WRITE,
                ("EXEC", "*-1\r\n"),
            ],
            STALE,
        ),
        (
            vec![
                ("WATCH doc", OK),
                MEMORY,
                READ,
                ("PTTL doc", ":12\r\n"),
                ("PEXPIRETIME doc", ":1234\r\n"),
                ("MULTI", OK),
                WRITE,
                ("PEXPIREAT doc 1234", "-NOPERM denied\r\n"),
                ("DISCARD", OK),
            ],
            "refused",
        ),
    ] {
        let (session, peer) = fixture(script).await;
        let original = snapshot(&session).await;
        let review = session.review_json(&original, r#"{"n":2}"#.into()).unwrap();
        let error = session.apply_json(review).await.unwrap_err();
        assert!(
            matches!(&error,RedisSessionError::Failed(reason) if reason.contains(expected)),
            "{error}"
        );
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn module_absence_and_oversized_values_leave_an_inspectable_read_only_result() {
    for error in ["-ERR unknown command\r\n", ":262145\r\n"] {
        let (session, peer) = fixture(vec![
            ("TYPE doc", "+ReJSON-RL\r\n"),
            ("TTL doc", ":-1\r\n"),
            ("OBJECT ENCODING doc", "+raw\r\n"),
            ("JSON.DEBUG MEMORY doc", error),
        ])
        .await;
        assert!(matches!(
            session.inspect(0, "doc".into()).await.unwrap().value,
            RedisKeyValue::Unsupported(_)
        ));
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn stale_sessions_and_read_only_policy_refuse_reviews_without_any_command() {
    let (mut session, peer) = fixture(vec![]).await;
    let mut doc = snapshot(&session).await;
    let review = session.review_json(&doc, "true".into()).unwrap();
    doc.epoch = Uuid::new_v4();
    assert!(session.review_json(&doc, "true".into()).is_err());
    session.policy.read_only = true;
    assert!(session.apply_json(review).await.is_err());
    assert!(session
        .review_json(&snapshot(&session).await, "true".into())
        .is_err());
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn lost_exec_never_replays_or_allows_reuse() {
    let (session, peer) = fixture(vec![
        ("WATCH doc", OK),
        MEMORY,
        READ,
        ("PTTL doc", ":-1\r\n"),
        ("MULTI", OK),
        WRITE,
        ("EXEC", ""),
    ])
    .await;
    let doc = snapshot(&session).await;
    let review = session.review_json(&doc, r#"{"n":2}"#.into()).unwrap();
    assert!(matches!(
        session.apply_json(review).await,
        Err(RedisSessionError::Lost(_))
    ));
    assert!(matches!(
        session.review_json(&doc, "true".into()),
        Err(RedisSessionError::Lost(_))
    ));
    peer.await.unwrap();
}

const SAMPLE_EDIT: &str = concat!(
    "EVAL ",
    include_str!("redis_session_sample.lua"),
    " 1 metrics 11 3 4.5"
);

fn series_script() -> Vec<Exchange> {
    vec![
        ("TYPE metrics", "+TSDB-TYPE\r\n"),
        ("TTL metrics", ":30\r\n"),
        ("OBJECT ENCODING metrics", "+raw\r\n"),
        (
            "TS.REVRANGE metrics - + COUNT 201",
            "*2\r\n*2\r\n:11\r\n$1\r\n3\r\n*2\r\n:10\r\n$1\r\n2\r\n",
        ),
    ]
}

#[tokio::test]
async fn sample_review_binds_to_the_original_database_key_and_point() {
    let mut script = vec![("SELECT 2", OK)];
    script.extend(series_script());
    script.push((SAMPLE_EDIT, ":1\r\n"));
    let (session, peer) = fixture(script).await;
    let mut inspection = session.inspect(2, "metrics".into()).await.unwrap();
    assert_eq!(inspection.sample(0), Some((11, "3")));
    assert_eq!(inspection.sample(1), Some((10, "2")));
    for bad in ["nan", "inf", "1e500", "3.0", "4.5\nDEL metrics", ""] {
        assert!(session.review_sample(&inspection, 0, bad.into()).is_err());
    }
    assert!(session.review_sample(&inspection, 2, "4".into()).is_err());
    // Even if a caller reorders the public display rows, review uses only
    // the backend snapshot and specifies the actual point and write.
    let RedisKeyValue::Module(rows) = &mut inspection.value else {
        panic!()
    };
    rows.reverse();
    let review = session
        .review_sample(&inspection, 0, "4.50".into())
        .unwrap();
    assert_eq!(review.timestamp(), 11);
    assert_eq!(review.original(), "3");
    assert_eq!(review.command(), "TS.ADD metrics 11 4.5 ON_DUPLICATE LAST");
    session.apply_sample(review).await.unwrap();
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn sample_conflicts_and_access_denials_are_definite_but_post_write_failures_are_not() {
    for (reply, unknown) in [
        (":0\r\n", false),
        (":-1\r\n", false),
        (":-2\r\n", false),
        (":-3\r\n", false),
        (":-4\r\n", true),
        ("", true),
    ] {
        let mut script = series_script();
        script.push((SAMPLE_EDIT, reply));
        let (session, peer) = fixture(script).await;
        let inspected = session.inspect(0, "metrics".into()).await.unwrap();
        let review = session.review_sample(&inspected, 0, "4.5".into()).unwrap();
        let error = session.apply_sample(review).await.unwrap_err();
        assert_eq!(matches!(error, RedisSessionError::Lost(_)), unknown);
        assert_eq!(
            session.review_sample(&inspected, 0, "4.5".into()).is_err(),
            unknown
        );
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn sample_edits_cannot_bypass_policy_or_move_to_another_session() {
    let (mut session, peer) = fixture(series_script()).await;
    let original = session.inspect(0, "metrics".into()).await.unwrap();
    let review = || session.review_sample(&original, 0, "4.5".into()).unwrap();
    let (other, other_peer) = fixture(vec![]).await;
    assert!(other.review_sample(&original, 0, "4.5".into()).is_err());
    assert!(other.apply_sample(review()).await.is_err());
    let approved = review();
    session.policy.read_only = true;
    assert!(session.review_sample(&original, 0, "4.5".into()).is_err());
    assert!(session.apply_sample(approved).await.is_err());
    drop(session);
    drop(other);
    peer.await.unwrap();
    other_peer.await.unwrap();
}
