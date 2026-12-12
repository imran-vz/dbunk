//! Plan 031 step 4: MySQL session bounds, policy and lifecycle.
use super::rows::{self, CellKind, Collector};
use super::worker::{
    self, authorize, browse_sql, column_order, definition_sql, objects_of, page, pinned_database,
    timed_out, unique_key, validated_sort, BrowseOrder,
};
use super::*;
use crate::backend::{
    DevelopmentConnectionOrganization, DevelopmentEngineConnection, DevelopmentEnvironment,
    DevelopmentMySqlConnection, DevelopmentSafeMode, DevelopmentStorageMode,
};
use crate::safety::policy::AuditDisposition;
use crate::{Environment, MySqlStoredConnection, SafeMode, SshTunnelConfig};

fn stored(environment: Environment, safe_mode: SafeMode, read_only: bool) -> StoredConnection {
    StoredConnection::MySQL(MySqlStoredConnection {
        options: Default::default(),
        id: "mysql".into(),
        name: "Orders".into(),
        database: "orders".into(),
        host: "db.example".into(),
        port: 0,
        user: "app".into(),
        password: "secret".into(),
        role: "read/write".into(),
        environment,
        safe_mode,
        read_only,
        last_activity_at: None,
        organization: Default::default(),
        ssl: true,
        ssh_tunnel: SshTunnelConfig::default(),
    })
}

#[test]
fn values_render_as_text_hex_or_bit_within_the_cell_budget() {
    assert_eq!(rows::cell_kind("VARCHAR"), CellKind::Text);
    assert_eq!(rows::cell_kind("DECIMAL"), CellKind::Text);
    assert_eq!(rows::cell_kind("VARBINARY"), CellKind::Bytes);
    assert_eq!(rows::cell_kind("BIT"), CellKind::Bit);
    assert_eq!(rows::cell_kind("GEOMETRY"), CellKind::Hex);

    // Text protocol values are already formatted by the server.
    assert_eq!(
        rows::render(b"2026-10-04 12:00:00", CellKind::Text, 64),
        ("2026-10-04 12:00:00".into(), false)
    );
    assert_eq!(
        rows::render(b"12.50", CellKind::Text, 64),
        ("12.50".into(), false)
    );
    // Binary columns show printable text as text and anything else as hex.
    assert_eq!(
        rows::render(b"abc", CellKind::Bytes, 64),
        ("abc".into(), false)
    );
    assert_eq!(
        rows::render(&[0x00, 0xff, 0x10], CellKind::Bytes, 64),
        ("0x00ff10".into(), false)
    );
    assert_eq!(
        rows::render(&[0x01, 0x02], CellKind::Bit, 64),
        ("258".into(), false)
    );
    assert_eq!(
        rows::render(&[1], CellKind::Hex, 64),
        ("0x01".into(), false)
    );

    // Clipping respects UTF-8 boundaries and marks the cut.
    let (text, truncated) = rows::render("ééééé".as_bytes(), CellKind::Text, 6);
    assert!(truncated);
    assert!(text.len() <= 6);
    assert_eq!(text, "é…");
    let (text, truncated) = rows::render(&[0xab; 100], CellKind::Hex, 12);
    assert!(truncated);
    assert!(text.len() <= 12, "{text}");
    assert!(text.starts_with("0xabab") && text.ends_with('…'));
}

#[test]
fn collector_keeps_the_last_result_set_and_counts_dropped_rows() {
    let mut collector = Collector::default();
    // `UPDATE …; SELECT …` keeps the select and sums affected rows.
    collector.done(3);
    collector.push_for_test(&["a"], vec![Some("1".into())]);
    collector.done(0);
    collector.push_for_test(&["b", "c"], vec![Some("x".into()), None]);
    collector.push_for_test(&["b", "c"], vec![Some("y".into()), Some("z".into())]);
    collector.done(0);
    let result = collector.finish(5);
    assert_eq!(result.columns, ["b", "c"]);
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0][1], None);
    assert_eq!(result.result_sets, 3);
    assert_eq!(result.rows_affected, 3);
    assert!(!result.truncated);

    let mut collector = Collector::default();
    for index in 0..MYSQL_MAX_ROWS + 25 {
        collector.push_for_test(&["n"], vec![Some(index.to_string())]);
    }
    collector.done(0);
    let result = collector.finish(1);
    assert_eq!(result.rows.len(), MYSQL_MAX_ROWS);
    assert_eq!(result.total_rows, (MYSQL_MAX_ROWS + 25) as u64);
    assert!(result.truncated);

    // The byte budget stops retention before the row budget.
    let mut collector = Collector::default();
    let wide = "x".repeat(MYSQL_MAX_CELL_BYTES);
    for _ in 0..MYSQL_MAX_ROWS {
        collector.push_for_test(&["w"], vec![Some(wide.clone())]);
    }
    let result = collector.finish(1);
    assert_eq!(
        result.rows.len(),
        MYSQL_MAX_RESULT_BYTES / MYSQL_MAX_CELL_BYTES
    );
    assert!(result.truncated);
    assert_eq!(result.total_rows, MYSQL_MAX_ROWS as u64);
}

#[test]
fn browse_pages_read_one_row_ahead_and_order_by_the_primary_key() {
    assert_eq!(
        browse_sql(
            "shop",
            "order`s",
            &["id".into(), "line".into()],
            None,
            50,
            25
        ),
        "SELECT * FROM `shop`.`order``s` ORDER BY `id`, `line` LIMIT 26 OFFSET 50"
    );
    assert_eq!(
        browse_sql("shop", "log", &[], None, 0, 10),
        "SELECT * FROM `shop`.`log` LIMIT 11 OFFSET 0"
    );
    let rows = |count: usize| MySqlResult {
        rows: (0..count).map(|i| vec![Some(i.to_string())]).collect(),
        total_rows: count as u64,
        ..Default::default()
    };
    let full = page(rows(11), 10);
    assert_eq!(full.rows.len(), 10);
    assert!(full.has_more);
    assert!(!full.truncated);
    let last = page(rows(4), 10);
    assert_eq!(last.rows.len(), 4);
    assert!(!last.has_more);
    // A byte-budget cut inside the page stays visible.
    let mut cut = rows(3);
    cut.total_rows = 11;
    let cut = page(cut, 10);
    assert!(cut.has_more && cut.truncated);
    assert!(MYSQL_MAX_PAGE_ROWS < MYSQL_MAX_ROWS as u32);
}

