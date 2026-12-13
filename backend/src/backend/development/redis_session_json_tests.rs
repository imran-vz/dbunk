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
                if args
                    .get(1)
                    .is_some_and(|v| v == super::super::module_edit::GUARD)
                {
                    args[1] = "<guard>".into();
                } else if args
                    .get(1)
                    .is_some_and(|v| v == super::super::module_edit::STREAM_GUARD)
                {
                    args[1] = "<stream>".into();
                }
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
            timeouts: active.timeouts,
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

const PREFLIGHT: &str = "*2\r\n$40\r\n0123456789012345678901234567890123456789\r\n:2\r\n";
const CMS_PREFLIGHT: &str = "EVAL_RO <guard> 1 hits  2 CMS.INCRBY alice 3";
const CMS_APPLY: &str =
    "EVAL <guard> 1 hits 0123456789012345678901234567890123456789 2 CMS.INCRBY alice 3";

fn cms_script() -> Vec<Exchange> {
    vec![
        ("TYPE hits", "+CMSk-TYPE\r\n"),
        ("TTL hits", ":-1\r\n"),
        ("OBJECT ENCODING hits", "+raw\r\n"),
        ("CMS.INFO hits", "*2\r\n+count\r\n:2\r\n"),
    ]
}

#[tokio::test]
async fn module_writes_require_a_current_review_and_never_replay() {
    for (reply, lost) in [
        (":1\r\n", false),
        (":0\r\n", false),
        (":-9\r\n", true),
        ("", true),
    ] {
        let mut script = cms_script();
        script.extend([(CMS_PREFLIGHT, PREFLIGHT), (CMS_APPLY, reply)]);
        let (session, peer) = fixture(script).await;
        let mut inspection = session.inspect(0, "hits".into()).await.unwrap();
        assert_eq!(inspection.module_edit(), Some(RedisModuleEdit::CountMin));
        inspection.kind = "MBbloom--".into();
        inspection.value = RedisKeyValue::Missing;
        let review = session
            .review_module(&inspection, "alice".into(), Some(3))
            .await
            .unwrap();
        assert_eq!(review.command(), "CMS.INCRBY hits alice 3");
        assert_eq!(review.count(), Some(2));
        let result = session.apply_module(review).await;
        assert_eq!(result.is_ok(), reply == ":1\r\n");
        assert_eq!(matches!(result, Err(RedisSessionError::Lost(_))), lost);
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn module_preflight_honors_epoch_policy_and_counter_bounds() {
    let mut script = cms_script();
    script.extend([(CMS_PREFLIGHT, ":-4\r\n"), (CMS_PREFLIGHT, PREFLIGHT)]);
    let (mut session, peer) = fixture(script).await;
    let inspected = session.inspect(0, "hits".into()).await.unwrap();
    let (other, other_peer) = fixture(vec![]).await;
    assert!(other
        .review_module(&inspected, "alice".into(), Some(3))
        .await
        .is_err());
    for (item, n) in [
        ("", 1),
        ("a\nb", 1),
        ("alice", 0),
        ("alice", 1_000_001),
        ("alice", 3),
    ] {
        assert!(session
            .review_module(&inspected, item.into(), Some(n))
            .await
            .is_err());
    }
    let review = session
        .review_module(&inspected, "alice".into(), Some(3))
        .await
        .unwrap();
    session.policy.read_only = true;
    assert!(session
        .review_module(&inspected, "alice".into(), Some(3))
        .await
        .is_err());
    assert!(session.apply_module(review).await.is_err());
    drop(other);
    drop(session);
    other_peer.await.unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn append_requires_an_explicit_later_time_and_eligible_series() {
    let mut script = series_script();
    let check = "EVAL_RO <guard> 1 metrics  11 TS.ADD 12 2.5 ON_DUPLICATE BLOCK 3";
    script.extend([(check, ":-5\r\n"), (check, PREFLIGHT)]);
    let (session, peer) = fixture(script).await;
    let series = session.inspect(0, "metrics".into()).await.unwrap();
    for time in [-1, 10, 11, i64::MAX] {
        assert!(session
            .review_append(&series, time, "3".into())
            .await
            .is_err());
    }
    assert!(session
        .review_module(&series, "3".into(), None)
        .await
        .is_err());
    assert!(session
        .review_append(&series, 12, "2.5".into())
        .await
        .is_err());
    let review = session
        .review_append(&series, 12, "2.50".into())
        .await
        .unwrap();
    assert_eq!(review.command(), "TS.ADD metrics 12 2.5 ON_DUPLICATE BLOCK");
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn sample_backfill_retains_latest_observation_and_refuses_occupied_targets() {
    let mut script = series_script();
    let check = "EVAL_RO <guard> 1 metrics  11 TS.ADD 9 1.5 ON_DUPLICATE BLOCK 3";
    let apply = "EVAL <guard> 1 metrics 0123456789012345678901234567890123456789 11 TS.ADD 9 1.5 ON_DUPLICATE BLOCK 3";
    script.extend([
        (check, ":-6\r\n"),
        (check, ":-8\r\n"),
        (check, PREFLIGHT),
        (apply, ":-8\r\n"),
    ]);
    let (session, peer) = fixture(script).await;
    let mut series = session.inspect(0, "metrics".into()).await.unwrap();
    // Supplying an earlier timestamp to the legacy append API is still
    // rejected locally. Mutating the public grid must not change the guard.
    series.value = RedisKeyValue::Missing;
    assert!(session
        .review_append(&series, 9, "1.5".into())
        .await
        .is_err());
    for invalid in [-1, 11, i64::MAX] {
        assert!(session
            .review_insert_sample(&series, invalid, "1.5".into())
            .await
            .is_err());
    }
    for expected in ["retention", "exists"] {
        let error = session
            .review_insert_sample(&series, 9, "1.5".into())
            .await
            .err()
            .unwrap();
        assert!(matches!(error, RedisSessionError::Failed(reason) if reason.contains(expected)));
    }
    let review = session
        .review_insert_sample(&series, 9, "1.5".into())
        .await
        .unwrap();
    assert_eq!(review.command(), "TS.ADD metrics 9 1.5 ON_DUPLICATE BLOCK");
    assert!(
        matches!(session.apply_module(review).await, Err(RedisSessionError::Failed(reason)) if reason.contains("exists"))
    );
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn configured_series_filter_refusals_are_distinct_from_uncertain_execution() {
    let mut script = series_script();
    let check = "EVAL_RO <guard> 1 metrics  11 TS.ADD 12 3.1 ON_DUPLICATE BLOCK 3";
    let apply = "EVAL <guard> 1 metrics 0123456789012345678901234567890123456789 11 TS.ADD 12 3.1 ON_DUPLICATE BLOCK 3";
    script.extend([(check, ":-7\r\n"), (check, PREFLIGHT), (apply, ":-9\r\n")]);
    let (session, peer) = fixture(script).await;
    let series = session.inspect(0, "metrics".into()).await.unwrap();
    assert!(
        matches!(session.review_insert_sample(&series, 12, "3.1".into()).await, Err(RedisSessionError::Failed(reason)) if reason.contains("IGNORE"))
    );
    let review = session
        .review_insert_sample(&series, 12, "3.1".into())
        .await
        .unwrap();
    assert!(matches!(
        session.apply_module(review).await,
        Err(RedisSessionError::Lost(_))
    ));
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn topk_increments_require_known_membership_and_bounded_counter_work() {
    let check = "EVAL <guard> 1 leaders  5 TOPK.INCRBY alice 3";
    let apply =
        "EVAL <guard> 1 leaders 0123456789012345678901234567890123456789 5 TOPK.INCRBY alice 3";
    let (session, peer) = fixture(vec![
        ("TYPE leaders", "+TopK-TYPE\r\n"),
        ("TTL leaders", ":-1\r\n"),
        ("OBJECT ENCODING leaders", "+raw\r\n"),
        ("TOPK.INFO leaders", "*4\r\n+k\r\n:5\r\n+depth\r\n:7\r\n"),
        (check, ":-4\r\n"),
        (check, ":-10\r\n"),
        // A missing membership cannot be treated as a harmless increment.
        (check, PREFLIGHT),
        (
            check,
            "*3\r\n$40\r\n0123456789012345678901234567890123456789\r\n:0\r\n:1\r\n",
        ),
        (
            check,
            "*3\r\n$40\r\n0123456789012345678901234567890123456789\r\n:4294967293\r\n:0\r\n",
        ),
        (
            check,
            "*3\r\n$40\r\n0123456789012345678901234567890123456789\r\n:2\r\n:1\r\n",
        ),
        (apply, ":1\r\n"),
    ])
    .await;
    let inspected = session.inspect(0, "leaders".into()).await.unwrap();
    for by in [0, 100_001, u32::MAX] {
        assert!(session
            .review_module(&inspected, "alice".into(), Some(by))
            .await
            .is_err());
    }
    for expected in ["overflow", "depth", "access", "overflow", "overflow"] {
        let error = session
            .review_module(&inspected, "alice".into(), Some(3))
            .await
            .err()
            .unwrap();
        assert!(matches!(error, RedisSessionError::Failed(reason) if reason.contains(expected)));
    }
    let review = session
        .review_module(&inspected, "alice".into(), Some(3))
        .await
        .unwrap();
    assert_eq!(review.count(), Some(2));
    assert!(!review.may_displace());
    assert_eq!(review.command(), "TOPK.INCRBY leaders alice 3");
    session.apply_module(review).await.unwrap();
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn topk_nonmembers_receive_a_warning_even_with_a_nonzero_estimate() {
    let check = "EVAL <guard> 1 leaders  1 TOPK.ADD alice";
    let apply = "EVAL <guard> 1 leaders 0123456789012345678901234567890123456789 1 TOPK.ADD alice";
    let (session, peer) = fixture(vec![
        ("TYPE leaders", "+TopK-TYPE\r\n"),
        ("TTL leaders", ":120\r\n"),
        ("OBJECT ENCODING leaders", "+raw\r\n"),
        ("TOPK.INFO leaders", "*4\r\n+k\r\n:1\r\n+depth\r\n:7\r\n"),
        (
            check,
            "*3\r\n$40\r\n0123456789012345678901234567890123456789\r\n:0\r\n:0\r\n",
        ),
        (apply, ":0\r\n"),
        (
            check,
            "*3\r\n$40\r\n0123456789012345678901234567890123456789\r\n:3\r\n:0\r\n",
        ),
        (apply, ":1\r\n"),
    ])
    .await;
    let inspected = session.inspect(0, "leaders".into()).await.unwrap();
    for count in [0, 3] {
        let review = session
            .review_module(&inspected, "alice".into(), None)
            .await
            .unwrap();
        assert_eq!(review.count(), Some(count));
        assert!(review.may_displace());
        assert_eq!(review.command(), "TOPK.ADD leaders alice");
        let result = session.apply_module(review).await;
        if count == 0 {
            assert!(
                matches!(result,Err(RedisSessionError::Failed(reason)) if reason.contains("changed"))
            );
        } else {
            result.unwrap();
        }
    }
    drop(session);
    peer.await.unwrap();
}

fn stream_script() -> Vec<Exchange> {
    vec![
        ("TYPE events", "+stream\r\n"),
        ("TTL events", ":30\r\n"),
        ("OBJECT ENCODING events", "+stream\r\n"),
        ("XLEN events", ":1\r\n"),
        (
            // One extra entry tells the inspector whether another page exists.
            "XRANGE events - + COUNT 201",
            "*1\r\n*2\r\n$4\r\n10-0\r\n*2\r\n$1\r\nk\r\n$4\r\nseed\r\n",
        ),
    ]
}

const STREAM_DATA: &str = r#"[["tag","first"],["tag","two words"],["MAXLEN","0"]]"#;
const STREAM_CHECK: &str =
    "EVAL_RO <stream> 1 events  1 XADD NOMKSTREAM * tag first tag two words MAXLEN 0 10-0/10-0";
const STREAM_APPLY:&str = "EVAL <stream> 1 events 0123456789012345678901234567890123456789 1 XADD NOMKSTREAM * tag first tag two words MAXLEN 0 10-0/10-0";
const STREAM_RECEIPT: &str = "*2\r\n$40\r\n0123456789012345678901234567890123456789\r\n:-1\r\n";

#[tokio::test]
async fn stream_reviews_preserve_pairs_and_require_a_generated_id_without_replay() {
    for (reply, ok, lost) in [
        ("$4\r\n11-0\r\n", true, false),
        (":0\r\n", false, false),
        (":1\r\n", false, true),
        ("$3\r\nbad\r\n", false, true),
        ("", false, true),
    ] {
        let mut script = stream_script();
        script.extend([(STREAM_CHECK, STREAM_RECEIPT), (STREAM_APPLY, reply)]);
        let (session, peer) = fixture(script).await;
        let mut inspection = session.inspect(0, "events".into()).await.unwrap();
        assert_eq!(inspection.module_edit(), Some(RedisModuleEdit::Stream));
        inspection.value = RedisKeyValue::Missing;
        inspection.length = Some(67);
        let review = session
            .review_module(&inspection, STREAM_DATA.into(), None)
            .await
            .unwrap();
        assert_eq!(
            review.command(),
            r#"XADD events NOMKSTREAM * tag first tag "two words" MAXLEN 0"#
        );
        let result = session.apply_module_with_id(review).await;
        assert_eq!(result.is_ok(), ok);
        if ok {
            assert_eq!(result.unwrap().as_deref(), Some("11-0"));
        } else {
            assert_eq!(matches!(result, Err(RedisSessionError::Lost(_))), lost);
        }
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn stream_inspection_rejects_invalid_pairs_stale_sessions_and_policy_changes() {
    let mut script = stream_script();
    script.extend([(STREAM_CHECK, ":-1\r\n"), (STREAM_CHECK, STREAM_RECEIPT)]);
    let (mut session, peer) = fixture(script).await;
    let inspected = session.inspect(0, "events".into()).await.unwrap();
    for invalid in [
        "[]",
        r#"{"field":"value"}"#,
        r#"[["k",3]]"#,
        r#"[["k","v","x"]]"#,
        r#"[["","v"]]"#,
    ] {
        assert!(session
            .review_module(&inspected, invalid.into(), None)
            .await
            .is_err());
    }
    let oversized = serde_json::to_string(&vec![["k", "v"]; 65]).unwrap();
    assert!(session
        .review_module(&inspected, oversized, None)
        .await
        .is_err());
    assert!(session
        .review_module(&inspected, STREAM_DATA.into(), Some(2))
        .await
        .is_err());
    let (other, other_peer) = fixture(vec![]).await;
    assert!(other
        .review_module(&inspected, STREAM_DATA.into(), None)
        .await
        .is_err());
    assert!(session
        .review_module(&inspected, STREAM_DATA.into(), None)
        .await
        .is_err());
    let review = session
        .review_module(&inspected, STREAM_DATA.into(), None)
        .await
        .unwrap();
    session.policy.read_only = true;
    assert!(session.apply_module(review).await.is_err());
    drop(session);
    drop(other);
    peer.await.unwrap();
    other_peer.await.unwrap();
}

const SCRIPT_DENIED: Exchange = (
    concat!(
        "EVAL ",
        include_str!("redis_session_entry.lua"),
        " 1 k string  old new 3"
    ),
    "-NOPERM no scripting\r\n",
);

fn string_read() -> Vec<Exchange> {
    vec![
        ("TYPE k", "+string\r\n"),
        ("TTL k", ":30\r\n"),
        ("OBJECT ENCODING k", "+raw\r\n"),
        ("STRLEN k", ":3\r\n"),
        ("GETRANGE k 0 65536", "$3\r\nold\r\n"),
    ]
}

#[tokio::test]
async fn script_denial_permits_a_single_watched_write_but_uncertain_execution_never_replays() {
    for (reply, success) in [("*1\r\n+OK\r\n", true), ("", false)] {
        let mut script = string_read();
        script.extend([
            SCRIPT_DENIED,
            ("WATCH k", OK),
            ("TYPE k", "+string\r\n"),
            ("GETRANGE k 0 3", "$3\r\nold\r\n"),
            ("MULTI", OK),
            ("SET k new XX KEEPTTL", QUEUED),
            ("EXEC", reply),
        ]);
        let (session, peer) = fixture(script).await;
        let inspection = session.inspect(0, "k".into()).await.unwrap();
        let review = session.review_entry(&inspection, 0, "new".into()).unwrap();
        let applied = session.apply_entry(review).await;
        if success {
            applied.unwrap();
        } else {
            assert!(matches!(applied, Err(RedisSessionError::Lost(_))));
            assert!(matches!(
                session.review_entry(&inspection, 0, "another".into()),
                Err(RedisSessionError::Lost(_))
            ));
        }
        drop(session);
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn a_longer_string_with_the_same_prefix_cannot_pass_the_watch_guard() {
    let mut script = string_read();
    script.extend([
        SCRIPT_DENIED,
        ("WATCH k", OK),
        ("TYPE k", "+string\r\n"),
        ("GETRANGE k 0 3", "$4\r\nold!\r\n"),
        ("UNWATCH", OK),
    ]);
    let (session, peer) = fixture(script).await;
    let inspection = session.inspect(0, "k".into()).await.unwrap();
    let review = session.review_entry(&inspection, 0, "new".into()).unwrap();
    assert!(matches!(
        session.apply_entry(review).await,
        Err(RedisSessionError::Failed(_))
    ));
    drop(session);
    peer.await.unwrap();
}

#[tokio::test]
async fn watched_hash_edits_never_remove_a_field_expiry_even_when_hpttl_is_denied() {
    for (ttl, tail, success) in [
        (
            "*1\r\n:45000\r\n",
            vec![
                ("MULTI", OK),
                ("HSETEX k FXX KEEPTTL FIELDS 1 f new", QUEUED),
                ("EXEC", "*1\r\n:1\r\n"),
            ],
            true,
        ),
        (
            "-NOPERM denied\r\n",
            vec![("INFO server", "-NOPERM denied\r\n"), ("UNWATCH", OK)],
            false,
        ),
    ] {
        let mut script = vec![
            ("TYPE k", "+hash\r\n"),
            ("TTL k", ":-1\r\n"),
            ("OBJECT ENCODING k", "+listpack\r\n"),
            ("HLEN k", ":1\r\n"),
            (
                "HSCAN k 0 COUNT 200",
                "*2\r\n$1\r\n0\r\n*2\r\n$1\r\nf\r\n$3\r\nold\r\n",
            ),
            (
                concat!(
                    "EVAL ",
                    include_str!("redis_session_entry.lua"),
                    " 1 k hash f old new 1"
                ),
                "-NOPERM no scripting\r\n",
            ),
            ("WATCH k", OK),
            ("TYPE k", "+hash\r\n"),
            ("HSTRLEN k f", ":3\r\n"),
            ("HGET k f", "$3\r\nold\r\n"),
            ("HPTTL k FIELDS 1 f", ttl),
        ];
        script.extend(tail);
        let (session, peer) = fixture(script).await;
        let inspection = session.inspect(0, "k".into()).await.unwrap();
        let review = session.review_entry(&inspection, 0, "new".into()).unwrap();
        let result = session.apply_entry(review).await;
        if success {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(RedisSessionError::Failed(_))));
        }
        drop(session);
        peer.await.unwrap();
    }
}