#[test]
fn mysql_sort_uses_the_selected_column_once_then_every_remaining_key_part() {
    let key = ["tenant".into(), "id".into()];
    assert_eq!(
        browse_sql("shop", "order", &key, Some(("amount", true)), 40, 20),
        "SELECT * FROM `shop`.`order` ORDER BY `amount` DESC, `tenant`, `id` LIMIT 21 OFFSET 40"
    );
    assert_eq!(
        browse_sql("shop", "order", &key, Some(("id", false)), 0, 20),
        "SELECT * FROM `shop`.`order` ORDER BY `id` ASC, `tenant` LIMIT 21 OFFSET 0"
    );
    assert_eq!(
        browse_sql(
            "shop",
            "log",
            &[],
            Some(("body", true)),
            500,
            MYSQL_MAX_PAGE_ROWS
        ),
        "SELECT * FROM `shop`.`log` ORDER BY `body` DESC LIMIT 501 OFFSET 500"
    );
}

#[test]
fn mysql_sort_accepts_exact_catalog_names_including_punctuation_but_not_raw_sql() {
    let name = "net`price, id DESC";
    let columns = vec![
        vec![name.into(), "decimal".into(), "".into()],
        vec![
            "hidden".into(),
            "int".into(),
            "DEFAULT_GENERATED INVISIBLE".into(),
        ],
    ];
    let sort = (name.to_string(), true);
    let order = validated_sort(Some(&sort), &columns).unwrap();
    assert_eq!(
        browse_sql("db", "t", &["id".into()], order, 0, 1),
        "SELECT * FROM `db`.`t` ORDER BY `net``price, id DESC` DESC, `id` LIMIT 2 OFFSET 0"
    );
    for bad in ["hidden", "id DESC", "1", "amount; DROP TABLE t", "", "x\0"] {
        assert!(validated_sort(Some(&(bad.to_string(), false)), &columns).is_err());
    }
    assert_eq!(validated_sort(None, &[]).unwrap(), None);
}

#[test]
fn a_byte_cut_on_the_last_page_still_reports_the_dropped_rows_as_more() {
    // 5 rows exist after the offset, the byte budget kept 3: the next page
    // starts after the 3 kept rows, so there is more to read.
    let cut = page(
        MySqlResult {
            rows: (0..3).map(|i| vec![Some(i.to_string())]).collect(),
            total_rows: 5,
            ..Default::default()
        },
        10,
    );
    assert_eq!(cut.rows.len(), 3);
    assert_eq!(cut.total_rows, 5);
    assert!(cut.truncated);
    assert!(cut.has_more);
}

#[test]
fn browse_orders_by_the_first_unique_non_null_key_else_by_every_exact_column() {
    let row = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
    // The primary key comes first from the catalog and wins.
    assert_eq!(
        unique_key(vec![
            row(&["PRIMARY", "id", ""]),
            row(&["PRIMARY", "line", ""]),
            row(&["email", "email", ""]),
        ]),
        Some(vec!["id".to_owned(), "line".to_owned()])
    );
    // Nullable and functional key parts disqualify an index.
    assert_eq!(
        unique_key(vec![
            row(&["a_nullable", "code", "YES"]),
            row(&["b_functional", "", ""]),
            row(&["c_ok", "tenant", ""]),
            row(&["c_ok", "slug", ""]),
        ]),
        Some(vec!["tenant".to_owned(), "slug".to_owned()])
    );
    assert_eq!(unique_key(vec![row(&["u", "x", "YES"])]), None);
    assert_eq!(unique_key(Vec::new()), None);

    assert_eq!(
        column_order(vec![row(&["id", "int"]), row(&["name", "varchar"])]),
        BrowseOrder {
            columns: vec!["id".into(), "name".into()],
            approximate: false
        }
    );
    // Text, blob, JSON and spatial values are left out; the order is then
    // approximate, and with no orderable column at all there is no order.
    assert_eq!(
        column_order(vec![row(&["id", "int"]), row(&["body", "LONGTEXT"])]),
        BrowseOrder {
            columns: vec!["id".into()],
            approximate: true
        }
    );
    assert_eq!(
        column_order(vec![row(&["doc", "json"])]),
        BrowseOrder {
            columns: vec![],
            approximate: true
        }
    );
    assert!(column_order(Vec::new()).approximate);
}

#[test]
fn scripts_always_run_in_the_documents_database_or_the_connection_default() {
    assert_eq!(
        pinned_database(Some("shop".into()), Some("app"), Some("other")),
        Ok(Some("shop".into()))
    );
    // No document database: the connection default is pinned explicitly,
    // whatever another tab selected.
    assert_eq!(
        pinned_database(None, Some("app"), Some("other")),
        Ok(Some("app".into()))
    );
    assert_eq!(
        pinned_database(Some(" ".into()), Some("app"), None),
        Ok(Some("app".into()))
    );
    // Neither: runs only while the session has no database.
    assert_eq!(pinned_database(None, None, None), Ok(None));
    assert!(matches!(
        pinned_database(None, None, Some("other")),
        Err(reason) if reason.contains("`other`")
    ));
}

#[test]
fn an_expired_metadata_request_fails_alone_unless_it_cannot_be_stopped() {
    assert!(matches!(timed_out(Some(Ok(7))), Ok(7)));
    // Interrupted by the kill: a request error, the session stays open.
    assert!(matches!(
        timed_out::<()>(Some(Err(worker::Failure::Request(
            MySqlSessionError::Cancelled
        )))),
        Err(worker::Failure::Request(MySqlSessionError::Database(reason)))
            if reason.contains("still open")
    ));
    // Transport loss stays fatal, and so does a request that never returns.
    assert!(matches!(
        timed_out::<()>(Some(Err(worker::Failure::Fatal("gone".into())))),
        Err(worker::Failure::Fatal(reason)) if reason == "gone"
    ));
    assert!(matches!(
        timed_out::<()>(None),
        Err(worker::Failure::Fatal(_))
    ));
}

#[test]
fn the_tracker_withdraws_queued_requests_and_only_targets_the_running_one() {
    let mut tracker = Tracker::default();
    tracker.enqueue(1);
    tracker.enqueue(2);
    assert_eq!(tracker.cancel(2), Target::Queued);
    assert!(tracker.start(1));
    assert_eq!(tracker.running, Some(1));
    assert_eq!(tracker.cancel(1), Target::Running);
    assert_eq!(tracker.cancel_state, CancelState::Requested);
    // An unknown or finished id targets nothing.
    assert_eq!(tracker.cancel(9), Target::Idle);
    tracker.finish(1);
    assert_eq!(tracker.cancel(1), Target::Idle);
    // The cancelled request is skipped when dequeued and leaves no trace.
    assert!(!tracker.start(2));
    assert_eq!(tracker.running, None);
    assert!(tracker.queued.is_empty());
    // A stale finish never clears another request.
    tracker.enqueue(3);
    assert!(tracker.start(3));
    assert_eq!(tracker.cancel_state, CancelState::Active);
    tracker.finish(1);
    assert_eq!(tracker.running, Some(3));
    // A request refused by a full queue is forgotten.
    tracker.enqueue(4);
    tracker.withdraw(4);
    assert_eq!(tracker.cancel(4), Target::Idle);
}

#[test]
fn only_an_acknowledged_kill_replaces_a_successful_read() {
    use worker::{editor_outcome, Failure};

    let profile = stored(Environment::Development, SafeMode::Inherit, false);
    let (_, _, read) = authorize(&profile, "SELECT SLEEP(20)", false).unwrap();
    assert!(matches!(
        editor_outcome(Ok(()), CancelState::Acknowledged, read),
        Err(Failure::Request(MySqlSessionError::Cancelled))
    ));
    // A completed write must not look safe to retry. A failed side login
    // must not discard rows that finished before a kill could be sent.
    assert!(editor_outcome(Ok(()), CancelState::Acknowledged, false).is_ok());
    assert!(editor_outcome(Ok(()), CancelState::Requested, read).is_ok());
    assert!(matches!(
        editor_outcome(Ok(()), CancelState::Sending, read),
        Err(Failure::Fatal(_))
    ));
}

#[tokio::test]
async fn mysql_error_numbers_distinguish_cancellation_from_session_loss() {
    use sqlx::ConnectOptions;
    use tokio::io::AsyncWriteExt;
    use worker::Failure;

    async fn failure(number: u16) -> Failure {
        // Supply a real ERR packet to SQLx. All three have the same SQLSTATE.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let options = MySqlConnectOptions::new()
            .host("127.0.0.1")
            .port(listener.local_addr().unwrap().port());
        let peer = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut packet = *b"\x0d\0\0\0\xff\0\0#HY000fail";
            packet[5..7].copy_from_slice(&number.to_le_bytes());
            socket.write_all(&packet).await.unwrap();
        };
        let ((), result) = tokio::join!(peer, options.connect());
        Failure::from_sqlx(result.unwrap_err())
    }

    assert!(matches!(
        failure(1317).await,
        Failure::Request(MySqlSessionError::Cancelled)
    ));
    assert!(matches!(failure(4031).await, Failure::Fatal(_)));
    assert!(matches!(
        failure(1205).await,
        Failure::Request(MySqlSessionError::Database(reason))
            if reason.contains("1205") && reason.contains("HY000")
    ));
}

/// Cancelling a queued or finished request never opens a side connection,
/// so no `KILL QUERY` can reach whatever is running.
#[tokio::test]
async fn cancel_kills_only_the_running_request() {
    // Port 1 refuses: any attempt to connect would fail the cancel.
    let options = MySqlConnectOptions::new().host("127.0.0.1").port(1);
    let tracker = Mutex::new(Tracker::default());
    tracker.lock().await.enqueue(1);
    tracker.lock().await.enqueue(2);
    assert!(tracker.lock().await.start(1));
    assert_eq!(
        worker::cancel(&options, 42, &tracker, 2).await,
        Ok(MySqlCancel::Withdrawn)
    );
    assert_eq!(
        worker::cancel(&options, 42, &tracker, 7).await,
        Ok(MySqlCancel::Finished)
    );
    // The running request does need the side connection.
    assert!(worker::cancel(&options, 42, &tracker, 1).await.is_err());
    assert!(worker::cancel(&options, 0, &tracker, 1).await.is_err());
    assert!(!tracker.lock().await.start(2));
}

#[test]
fn definitions_quote_both_names() {
    assert_eq!(
        definition_sql("app", MySqlObjectKind::Trigger, "audit`x"),
        "SHOW CREATE TRIGGER `app`.`audit``x`"
    );
    assert_eq!(
        definition_sql("app", MySqlObjectKind::Function, "f"),
        "SHOW CREATE FUNCTION `app`.`f`"
    );
}

#[test]
fn catalog_rows_split_into_tree_kinds_and_report_truncation() {
    let row = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
    let objects = objects_of(
        "app".into(),
        vec![
            row(&["orders", "BASE TABLE"]),
            row(&["active_orders", "VIEW"]),
            row(&["history", "SYSTEM VERSIONED"]),
            row(&["seq", "SEQUENCE"]),
        ],
        vec![row(&["refresh", "PROCEDURE"]), row(&["total", "FUNCTION"])],
        vec![row(&["nightly"])],
        vec![row(&["orders_bi", "orders"])],
    );
    assert_eq!(objects.tables, ["orders", "history", "seq"]);
    assert_eq!(objects.views, ["active_orders"]);
    assert_eq!(
        objects.routines,
        [
            MySqlRoutine {
                name: "refresh".into(),
                kind: MySqlRoutineKind::Procedure
            },
            MySqlRoutine {
                name: "total".into(),
                kind: MySqlRoutineKind::Function
            }
        ]
    );
    assert_eq!(objects.events, ["nightly"]);
    assert_eq!(objects.triggers[0].table, "orders");
    assert!(!objects.truncated);

    let many = (0..=MYSQL_MAX_CATALOG_ITEMS)
        .map(|i| row(&[&format!("t{i}"), "BASE TABLE"]))
        .collect();
    let objects = objects_of("app".into(), many, vec![], vec![], vec![]);
    assert_eq!(objects.tables.len(), MYSQL_MAX_CATALOG_ITEMS);
    assert!(objects.truncated);
}

#[tokio::test]
async fn connect_options_apply_defaults_and_leave_server_session_settings_alone() {
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    let options = connect_options(&mysql).await.unwrap();
    assert_eq!(options.get_port(), 3306);
    assert_eq!(options.get_host(), "db.example");
    assert_eq!(options.get_database(), Some("orders"));
    assert!(matches!(options.get_ssl_mode(), MySqlSslMode::Preferred));

    mysql.database = " ".into();
    mysql.ssl = false;
    mysql.port = 3307;
    let options = connect_options(&mysql).await.unwrap();
    assert_eq!(options.get_database(), None);
    assert_eq!(options.get_port(), 3307);
    assert!(matches!(options.get_ssl_mode(), MySqlSslMode::Disabled));

    mysql.host = String::new();
    assert!(connect_options(&mysql).await.is_err());
}

#[tokio::test]
async fn clear_password_plugin_requires_verified_server_identity() {
    use crate::MySqlTlsMode::*;
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.options.mysql_clear_password = true;
    for mode in [Disabled, Preferred, Required, VerifyCa] {
        mysql.options.mysql_tls = Some(mode);
        assert!(connect_options(&mysql).await.is_err());
    }
    mysql.options.mysql_tls = Some(VerifyIdentity);
    assert!(connect_options(&mysql).await.is_ok());
    mysql.options.mysql_socket = Some("/tmp/test.sock".into());
    assert!(connect_options(&mysql).await.is_err());
}

#[tokio::test]
async fn legacy_collations_change_expressions_without_changing_the_driver_wire() {
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    for (charset, collation) in [
        (None, Some("LATIN1_SWEDISH_CI")),
        (Some("latin2"), None),
        (Some("cp1251"), Some("cp1251_general_ci")),
        (None, Some("SJIS_JAPANESE_CI")),
        (Some("gb18030"), Some("gb18030_bin")),
    ] {
        mysql.options.mysql_charset = charset.map(str::to_owned);
        mysql.options.mysql_collation = collation.map(str::to_owned);
        let options = connect_options(&mysql).await.unwrap();
        assert_eq!(options.get_charset(), "utf8mb4");
        assert!(options.get_collation().is_none());
    }
    for (charset, collation) in [
        ("latin1", "latin2_general_ci"),
        ("utf16", "utf16_general_ci"),
        ("binary", "binary_bin"),
        ("latin1", "latin1_bin'; SET NAMES latin1; --"),
    ] {
        mysql.options.mysql_charset = Some(charset.into());
        mysql.options.mysql_collation = Some(collation.into());
        assert!(connect_options(&mysql).await.is_err());
    }
}

#[tokio::test]
async fn mysql_socket_and_text_settings_are_checked_before_connecting() {
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.options.mysql_socket = Some("/var/run/mysql.sock".into());
    mysql.options.mysql_collation = Some("UTF8MB3_BIN".into());
    mysql.options.mysql_time_zone = Some("Asia/Kolkata".into());
    let options = connect_options(&mysql).await.unwrap();
    assert_eq!(
        options.get_socket().unwrap().as_path(),
        std::path::Path::new("/var/run/mysql.sock")
    );
    assert_eq!(options.get_charset(), "utf8");
    assert_eq!(options.get_collation(), Some("utf8_bin"));
    mysql.ssh_tunnel.enabled = true;
    assert!(connect_options(&mysql).await.is_err());
    mysql.ssh_tunnel.enabled = false;
    mysql.options.mysql_socket = Some("relative.sock".into());
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.mysql_socket = None;
    mysql.options.mysql_charset = Some("utf8mb4".into());
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.mysql_collation = Some("utf8mb4_bin;".into());
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.mysql_collation = None;
    for bad_zone in ["UTC'", "UTC\\", "UTC; SELECT 1", "UTC\n"] {
        mysql.options.mysql_time_zone = Some(bad_zone.into());
        assert!(connect_options(&mysql).await.is_err());
    }
}

#[tokio::test]
async fn strict_modes_override_legacy_flag_and_refuse_unusable_material() {
    use crate::MySqlTlsMode;
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.ssl = false;
    mysql.options.mysql_tls = Some(MySqlTlsMode::Required);
    assert!(matches!(
        connect_options(&mysql).await.unwrap().get_ssl_mode(),
        MySqlSslMode::Required
    ));
    let path = |name| {
        crate::postgres::tls::testdata(name)
            .to_string_lossy()
            .into_owned()
    };
    mysql.options.ca_path = Some(path("ca.pem"));
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.mysql_tls = Some(MySqlTlsMode::VerifyCa);
    assert!(matches!(
        connect_options(&mysql).await.unwrap().get_ssl_mode(),
        MySqlSslMode::VerifyCa
    ));
    mysql.options.client_cert = Some(path("client.pem"));
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.client_key = Some(path("client-key.pem"));
    mysql.options.mysql_tls = Some(MySqlTlsMode::VerifyIdentity);
    assert!(matches!(
        connect_options(&mysql).await.unwrap().get_ssl_mode(),
        MySqlSslMode::VerifyIdentity
    ));
}

#[test]
fn transport_failures_close_the_session_but_statement_errors_do_not() {
    let io = sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
    assert!(worker::is_fatal(&io));
    assert!(matches!(
        worker::Failure::from_sqlx(io),
        worker::Failure::Fatal(reason) if reason.starts_with("Connection lost")
    ));
    assert!(worker::is_fatal(&sqlx::Error::Protocol(
        "bad packet".into()
    )));
    assert!(worker::is_fatal(&sqlx::Error::WorkerCrashed));
    assert!(!worker::is_fatal(&sqlx::Error::RowNotFound));
    assert!(matches!(
        worker::Failure::from_sqlx(sqlx::Error::RowNotFound),
        worker::Failure::Request(MySqlSessionError::Database(_))
    ));
}

#[test]
fn queries_follow_read_only_and_the_safety_policy() {
    let read_only = stored(Environment::Development, SafeMode::Disabled, true);
    let (_, audit, single_read) = authorize(&read_only, "SELECT * FROM orders", false).unwrap();
    assert_eq!(audit, AuditDisposition::NotRequired);
    assert!(single_read);
    for write in ["UPDATE orders SET paid = 1", "DROP TABLE orders"] {
        assert!(matches!(
            authorize(&read_only, write, true),
            Err(MySqlSessionError::ReadOnly(_))
        ));
    }

    // Production defaults to strict: writes need confirmation, then audit.
    let production = stored(Environment::Production, SafeMode::Inherit, false);
    assert!(authorize(&production, "SELECT 1", false).is_ok());
    assert!(matches!(
        authorize(&production, "INSERT INTO t VALUES (1)", false),
        Err(MySqlSessionError::NeedsConfirmation(statements)) if statements.len() == 1
    ));
    let (_, audit, single_read) = authorize(&production, "INSERT INTO t VALUES (1)", true).unwrap();
    assert_eq!(audit, AuditDisposition::RequiredAfterSuccess);
    assert!(!single_read);

    // Development with no policy runs anything without an audit.
    let development = stored(Environment::Development, SafeMode::Inherit, false);
    let (_, audit, _) = authorize(&development, "DELETE FROM t", false).unwrap();
    assert_eq!(audit, AuditDisposition::NotRequired);
}

#[test]
fn registry_retires_matching_sessions_and_refuses_after_close() {
    let registry = Registry::default();
    let (a, mut a_rx) = watch::channel(false);
    let (b, b_rx) = watch::channel(false);
    let key = registry.register("a", a).unwrap();
    registry.register("b", b).unwrap();
    registry.retire(Some("a"));
    assert!(*a_rx.borrow_and_update());
    assert!(!*b_rx.borrow());
    registry.remove(key);
    assert_eq!(registry.len(), 1);
    registry.close();
    assert!(*b_rx.borrow());
    let (c, _) = watch::channel(false);
    assert!(registry.register("c", c).is_none());
}

/// Live requests that are never cancelled share one id.
const ANY: MySqlRequestId = MySqlRequestId(0);

fn mysql_form(host: &str, port: u16) -> DevelopmentMySqlConnection {
    DevelopmentMySqlConnection {
        options: Default::default(),
        name: "Local MySQL".into(),
        host: host.into(),
        port,
        database: String::new(),
        user: "root".into(),
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Inherit,
        read_only: false,
        ssl: false,
        ssh_tunnel: None,
    }
}

/// Re-runs the named test in a child process: native profiles are one per
/// process.
fn in_child(name: &str, case: &str) -> bool {
    if std::env::var_os(case).is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("backend::mysql_sessions::tests::{name}"),
            "--nocapture",
            "--include-ignored",
        ])
        .env(case, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// Open is one attempt: unknown, non-MySQL and unreachable connections fail
/// without leaving a registered session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_refuses_unknown_and_non_mysql_records_and_reports_refused_sockets() {
    if in_child(
        "open_refuses_unknown_and_non_mysql_records_and_reports_refused_sockets",
        "DBUNK_MYSQL_SESSION_OPEN_TEST",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let backend = Backend::create_native_profile(&root.join("general"))
        .await
        .unwrap();
    backend
        .configure_development_credentials(DevelopmentStorageMode::PlainSqlite, None)
        .await
        .unwrap();
    assert!(matches!(
        backend.open_mysql_session("missing".into()).await,
        Err(MySqlSessionError::Unavailable(_))
    ));

    let file = root.join("app.sqlite");
    std::fs::write(&file, []).unwrap();
    let sqlite = backend
        .save_development_engine_connection(
            None,
            DevelopmentEngineConnection::SQLite(crate::backend::DevelopmentSqliteConnection {
                options: Default::default(),
                name: "File".into(),
                path: file.to_str().unwrap().into(),
                environment: DevelopmentEnvironment::Development,
                safe_mode: DevelopmentSafeMode::Inherit,
                read_only: false,
            }),
            String::new(),
            DevelopmentConnectionOrganization::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        backend.open_mysql_session(sqlite.id).await.err(),
        Some(MySqlSessionError::Unavailable(
            "Connection is not a MySQL connection".into()
        ))
    );

    // Port 1 on loopback refuses immediately.
    let refused = backend
        .save_development_engine_connection(
            None,
            DevelopmentEngineConnection::MySQL(mysql_form("127.0.0.1", 1)),
            "pw".into(),
            DevelopmentConnectionOrganization::default(),
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    match backend.open_mysql_session(refused.id).await {
        Err(MySqlSessionError::Unavailable(reason)) => {
            assert!(reason.contains("refused"), "{reason}");
            assert!(!reason.contains("pw"));
        }
        other => panic!("unexpected {:?}", other.map(|_| ())),
    }
    assert!(started.elapsed() < CONNECT_TIMEOUT);
    assert_eq!(backend.0.mysql.len(), 0);
    backend.shutdown().await.unwrap();
}

/// Live check against a disposable server: set `DBUNK_MYSQL_LIVE` to
/// `host:port:password` for a root account (for example a throwaway
/// `mysql:8` container). Exercises the tree, documents, cancel, explicit
/// disconnect and a server-side kill without any reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs DBUNK_MYSQL_LIVE"]
async fn live_session_tree_documents_cancel_and_failures() {
    let Some(target) = std::env::var("DBUNK_MYSQL_LIVE").ok() else {
        return;
    };
    if in_child(
        "live_session_tree_documents_cancel_and_failures",
        "DBUNK_MYSQL_SESSION_LIVE_TEST",
    ) {
        return;
    }
    let mut parts = target.splitn(3, ':');
    let host = parts.next().unwrap().to_owned();
    let port: u16 = parts.next().unwrap().parse().unwrap();
    let password = parts.next().unwrap_or_default().to_owned();

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let backend = Backend::create_native_profile(&root.join("general"))
        .await
        .unwrap();
    backend
        .configure_development_credentials(DevelopmentStorageMode::PlainSqlite, None)
        .await
        .unwrap();
    let saved = backend
        .save_development_engine_connection(
            None,
            DevelopmentEngineConnection::MySQL(mysql_form(&host, port)),
            password,
            DevelopmentConnectionOrganization::default(),
        )
        .await
        .unwrap();
    let session = backend.open_mysql_session(saved.id.clone()).await.unwrap();
    assert_eq!(session.status(), MySqlSessionStatus::Open);
    assert!(!session.server().version.is_empty());

    let setup = "DROP DATABASE IF EXISTS dbunk_live; CREATE DATABASE dbunk_live; \
        USE dbunk_live; \
        CREATE TABLE orders (id INT PRIMARY KEY, total DECIMAL(10,2), placed DATETIME, \
          note VARCHAR(20) NULL, raw VARBINARY(4), flags BIT(4)); \
        INSERT INTO orders VALUES (2, 12.50, '2026-10-04 12:00:00', NULL, 0x00ff, b'1010'), \
          (1, 3.00, '2026-10-03 08:30:00', 'first', 'ab', b'0001'); \
        CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 10; \
        CREATE PROCEDURE refresh() SELECT 1; \
        CREATE FUNCTION answer() RETURNS INT DETERMINISTIC RETURN 42; \
        CREATE TRIGGER orders_bi BEFORE INSERT ON orders FOR EACH ROW SET NEW.note = NEW.note; \
        CREATE EVENT nightly ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1";
    let result = session.query(setup.into(), None, false, ANY).await.unwrap();
    assert!(result.result_sets >= 10, "{result:?}");
    // The script's `USE` is reported, and a tab with no database cannot run
    // in the database another script left selected.
    assert_eq!(result.database.as_deref(), Some("dbunk_live"));
    assert!(matches!(
        session.query("SELECT 1".into(), None, false, ANY).await,
        Err(MySqlSessionError::Database(reason)) if reason.contains("dbunk_live")
    ));

    let (databases, _) = session.databases().await.unwrap();
    assert!(databases.contains(&"dbunk_live".to_owned()));
    let objects = session.objects("dbunk_live".into()).await.unwrap();
    assert_eq!(objects.tables, ["orders"]);
    assert_eq!(objects.views, ["big_orders"]);
    assert_eq!(objects.routines.len(), 2);
    assert_eq!(objects.events, ["nightly"]);
    assert_eq!(objects.triggers[0].name, "orders_bi");

    // Values keep their server formatting; NULL stays distinct.
    let result = session
        .query(
            "SELECT id, total, placed, note, raw, flags FROM orders ORDER BY id".into(),
            Some("dbunk_live".into()),
            false,
            ANY,
        )
        .await
        .unwrap();
    assert_eq!(
        result.columns,
        ["id", "total", "placed", "note", "raw", "flags"]
    );
    assert_eq!(
        result.rows[1],
        [
            Some("2".into()),
            Some("12.50".into()),
            Some("2026-10-04 12:00:00".into()),
            None,
            Some("0x00ff".into()),
            Some("10".into())
        ]
    );
    let empty = session
        .query(
            "SELECT id FROM orders WHERE id < 0".into(),
            Some("dbunk_live".into()),
            false,
            ANY,
        )
        .await
        .unwrap();
    assert_eq!(empty.columns, ["id"]);
    assert!(empty.rows.is_empty());

    // A statement error keeps the session.
    assert!(matches!(
        session
            .query("SELEC 1".into(), Some("dbunk_live".into()), false, ANY)
            .await,
        Err(MySqlSessionError::Database(_))
    ));

    let first = session
        .browse("dbunk_live".into(), "orders".into(), 0, 1, ANY)
        .await
        .unwrap();
    assert_eq!(first.rows[0][0].as_deref(), Some("1"));
    assert!(first.has_more);
    let second = session
        .browse("dbunk_live".into(), "orders".into(), 1, 1, ANY)
        .await
        .unwrap();
    assert_eq!(second.rows[0][0].as_deref(), Some("2"));
    assert!(!second.has_more);

    let epoch = session.data_epoch();
    let (sink, mut input) = crate::backend::table_stream::channel(Default::default());
    session
        .export_table(
            session.request_id(),
            "dbunk_live".into(),
            "orders".into(),
            sink,
        )
        .await
        .unwrap();
    let mut batch = input.recv().await.unwrap();
    assert!(input.recv().await.is_none());
    assert_eq!(batch.columns, result.columns);
    batch.rows.sort_by(|a, b| a[0].cmp(&b[0]));
    assert_eq!(batch.rows.len(), 2);
    // Even printable VARBINARY must stay bytes. VARCHAR, BIT, DECIMAL
    // and SQL NULL retain the values from the text protocol.
    assert_eq!(batch.rows[0][4].as_deref(), Some("0x6162"));
    assert_eq!(batch.rows[0][3].as_deref(), Some("first"));
    assert_eq!(batch.rows[1], result.rows[1]);
    assert_eq!(session.data_epoch(), epoch);
    for (offset, expected) in [(0, "2"), (1, "1")] {
        let sorted = session
            .browse_sorted(
                "dbunk_live".into(),
                "orders".into(),
                offset,
                1,
                Some(("total".into(), true)),
                session.request_id(),
            )
            .await
            .unwrap();
        assert_eq!(sorted.rows[0][0].as_deref(), Some(expected));
        assert_eq!(sorted.has_more, offset == 0);
        assert!(!sorted.approximate);
        assert_eq!(session.data_epoch(), epoch);
    }

    let structure = session
        .structure("dbunk_live".into(), "orders".into())
        .await
        .unwrap();
    assert_eq!(structure.primary_key, ["id"]);
    assert_eq!(structure.columns.len(), 6);
    // MySQL 8.4 sends TEXT catalog values as BLOBs; they must read as text,
    // not hex.
    let total = structure
        .columns
        .iter()
        .find(|column| column.name == "total")
        .unwrap();
    assert_eq!(total.data_type, "decimal(10,2)");
    let note = structure
        .columns
        .iter()
        .find(|column| column.name == "note")
        .unwrap();
    assert_eq!(note.data_type, "varchar(20)");
    let view = session
        .definition(
            "dbunk_live".into(),
            MySqlObjectKind::View,
            "big_orders".into(),
        )
        .await
        .unwrap();
    assert!(view.contains("big_orders"), "{view}");
    let trigger = session
        .definition(
            "dbunk_live".into(),
            MySqlObjectKind::Trigger,
            "orders_bi".into(),
        )
        .await
        .unwrap();
    assert!(trigger.contains("BEFORE INSERT"), "{trigger}");

    // Cancel targets one request: a queued one is withdrawn and never runs,
    // the running one is interrupted, and the session survives.
    let live = Some("dbunk_live".to_owned());
    let sleeping = session.request_id();
    let running = {
        let (session, live) = (session.clone(), live.clone());
        tokio::spawn(async move {
            session
                .query("SELECT SLEEP(20)".into(), live, false, sleeping)
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let queued_id = session.request_id();
    let queued = {
        let (session, live) = (session.clone(), live.clone());
        tokio::spawn(async move {
            session
                .query(
                    "INSERT INTO orders VALUES (3, 1, NOW(), NULL, NULL, NULL)".into(),
                    live,
                    false,
                    queued_id,
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        backend.cancel_mysql_query(&session, queued_id).await,
        Ok(MySqlCancel::Withdrawn)
    );
    assert_eq!(
        backend.cancel_mysql_query(&session, sleeping).await,
        Ok(MySqlCancel::Interrupted)
    );
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), running)
        .await
        .expect("cancel returned promptly")
        .unwrap();
    assert_eq!(cancelled, Err(MySqlSessionError::Cancelled));
    assert_eq!(queued.await.unwrap(), Err(MySqlSessionError::Cancelled));
    // A finished request is never killed again.
    assert_eq!(
        backend.cancel_mysql_query(&session, sleeping).await,
        Ok(MySqlCancel::Finished)
    );
    let count = session
        .query("SELECT COUNT(*) FROM orders".into(), live, false, ANY)
        .await
        .unwrap();
    assert_eq!(
        count.rows[0][0].as_deref(),
        Some("2"),
        "withdrawn insert ran"
    );

    // Explicit disconnect retires the session: closed, no failure.
    backend
        .disconnect_development_connection(saved.id.clone())
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), session.closed())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        session.query("SELECT 1".into(), None, false, ANY).await,
        Err(MySqlSessionError::Closed(None))
    );

    // A server-side kill fails the next request and closes for good.
    let session = backend.open_mysql_session(saved.id.clone()).await.unwrap();
    let observer = backend.open_mysql_session(saved.id.clone()).await.unwrap();
    let thread = session.0.cancel.1;
    observer
        .query(format!("KILL CONNECTION {thread}"), None, false, ANY)
        .await
        .unwrap();
    match session.query("SELECT 1".into(), None, false, ANY).await {
        Err(MySqlSessionError::Closed(Some(_))) => {}
        other => panic!("expected a closed session, got {other:?}"),
    }
    assert!(matches!(
        session.status(),
        MySqlSessionStatus::Closed(Some(_))
    ));
    assert!(matches!(
        session.query("SELECT 1".into(), None, false, ANY).await,
        Err(MySqlSessionError::Closed(Some(_)))
    ));
    observer
        .query("DROP DATABASE dbunk_live".into(), None, false, ANY)
        .await
        .unwrap();
    backend.shutdown().await.unwrap();
    assert_eq!(observer.closed().await, None);
    assert_eq!(backend.0.mysql.len(), 0);
}

#[test]
fn alternate_hosts_validate_addresses_and_reject_ambiguous_routes() {
    use crate::dispatch::transport::{mysql_hosts, mysql_mode};

    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.port = 4406;
    mysql.options.mysql_hosts = Some("db2, db3:3306, [::1]:4407, ::2, db2".into());
    assert_eq!(
        mysql_hosts(&mysql).unwrap(),
        [
            ("db.example", 4406),
            ("db2", 4406),
            ("db3", 3306),
            ("::1", 4407),
            ("::2", 4406)
        ]
    );
    mysql.ssh_tunnel.enabled = true;
    assert!(mysql_mode(&mysql).is_err());
    mysql.ssh_tunnel.enabled = false;
    mysql.options.mysql_socket = Some("/tmp/mysql.sock".into());
    assert!(mysql_mode(&mysql).is_err());
    mysql.options.mysql_socket = None;
    for invalid in [
        "db2,,db3",
        "db:0",
        "db:65536",
        "mysql://db",
        "user@db",
        "db/a",
        "a,b,c,d,e,f,g,h,i",
    ] {
        mysql.options.mysql_hosts = Some(invalid.into());
        assert!(mysql_mode(&mysql).is_err(), "{invalid}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_keeps_the_remote_identity_and_removes_the_private_socket() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixStream};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.host = "127.0.0.1".into();
    mysql.port = listener.local_addr().unwrap().port();
    mysql.ssh_tunnel.enabled = true;
    mysql.options.tunnel_server_name = Some("original.example".into());
    mysql.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyIdentity);
    let prepared = routing::select(
        &mysql,
        Duration::from_secs(6),
        None,
        |prepared| async move { Ok(Some(prepared)) },
    )
    .await
    .unwrap();
    assert_eq!(prepared.options.get_host(), "original.example");
    assert!(matches!(
        prepared.options.get_ssl_mode(),
        MySqlSslMode::VerifyIdentity
    ));
    let socket = prepared.options.get_socket().unwrap().clone();
    let parent = socket.parent().unwrap();
    assert_eq!(
        parent.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        prepared.resolved.options.mysql_socket.as_deref(),
        socket.to_str()
    );
    assert_eq!(prepared.resolved.host, "original.example");

    // No database protocol: synthetic peers exercise both the initial stream
    // and a second connection for metadata or cancellation.
    tokio::time::timeout(Duration::from_secs(3), async {
        for byte in [42, 56] {
            let mut local = UnixStream::connect(&socket).await.unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            peer.write_u8(byte).await.unwrap();
            assert_eq!(local.read_u8().await.unwrap(), byte);
            local.write_u8(byte + 1).await.unwrap();
            assert_eq!(peer.read_u8().await.unwrap(), byte + 1);
        }
    })
    .await
    .unwrap();
    drop(prepared);
    assert!(!parent.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn tcp_failure_can_select_a_replica_without_overriding_the_tls_name() {
    use tokio::net::{TcpListener, TcpSocket};
    let unused = TcpSocket::new_v4().unwrap();
    unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let secondary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = secondary.local_addr().unwrap();
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.host = "127.0.0.1".into();
    mysql.port = unused.local_addr().unwrap().port();
    mysql.options.mysql_hosts = Some(address.to_string());
    mysql.options.server_name = Some("cluster.example".into());
    mysql.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyIdentity);
    let prepared = routing::select(
        &mysql,
        Duration::from_secs(6),
        None,
        |prepared| async move { Ok(Some(prepared)) },
    )
    .await
    .unwrap();
    assert_eq!(prepared.selected_peer, Some(address));
    assert_eq!(prepared.options.get_host(), "cluster.example");
    assert_eq!(prepared.options.get_port(), address.port());
    assert!(prepared.resolved.options.mysql_hosts.is_none());
}

#[tokio::test]
async fn target_selection_never_bypasses_unsupported_routes() {
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    for (balance, target) in [
        (true, None),
        (false, Some("read-only")),
        (false, Some("read-write")),
    ] {
        mysql.options.mysql_balance_hosts = balance;
        mysql.options.mysql_target = target.map(str::to_owned);
        mysql.ssh_tunnel.enabled = true;
        assert!(connect_options(&mysql).await.is_err());
        mysql.ssh_tunnel.enabled = false;
        mysql.options.mysql_socket = Some("/tmp/mysql.sock".into());
        assert!(connect_options(&mysql).await.is_err());
        mysql.options.mysql_socket = None;
    }
    mysql.options.mysql_target = Some("primary".into());
    assert!(connect_options(&mysql).await.is_err());
    mysql.options.mysql_target = Some("any".into());
    assert!(connect_options(&mysql).await.is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn selected_host_supplies_the_tls_identity_and_side_connections_stay_pinned() {
    use tokio::net::TcpListener;
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.host = "127.0.0.1".into();
    mysql.port = first.local_addr().unwrap().port();
    let port = next.local_addr().unwrap().port();
    mysql.options.mysql_hosts = Some(format!("localhost:{port}"));
    mysql.options.mysql_target = Some("read-write".into());
    mysql.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyIdentity);
    let prepared = routing::select(
        &mysql,
        Duration::from_secs(3),
        None,
        |candidate| async move {
            assert!(matches!(
                candidate.options.get_ssl_mode(),
                MySqlSslMode::VerifyIdentity
            ));
            Ok((candidate.options.get_port() == port).then_some(candidate))
        },
    )
    .await
    .unwrap();
    assert_eq!(prepared.selected_peer, Some(next.local_addr().unwrap()));
    assert_eq!(prepared.options.get_host(), "localhost");
    assert_eq!(prepared.resolved.host, "localhost");
    assert!(prepared.resolved.options.mysql_target.is_none());
    assert!(prepared.resolved.options.mysql_hosts.is_none());
    assert!(prepared.resolved.options.mysql_socket.is_some());
    assert_eq!(mysql.options.mysql_target.as_deref(), Some("read-write"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_login_or_unreadable_role_cannot_try_the_next_endpoint() {
    use tokio::net::TcpListener;
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    mysql.host = "127.0.0.1".into();
    mysql.port = first.local_addr().unwrap().port();
    mysql.options.mysql_hosts = Some(next.local_addr().unwrap().to_string());
    mysql.options.mysql_target = Some("read-write".into());
    for error in [
        "access denied",
        "TLS handshake failed",
        "incomplete role check",
    ] {
        let result = routing::select(
            &mysql,
            Duration::from_secs(2),
            None,
            |candidate| async move {
                assert_eq!(candidate.options.get_host(), "127.0.0.1");
                Err::<Option<()>, _>(error.to_owned())
            },
        )
        .await;
        assert_eq!(result.unwrap_err(), error);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), next.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn seed_routing_refuses_a_different_address_without_dialling_it() {
    let StoredConnection::MySQL(mut mysql) =
        stored(Environment::Development, SafeMode::Inherit, false)
    else {
        unreachable!()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    mysql.host = "127.0.0.1".into();
    mysql.port = listener.local_addr().unwrap().port();
    mysql.options.mysql_balance_hosts = true;
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let result = routing::select(
        &mysql,
        Duration::from_secs(1),
        Some(other.local_addr().unwrap()),
        |_| async { Ok(Some(())) },
    )
    .await;
    assert!(result.is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cleartext_greeting_cannot_bypass_explicit_login_policy() {
    use sqlx::mysql::{MySqlConnectOptions, MySqlSslMode};
    use sqlx::ConnectOptions;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let options = MySqlConnectOptions::new()
        .host("127.0.0.1")
        .port(listener.local_addr().unwrap().port())
        .ssl_mode(MySqlSslMode::Disabled)
        .username("test")
        .password("placeholder");
    let peer = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let greeting = b"\n8.0.36\0\x01\0\0\0abcdefgh\0\xff\xf7\x2d\x02\0\xff\xc7\x15\0\0\0\0\0\0\0\0\0\0ijklmnopqrst\0mysql_clear_password\0";
        stream
            .write_all(&(greeting.len() as u32).to_le_bytes())
            .await
            .unwrap();
        stream.write_all(greeting).await.unwrap();
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    };
    let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(peer, options.connect())
    })
    .await
    .unwrap();
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("mysql_cleartext_plugin disabled"));
}
