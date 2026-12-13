use super::*;
use crate::safety::policy::resolve_policy;
use crate::{ConnectionPolicy, Environment, SafeMode};

const DEADLINE: Duration = Duration::from_secs(5);

fn policy(environment: Environment, safe_mode: SafeMode, read_only: bool) -> ResolvedSafetyPolicy {
    resolve_policy(ConnectionPolicy {
        environment,
        safe_mode,
        read_only,
    })
}

async fn fixture(dir: &tempfile::TempDir) -> String {
    let path = dir.path().join("app.db");
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'anon');
         CREATE TABLE books (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             author_id INTEGER REFERENCES authors(id) ON DELETE CASCADE,
             title TEXT,
             price REAL,
             cover BLOB,
             UNIQUE (author_id, title)
         );
         CREATE INDEX books_title ON books (title);
         CREATE INDEX books_lower ON books (lower(title));
         CREATE VIEW cheap AS SELECT title FROM books WHERE price < 10;
         CREATE TRIGGER books_touch AFTER UPDATE ON books BEGIN SELECT 1; END;
         CREATE TABLE \"odd \"\"name\" (v TEXT);
         INSERT INTO authors (id, name) VALUES (1, 'Ann'), (2, 'Bo');
         INSERT INTO books (author_id, title, price, cover) VALUES
             (1, 'NULL', 3.0, x'00FF'),
             (1, NULL, 12.5, NULL),
             (2, 'Gamma', 7.25, NULL);
         INSERT INTO \"odd \"\"name\" VALUES ('x');",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    connection.close().await.unwrap();
    path.to_string_lossy().into_owned()
}

fn config(path: &str, policy: ResolvedSafetyPolicy) -> SqliteSessionConfig {
    SqliteSessionConfig {
        connection_id: "sqlite-test".into(),
        path: path.into(),
        read_only: policy.read_only,
        policy,
        audit: None,
    }
}

async fn open(path: &str) -> SqliteSession {
    SqliteSession::open(config(
        path,
        policy(Environment::Development, SafeMode::Inherit, false),
    ))
    .await
    .unwrap()
}

async fn run(session: &SqliteSession, sql: &str) -> SqliteExecution {
    session
        .execute(session.ticket(), sql.into(), false)
        .await
        .unwrap()
}

fn completed(execution: SqliteExecution) -> (Vec<SqliteResultSet>, u64) {
    match execution {
        SqliteExecution::Completed {
            sets,
            rows_affected,
            ..
        } => (sets, rows_affected),
        other => panic!("expected completion, got {other:?}"),
    }
}

/// A statement that keeps the VM busy until interrupted.
const ENDLESS: &str = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) \
                       SELECT count(*) FROM n";

#[tokio::test]
async fn memory_databases_are_session_private_and_have_no_disk_filename() {
    let a = open(":memory:").await;
    let b = open(":memory:").await;
    completed(run(&a, "CREATE TABLE scratch(n INTEGER)").await);
    let (sets, _) = completed(run(&a, "PRAGMA database_list").await);
    assert_eq!(sets[0].rows[0][2].as_deref(), Some(""));
    assert_eq!(
        a.objects(a.ticket()).await.unwrap().databases[0].tables[0].name,
        "scratch"
    );
    assert!(b.objects(b.ticket()).await.unwrap().databases[0]
        .tables
        .is_empty());
}

#[tokio::test]
async fn objects_list_main_and_attached_databases_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let other = dir.path().join("other.db");
    let session = open(&path).await;
    // The session opened without SQLITE_OPEN_CREATE, so ATTACH cannot
    // create a database file either.
    assert!(session
        .execute(
            session.ticket(),
            format!("ATTACH DATABASE '{}' AS extra", other.display()),
            false,
        )
        .await
        .is_err());
    assert!(!other.exists());
    std::fs::File::create(&other).unwrap();
    completed(
        run(
            &session,
            &format!(
                "ATTACH DATABASE '{}' AS extra; CREATE TABLE extra.notes (body TEXT);",
                other.display()
            ),
        )
        .await,
    );
    let objects = session.objects(session.ticket()).await.unwrap();
    let names: Vec<&str> = objects.databases.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["main", "extra"]);
    let main = &objects.databases[0];
    let tables: Vec<&str> = main.tables.iter().map(|o| o.name.as_str()).collect();
    // sqlite_sequence (AUTOINCREMENT) and autoindexes are SQLite's own.
    assert_eq!(tables, ["authors", "books", "odd \"name"]);
    assert_eq!(main.views[0].name, "cheap");
    let indexes: Vec<(&str, &str)> = main
        .indexes
        .iter()
        .map(|o| (o.name.as_str(), o.table.as_str()))
        .collect();
    assert_eq!(
        indexes,
        [("books_lower", "books"), ("books_title", "books")]
    );
    assert_eq!(main.triggers[0].name, "books_touch");
    assert_eq!(main.triggers[0].table, "books");
    assert!(main.file.ends_with("app.db"));
    assert_eq!(objects.databases[1].tables[0].name, "notes");
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn execute_keeps_null_distinct_from_text_and_reports_each_result_set() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let (sets, affected) = completed(
        run(
            &session,
            "SELECT title, price, cover FROM books ORDER BY id; \
             UPDATE books SET price = price + 1 WHERE author_id = 1; \
             SELECT count(*) AS n FROM authors;",
        )
        .await,
    );
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0].columns, ["title", "price", "cover"]);
    assert_eq!(
        sets[0].rows[0],
        [
            Some("NULL".into()),
            Some("3.0".into()),
            Some("x'00FF'".into())
        ]
    );
    assert_eq!(sets[0].rows[1], [None, Some("12.5".into()), None]);
    assert_eq!(sets[1].rows, [[Some("2".to_string())]]);
    // The trailing SELECT does not repeat the UPDATE's count.
    assert_eq!(affected, 2);
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn execute_bounds_rows_but_still_runs_every_statement() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let total = SQLITE_MAX_ROWS_PER_SET as u64 + 25;
    let (sets, affected) = completed(
        run(
            &session,
            &format!(
                "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT {total}) \
                 SELECT x FROM n; INSERT INTO authors (name) VALUES ('after');"
            ),
        )
        .await,
    );
    assert_eq!(sets[0].rows.len(), SQLITE_MAX_ROWS_PER_SET);
    assert_eq!(sets[0].row_count, total);
    assert_eq!(sets[0].omitted_rows, 25);
    assert_eq!(affected, 1);
    let (sets, _) = completed(run(&session, "SELECT count(*) FROM authors").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("3"));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn long_text_cells_are_cut_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let (sets, _) = completed(
        run(
            &session,
            &format!(
                "SELECT replace(hex(zeroblob({})), '00', 'é') AS t",
                SQLITE_MAX_CELL_BYTES
            ),
        )
        .await,
    );
    let text = sets[0].rows[0][0].as_ref().unwrap();
    assert!(text.len() <= SQLITE_MAX_CELL_BYTES);
    assert!(text.chars().all(|c| c == 'é'));
    assert_eq!(sets[0].truncated_cells, 1);
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn empty_read_still_names_its_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let (sets, _) = completed(run(&session, "SELECT id, name FROM authors WHERE 0").await);
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].columns, ["id", "name"]);
    assert!(sets[0].rows.is_empty());
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn sql_errors_are_reported_and_the_session_stays_usable() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let error = session
        .execute(session.ticket(), "SELECT * FROM missing".into(), false)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        SqliteSessionError::Failed("no such table: missing".into())
    );
    let (sets, _) = completed(run(&session, "SELECT 1").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("1"));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn strict_policy_requires_confirmation_before_any_write_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = SqliteSession::open(config(
        &path,
        policy(Environment::Production, SafeMode::Inherit, false),
    ))
    .await
    .unwrap();
    let sql = "SELECT 1; UPDATE authors SET name = 'Bee' WHERE id = 2;";
    let refused = session
        .execute(session.ticket(), sql.into(), false)
        .await
        .unwrap();
    assert!(matches!(
        refused,
        SqliteExecution::NeedsConfirmation { ref statements } if statements.len() == 2
    ));
    let (sets, _) = completed(run(&session, "SELECT name FROM authors WHERE id = 2").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("Bo"), "nothing ran");
    let (_, affected) = completed(
        session
            .execute(session.ticket(), sql.into(), true)
            .await
            .unwrap(),
    );
    assert_eq!(affected, 1);
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn read_only_connections_block_writes_and_open_the_file_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = SqliteSession::open(config(
        &path,
        policy(Environment::Development, SafeMode::Disabled, true),
    ))
    .await
    .unwrap();
    assert!(session.info().read_only);
    let refused = session
        .execute(session.ticket(), "DELETE FROM authors".into(), true)
        .await
        .unwrap();
    assert!(matches!(refused, SqliteExecution::Blocked { .. }));
    let (sets, _) = completed(run(&session, "SELECT count(*) FROM authors").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("2"));
    session.close(DEADLINE).await.unwrap();
    // The engine refuses writes too, independent of the classifier.
    let mut engine_only = config(
        &path,
        policy(Environment::Development, SafeMode::Disabled, false),
    );
    engine_only.read_only = true;
    let session = SqliteSession::open(engine_only).await.unwrap();
    let error = session
        .execute(session.ticket(), "DELETE FROM authors".into(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, SqliteSessionError::Failed(message) if message.contains("readonly")),
        "{error:?}"
    );
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn browse_pages_in_natural_order_and_quotes_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let first = session
        .browse(session.ticket(), "main".into(), "books".into(), 0, 2)
        .await
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.set.rows.len(), 2);
    assert_eq!(first.set.omitted_rows, 0);
    assert_eq!(first.set.rows[0][0].as_deref(), Some("1"));
    let second = session
        .browse(session.ticket(), "main".into(), "books".into(), 2, 2)
        .await
        .unwrap();
    assert!(!second.has_more);
    assert_eq!(second.set.rows.len(), 1);
    assert_eq!(second.set.rows[0][0].as_deref(), Some("3"));
    let odd = session
        .browse(session.ticket(), "main".into(), "odd \"name".into(), 0, 50)
        .await
        .unwrap();
    assert_eq!(odd.set.rows, [[Some("x".to_string())]]);
    let empty = session
        .browse(session.ticket(), "main".into(), "books".into(), 100, 50)
        .await
        .unwrap();
    assert!(empty.set.rows.is_empty());
    assert_eq!(empty.set.columns[0], "id");
    let injected = session
        .browse(
            session.ticket(),
            "main".into(),
            "books\"; DROP TABLE authors; --".into(),
            0,
            50,
        )
        .await;
    assert!(injected.is_err());
    let (sets, _) = completed(run(&session, "SELECT count(*) FROM authors").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("2"));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn structure_reports_columns_keys_indexes_and_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let books = session
        .structure(session.ticket(), "main".into(), "books".into())
        .await
        .unwrap();
    assert_eq!(books.kind, "table");
    assert!(books
        .definition
        .as_deref()
        .unwrap()
        .starts_with("CREATE TABLE books"));
    let id = &books.columns[0];
    assert_eq!((id.name.as_str(), id.primary_key), ("id", 1));
    assert_eq!(books.columns[3].declared_type, "REAL");
    let lower = books
        .indexes
        .iter()
        .find(|index| index.name == "books_lower")
        .unwrap();
    assert_eq!(lower.columns, ["<expression>"]);
    assert!(books.indexes.iter().any(|index| index.unique
        && index.origin == "u"
        && index.columns == ["author_id", "title"]));
    assert_eq!(books.foreign_keys.len(), 1);
    assert_eq!(books.foreign_keys[0].table, "authors");
    assert_eq!(books.foreign_keys[0].columns, ["author_id"]);
    assert_eq!(books.foreign_keys[0].on_delete, "CASCADE");
    assert_eq!(books.triggers[0].name, "books_touch");
    let authors = session
        .structure(session.ticket(), "main".into(), "authors".into())
        .await
        .unwrap();
    assert!(authors.columns[1].not_null);
    assert_eq!(authors.columns[1].default_value.as_deref(), Some("'anon'"));
    let view = session
        .structure(session.ticket(), "main".into(), "cheap".into())
        .await
        .unwrap();
    assert_eq!(view.kind, "view");
    assert_eq!(view.columns[0].name, "title");
    let missing = session
        .structure(session.ticket(), "main".into(), "gone".into())
        .await;
    assert!(matches!(missing, Err(SqliteSessionError::Failed(_))));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn cancel_interrupts_only_the_named_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = Arc::new(open(&path).await);
    let ticket = session.ticket();
    let running = {
        let session = session.clone();
        tokio::spawn(async move { session.execute(ticket, ENDLESS.into(), false).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Issued but never submitted: tickets are process-wide, so cancelling a
    // made-up number could hit a parallel test's request.
    let unrelated = session.ticket();
    session.cancel(unrelated);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !running.is_finished(),
        "an unrelated cancel must not interrupt"
    );
    session.cancel(ticket);
    let result = tokio::time::timeout(DEADLINE, running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, Err(SqliteSessionError::Cancelled));
    let (sets, _) = completed(run(&session, "SELECT 2").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("2"));
    session.close(DEADLINE).await.unwrap();
}

async fn author_count(session: &SqliteSession) -> Option<String> {
    let (sets, _) = completed(run(session, "SELECT count(*) FROM authors").await);
    sets[0].rows[0][0].clone()
}

#[tokio::test]
async fn a_request_stopped_while_queued_never_runs_even_after_later_cancels() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = Arc::new(open(&path).await);
    let blocker = session.ticket();
    let running = {
        let session = session.clone();
        tokio::spawn(async move { session.execute(blocker, ENDLESS.into(), false).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let insert = session.ticket();
    let queued = {
        let session = session.clone();
        tokio::spawn(async move {
            session
                .execute(
                    insert,
                    "INSERT INTO authors (name) VALUES ('queued')".into(),
                    false,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    session.cancel(insert);
    // A later request and its own cancel must not revive the stopped one
    // (a single shared cancel slot used to be overwritten here).
    let later = session.ticket();
    let tree = {
        let session = session.clone();
        tokio::spawn(async move { session.objects(later).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    session.cancel(later);
    session.cancel(blocker);
    assert_eq!(running.await.unwrap(), Err(SqliteSessionError::Cancelled));
    assert_eq!(queued.await.unwrap(), Err(SqliteSessionError::Cancelled));
    assert_eq!(tree.await.unwrap(), Err(SqliteSessionError::Cancelled));
    assert_eq!(author_count(&session).await.as_deref(), Some("2"));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn a_ticket_cancelled_before_submission_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let ticket = session.ticket();
    session.cancel(ticket);
    let result = session
        .execute(
            ticket,
            "INSERT INTO authors (name) VALUES ('late')".into(),
            false,
        )
        .await;
    assert_eq!(result, Err(SqliteSessionError::Cancelled));
    assert_eq!(author_count(&session).await.as_deref(), Some("2"));
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn tickets_are_unique_across_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let first = open(&path).await;
    let second = open(&path).await;
    let old = first.ticket();
    let new = second.ticket();
    assert_ne!(old, new);
    // Stop with a ticket from an older session touches nothing here.
    second.cancel(old);
    assert_eq!(author_count(&second).await.as_deref(), Some("2"));
    first.close(DEADLINE).await.unwrap();
    second.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn dropping_a_session_interrupts_its_running_statement() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    // Reading `authors` holds a shared lock for as long as it runs.
    let endless = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) \
                   SELECT count(*) FROM n, authors";
    let started = tokio::time::timeout(
        Duration::from_millis(100),
        session.execute(session.ticket(), endless.into(), false),
    )
    .await;
    assert!(started.is_err(), "the statement is still running");
    drop(session);
    // A writer needs that lock released; a statement left running would
    // keep it past the busy timeout.
    let writer = open(&path).await;
    completed(run(&writer, "INSERT INTO authors (name) VALUES ('after drop')").await);
    assert_eq!(author_count(&writer).await.as_deref(), Some("3"));
    writer.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn saved_pragmas_apply_before_the_first_statement() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let settings = crate::AdapterOptions {
        busy_timeout_ms: Some(37),
        sqlite_cache_kib: Some(384),
        sqlite_pragmas:Some("temp_store=memory,recursive_triggers=on,automatic_index=off,wal_autocheckpoint=750,synchronous=full,analysis_limit=250".into()),
        sqlite_mmap_bytes: Some(65536),
        foreign_keys: Some(true),
        ..Default::default()
    };
    let session = SqliteSession::open_with_options(
        config(
            &path,
            policy(Environment::Development, SafeMode::Inherit, false),
        ),
        &settings,
    )
    .await
    .unwrap();
    let error = session
        .execute(
            session.ticket(),
            "INSERT INTO books (author_id) VALUES (99)".into(),
            false,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
    let (sets, _) = completed(run(&session, "PRAGMA busy_timeout").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("37"));
    let (sets, _) = completed(run(&session, "PRAGMA cache_size").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("-384"));
    let (sets, _) = completed(run(&session, "PRAGMA mmap_size").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("65536"));
    for (name, expected) in [
        ("temp_store", "2"),
        ("recursive_triggers", "1"),
        ("automatic_index", "0"),
        ("wal_autocheckpoint", "750"),
        ("synchronous", "2"),
        ("analysis_limit", "250"),
    ] {
        let (sets, _) = completed(run(&session, &format!("PRAGMA {name}")).await);
        assert_eq!(sets[0].rows[0][0].as_deref(), Some(expected), "{name}");
    }
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn foreign_keys_are_off_like_the_sqlite_shell() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let (sets, _) = completed(run(&session, "PRAGMA foreign_keys").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("0"));
    let (_, affected) = completed(
        run(
            &session,
            "INSERT INTO books (author_id, title) VALUES (99, 'orphan')",
        )
        .await,
    );
    assert_eq!(affected, 1);
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn byte_bounded_pages_advance_by_the_rows_they_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    // 300 rows of 64 KiB: more than the 16 MiB bound fits in one page.
    completed(
        run(
            &session,
            "CREATE TABLE big (id INTEGER PRIMARY KEY, body TEXT); \
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT 300) \
             INSERT INTO big SELECT x, replace(hex(zeroblob(32768)), '0', 'a') FROM n;",
        )
        .await,
    );
    let mut offset = 0u64;
    let mut seen = Vec::new();
    let mut shortened = false;
    loop {
        let page = session
            .browse(
                session.ticket(),
                "main".into(),
                "big".into(),
                offset,
                SQLITE_MAX_PAGE_ROWS,
            )
            .await
            .unwrap();
        assert_eq!(page.offset, offset);
        assert_eq!(page.set.omitted_rows, 0);
        assert_eq!(page.set.row_count, page.set.rows.len() as u64);
        assert!(
            !page.has_more || !page.set.rows.is_empty(),
            "a page always advances"
        );
        shortened |= page.has_more && page.set.rows.len() < SQLITE_MAX_PAGE_ROWS as usize;
        seen.extend(
            page.set
                .rows
                .iter()
                .map(|row| row[0].as_deref().unwrap().parse::<u64>().unwrap()),
        );
        offset += page.set.rows.len() as u64;
        if !page.has_more {
            break;
        }
    }
    assert!(shortened, "the byte bound applied");
    assert_eq!(
        seen,
        (1..=300).collect::<Vec<u64>>(),
        "no row skipped or repeated"
    );
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn confirmed_overrides_are_audited_even_when_a_later_statement_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let audit = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(dir.path().join("audit.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE safety_overrides (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             connection_id TEXT NOT NULL,
             command TEXT NOT NULL,
             classes TEXT NOT NULL,
             occurred_at TEXT NOT NULL
         )",
    )
    .execute(&audit)
    .await
    .unwrap();
    let mut settings = config(
        &path,
        policy(Environment::Production, SafeMode::Inherit, false),
    );
    settings.audit = Some(audit.clone());
    let session = SqliteSession::open(settings).await.unwrap();
    let error = session
        .execute(
            session.ticket(),
            "UPDATE authors SET name = 'Bee' WHERE id = 2; SELECT * FROM missing;".into(),
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        SqliteSessionError::Failed("no such table: missing".into())
    );
    let (sets, _) = completed(run(&session, "SELECT name FROM authors WHERE id = 2").await);
    assert_eq!(
        sets[0].rows[0][0].as_deref(),
        Some("Bee"),
        "the update committed"
    );
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM safety_overrides")
        .fetch_one(&audit)
        .await
        .unwrap();
    assert_eq!(audited, 1);
    let change = grid_change(
        &session,
        "authors",
        Action::Update {
            values: vec![(1, Some("reviewed".into()))],
        },
    )
    .await;
    let review = session
        .review_rows(session.ticket(), change.clone())
        .await
        .unwrap();
    let ticket = session.ticket();
    session.cancel(ticket);
    assert!(session.apply_rows(ticket, review).await.is_err());
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    let outcome = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(outcome.applied, 2, "{outcome:?}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM safety_overrides WHERE command = 'sqlite_grid_rows'",
    )
    .fetch_one(&audit)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    session.close(DEADLINE).await.unwrap();
    audit.close().await;
}

#[tokio::test]
async fn full_queue_refuses_instead_of_growing() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = Arc::new(open(&path).await);
    let blocker = session.ticket();
    let running = {
        let session = session.clone();
        tokio::spawn(async move { session.execute(blocker, ENDLESS.into(), false).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut queued = Vec::new();
    for _ in 0..QUEUE {
        let session = session.clone();
        queued.push(tokio::spawn(async move {
            session.objects(session.ticket()).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        session.objects(session.ticket()).await,
        Err(SqliteSessionError::Busy)
    );
    session.cancel(blocker);
    assert_eq!(running.await.unwrap(), Err(SqliteSessionError::Cancelled));
    for task in queued {
        assert!(task.await.unwrap().is_ok());
    }
    session.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn close_interrupts_running_work_and_refuses_later_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = Arc::new(open(&path).await);
    completed(
        run(
            &session,
            "BEGIN; INSERT INTO authors (name) VALUES ('uncommitted');",
        )
        .await,
    );
    let ticket = session.ticket();
    let running = {
        let session = session.clone();
        tokio::spawn(async move { session.execute(ticket, ENDLESS.into(), false).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::timeout(DEADLINE, session.close(DEADLINE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(running.await.unwrap(), Err(SqliteSessionError::Closed));
    assert!(session.is_closed());
    assert_eq!(
        session.objects(session.ticket()).await,
        Err(SqliteSessionError::Closed)
    );
    // Closing rolled back the open transaction.
    let reopened = open(&path).await;
    let (sets, _) = completed(run(&reopened, "SELECT count(*) FROM authors").await);
    assert_eq!(sets[0].rows[0][0].as_deref(), Some("2"));
    reopened.close(DEADLINE).await.unwrap();
}

#[tokio::test]
async fn open_never_creates_a_missing_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.db");
    let error = SqliteSession::open(config(
        &path.to_string_lossy(),
        policy(Environment::Development, SafeMode::Inherit, false),
    ))
    .await
    .unwrap_err();
    assert!(error.contains("Could not open"), "{error}");
    assert!(!path.exists());
}

#[tokio::test]
async fn non_database_files_fail_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, b"this is not a database file at all, just text").unwrap();
    let error = SqliteSession::open(config(
        &path.to_string_lossy(),
        policy(Environment::Development, SafeMode::Inherit, false),
    ))
    .await
    .unwrap_err();
    assert!(
        error.contains("unreadable") || error.contains("Could not open"),
        "{error}"
    );
}

#[test]
fn blob_previews_are_bounded_hex() {
    let (short, cut) = blob_preview(&[0x00, 0xab]);
    assert_eq!((short.as_str(), cut), ("x'00AB'", false));
    let long = vec![0x11u8; SQLITE_BLOB_PREVIEW_BYTES + 10];
    let (text, cut) = blob_preview(&long);
    assert!(cut);
    assert!(text.ends_with(&format!(" … {} bytes", long.len())));
    assert_eq!(text.matches("11").count(), SQLITE_BLOB_PREVIEW_BYTES);
}

#[test]
fn reals_keep_their_decimal_point() {
    assert_eq!(format_real(3.0), "3.0");
    assert_eq!(format_real(-0.5), "-0.5");
    assert_eq!(format_real(1e20), "100000000000000000000");
}

async fn grid_change(session: &SqliteSession, table: &str, action: Action) -> Change {
    let set = session
        .browse(session.ticket(), "main".into(), table.into(), 0, 100)
        .await
        .unwrap()
        .set;
    Change {
        namespace: "main".into(),
        table: table.into(),
        columns: set.columns,
        rows: set.rows,
        action,
    }
}

#[tokio::test]
async fn grid_writes_bound_literals_and_preserves_blob_null_and_empty_cells() {
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            r#"CREATE TABLE "t;""q"(
        part INTEGER, name TEXT, "v;""?" TEXT, photo BLOB, n REAL,
        PRIMARY KEY(part, name)) WITHOUT ROWID;
        INSERT INTO "t;""q" VALUES(1,'A',NULL,x'0001',0.0),(1,'B','',NULL,1.5)"#,
        )
        .await,
    );
    let table = "t;\"q";
    let value = "a'; DELETE FROM t; -- ?1";
    let change = grid_change(
        &session,
        table,
        Action::Update {
            values: vec![(2, Some(value.into())), (3, Some("x'FF00'".into()))],
        },
    )
    .await;
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    assert_eq!(review.count(), 2);
    assert!(review.sql().contains("a''; DELETE FROM t; -- ?1"));
    let outcome = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(outcome.applied, 2, "{outcome:?}");
    let mut delete = grid_change(&session, table, Action::Delete).await;
    assert!(delete
        .rows
        .iter()
        .all(|row| row[2].as_deref() == Some(value) && row[3].as_deref() == Some("x'FF00'")));
    delete.rows.truncate(1);
    let review = session.review_rows(session.ticket(), delete).await.unwrap();
    assert_eq!(
        session
            .apply_rows(session.ticket(), review)
            .await
            .unwrap()
            .applied,
        1
    );
    let remaining = grid_change(&session, table, Action::Delete).await;
    assert_eq!(remaining.rows.len(), 1);
    assert_eq!(remaining.rows[0][1].as_deref(), Some("B"));
}

#[tokio::test]
async fn grid_matches_distinct_updates_to_original_rows_and_rolls_back_on_drift() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let other = open(&path).await;
    let action = Action::UpdateEach {
        rows: vec![vec![(1, Some("Amy".into()))], vec![(1, Some("Ben".into()))]],
    };
    let change = grid_change(&session, "authors", action.clone()).await;
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    completed(run(&other, "UPDATE authors SET name='Bob' WHERE id=2").await);
    let result = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(result.applied, 0);
    assert!(result.error.is_some() && !result.uncertain);
    let change = grid_change(&session, "authors", action).await;
    assert_eq!(change.rows[0][1].as_deref(), Some("Ann"));
    assert_eq!(change.rows[1][1].as_deref(), Some("Bob"));
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    let result = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(result.applied, 2, "{result:?}");
    let rows = grid_change(&session, "authors", Action::Delete).await.rows;
    assert_eq!(rows[0][1].as_deref(), Some("Amy"));
    assert_eq!(rows[1][1].as_deref(), Some("Ben"));
}

#[tokio::test]
async fn grid_rolls_back_all_rows_on_binary_collation_or_storage_class_drift() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let other = open(&path).await;
    completed(
        run(
            &session,
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, v TEXT COLLATE NOCASE, n);
        INSERT INTO notes VALUES (1,'Ann',1),(2,'Bo',1)",
        )
        .await,
    );
    for drift in [
        "UPDATE notes SET v='bo' WHERE id=2",
        "UPDATE notes SET n='1' WHERE id=2",
    ] {
        let change = grid_change(&session, "notes", Action::Delete).await;
        let review = session.review_rows(session.ticket(), change).await.unwrap();
        completed(run(&other, drift).await);
        let result = session.apply_rows(session.ticket(), review).await.unwrap();
        assert_eq!(result.applied, 0);
        assert!(!result.uncertain);
        assert!(result.error.is_some());
        assert_eq!(
            grid_change(&session, "notes", Action::Delete)
                .await
                .rows
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn grid_insert_omits_defaults_and_never_replaces_existing_unique_rows() {
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT UNIQUE ON CONFLICT REPLACE,
        generated TEXT AS (upper(v)), note TEXT DEFAULT 'default');
        INSERT INTO t(v) VALUES('existing')",
        )
        .await,
    );
    let mut change = grid_change(&session, "t", Action::Insert).await;
    change.columns = vec!["v".into()];
    change.rows = vec![vec![Some("first".into())], vec![Some("existing".into())]];
    let review = session
        .review_rows(session.ticket(), change.clone())
        .await
        .unwrap();
    let result = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(result.applied, 0);
    assert!(result.error.is_some() && !result.uncertain);
    assert_eq!(
        grid_change(&session, "t", Action::Delete).await.rows.len(),
        1
    );
    change.rows = vec![vec![None], vec![Some(String::new())]];
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    let result = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(result.applied, 2);
    let rows = grid_change(&session, "t", Action::Delete).await.rows;
    assert_eq!(rows[1][1], None);
    assert_eq!(rows[2][1].as_deref(), Some(""));
    assert_eq!(rows[2][3].as_deref(), Some("default"));
}

#[tokio::test]
async fn grid_rejects_stale_foreign_and_changed_schema_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let other = open(&path).await;
    let change = grid_change(&session, "authors", Action::Delete).await;
    let foreign = session
        .review_rows(session.ticket(), change.clone())
        .await
        .unwrap();
    grid_change(&other, "authors", Action::Delete).await;
    assert!(other.apply_rows(other.ticket(), foreign).await.is_err());
    let old = session
        .review_rows(session.ticket(), change.clone())
        .await
        .unwrap();
    let current = session.review_rows(session.ticket(), change).await.unwrap();
    assert!(session.apply_rows(session.ticket(), old).await.is_err());
    completed(run(&other, "ALTER TABLE authors ADD COLUMN extra TEXT").await);
    let result = session.apply_rows(session.ticket(), current).await.unwrap();
    assert_eq!(result.applied, 0);
    assert!(!result.uncertain && result.error.is_some());
    let refreshed = grid_change(&session, "authors", Action::Delete).await;
    assert_eq!(refreshed.columns, ["id", "name", "extra"]);
    assert_eq!(refreshed.rows.len(), 2);
    assert!(refreshed
        .rows
        .iter()
        .all(|row| row.len() == 3 && row[2].is_none()));
}

#[tokio::test]
async fn sqlite_queries_refresh_wildcards_after_external_ddl_in_attached_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(":memory:").await;
    let other = open(&path).await;
    let attach = format!(
        r#"ATTACH DATABASE '{}' AS "external ""db""#,
        path.replace('\'', "''")
    );
    completed(run(&session, &attach).await);
    let sql = r#"SELECT * FROM "external ""db".authors ORDER BY id"#;
    let (old, _) = completed(run(&session, sql).await);
    assert_eq!(old[0].columns, ["id", "name"]);
    completed(
        run(
            &other,
            "ALTER TABLE authors ADD COLUMN extra TEXT DEFAULT 'new'",
        )
        .await,
    );
    let (grown, _) = completed(run(&session, sql).await);
    assert_eq!(grown[0].columns, ["id", "name", "extra"]);
    assert_eq!(grown[0].rows[0][2].as_deref(), Some("new"));
    completed(run(&other, "ALTER TABLE authors DROP COLUMN extra; ALTER TABLE authors RENAME COLUMN name TO display_name").await);
    let (shrunk, _) = completed(run(&session, sql).await);
    assert_eq!(shrunk[0].columns, ["id", "display_name"]);
    assert_eq!(shrunk[0].rows[0].len(), 2);
}

#[tokio::test]
async fn grid_preserves_caller_transactions_and_refuses_unsafe_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    completed(
        run(
            &session,
            "BEGIN; INSERT INTO authors(name) VALUES('pending')",
        )
        .await,
    );
    let change = grid_change(&session, "authors", Action::Delete).await;
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    assert!(session.apply_rows(session.ticket(), review).await.is_err());
    assert_eq!(
        grid_change(&session, "authors", Action::Delete)
            .await
            .rows
            .len(),
        3
    );
    completed(run(&session, "ROLLBACK").await);
    assert_eq!(
        grid_change(&session, "authors", Action::Delete)
            .await
            .rows
            .len(),
        2
    );
    let readonly = SqliteSession::open(config(
        &path,
        policy(Environment::Development, SafeMode::Disabled, true),
    ))
    .await
    .unwrap();
    let change = grid_change(&readonly, "authors", Action::Delete).await;
    assert!(readonly
        .review_rows(readonly.ticket(), change)
        .await
        .is_err());
    for table in ["cheap", "odd \"name"] {
        let change = grid_change(&session, table, Action::Delete).await;
        assert!(session.review_rows(session.ticket(), change).await.is_err());
    }
    let mut change = grid_change(
        &session,
        "authors",
        Action::Update {
            values: vec![(0, Some("7".into()))],
        },
    )
    .await;
    assert!(session
        .review_rows(session.ticket(), change.clone())
        .await
        .is_err());
    change.action = Action::Delete;
    change.rows[0][1] = Some("fake".into());
    assert!(session.review_rows(session.ticket(), change).await.is_err());
}

#[tokio::test]
async fn sorted_pages_use_quoted_columns_and_composite_keys_and_keep_edits_on_the_selected_row() {
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            r#"CREATE TABLE "t""rank" (
        tenant TEXT, id INTEGER, "r""k" INTEGER, note TEXT,
        PRIMARY KEY(tenant,id)
    ) WITHOUT ROWID;
    INSERT INTO "t""rank" VALUES ('z',2,10,'old'),('a',7,2,'old'),('a',2,10,'old'),
        ('z',1,10,'old'),('a',1,NULL,'old')"#,
        )
        .await,
    );
    let table = "t\"rank";
    let page = |offset, descending| {
        session.browse_sorted(
            session.ticket(),
            "main".into(),
            table.into(),
            offset,
            2,
            Some(("r\"k".into(), descending)),
        )
    };
    let first = page(0, true).await.unwrap();
    let second = page(2, true).await.unwrap();
    assert!(first.has_more && second.has_more);
    assert_eq!(second.offset, 2);
    let ids: Vec<_> = first
        .set
        .rows
        .iter()
        .chain(&second.set.rows)
        .map(|row| (row[0].as_deref().unwrap(), row[1].as_deref().unwrap()))
        .collect();
    // Three rows tied at 10 cross the page boundary. The numeric 2 comes later.
    assert_eq!(ids, [("a", "2"), ("z", "1"), ("z", "2"), ("a", "7")]);
    let review = session
        .review_rows(
            session.ticket(),
            Change {
                namespace: "main".into(),
                table: table.into(),
                columns: second.set.columns,
                rows: vec![second.set.rows[0].clone()],
                action: Action::Update {
                    values: vec![(3, Some("edited".into()))],
                },
            },
        )
        .await
        .unwrap();
    let outcome = session.apply_rows(session.ticket(), review).await.unwrap();
    assert_eq!(outcome.applied, 1, "{outcome:?}");
    let last = page(4, true).await.unwrap();
    assert!(!last.has_more);
    assert_eq!(last.set.rows[0][2], None);
    let first_asc = page(0, false).await.unwrap();
    assert_eq!(first_asc.set.rows[0][2], None);
    let empty = page(20, false).await.unwrap();
    assert!(empty.set.rows.is_empty() && !empty.has_more);
    assert_eq!(empty.set.columns, ["tenant", "id", "r\"k", "note"]);
    let (sets, _) = completed(
        run(
            &session,
            r#"SELECT tenant,id FROM "t""rank" WHERE note='edited'"#,
        )
        .await,
    );
    assert_eq!(sets[0].rows, [[Some("z".into()), Some("2".into())]]);
}

#[tokio::test]
async fn sorted_browse_uses_a_real_rowid_when_sqlite_aliases_are_shadowed() {
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            "CREATE TABLE hits(_ROWID_ TEXT, rowid TEXT, rank INTEGER, v TEXT);
        INSERT INTO hits VALUES('z','z',2,'first'),('a','a',2,'second'),('a','a',1,'third')",
        )
        .await,
    );
    for (offset, expected) in ["first", "second", "third"].into_iter().enumerate() {
        let page = session
            .browse_sorted(
                session.ticket(),
                "main".into(),
                "hits".into(),
                offset as u64,
                1,
                Some(("rank".into(), true)),
            )
            .await
            .unwrap();
        assert_eq!(page.set.rows[0][3].as_deref(), Some(expected));
    }
    for missing in [
        "",
        "rank\0x",
        "rank DESC",
        "oid",
        "rank\"; DELETE FROM hits; --",
    ] {
        assert!(session
            .browse_sorted(
                session.ticket(),
                "main".into(),
                "hits".into(),
                0,
                1,
                Some((missing.into(), false))
            )
            .await
            .is_err());
    }
    let natural = session
        .browse(session.ticket(), "main".into(), "hits".into(), 0, 20)
        .await
        .unwrap();
    assert_eq!(natural.set.rows.len(), 3);
}

#[tokio::test]
async fn stale_sort_names_cannot_turn_into_quoted_constants_after_external_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(&dir).await;
    let session = open(&path).await;
    let other = open(&path).await;
    let browse = |key: &str| {
        session.browse_sorted(
            session.ticket(),
            "main".into(),
            "authors".into(),
            0,
            1,
            Some((key.into(), true)),
        )
    };
    let old = browse("name").await.unwrap();
    assert_eq!(old.set.rows[0][1].as_deref(), Some("Bo"));
    completed(run(&other, "ALTER TABLE authors RENAME COLUMN name TO label").await);
    assert!(browse("name").await.is_err());
    let fresh = browse("label").await.unwrap();
    assert_eq!(fresh.set.columns, ["id", "label"]);
    assert_eq!(fresh.set.rows[0][1].as_deref(), Some("Bo"));
}

#[tokio::test]
async fn table_stream_ignores_grid_limits_and_preserves_an_existing_review() {
    use crate::backend::table_stream::channel;
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            r#"CREATE TABLE keep(id INTEGER PRIMARY KEY, v TEXT);
        INSERT INTO keep VALUES (1,'before');
        CREATE TABLE "whole""table"(id INTEGER PRIMARY KEY, v TEXT, b BLOB);
        WITH RECURSIVE seq(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM seq WHERE id < 2050)
        INSERT INTO "whole""table" SELECT id,
        CASE id WHEN 1 THEN replace(hex(zeroblob(40000)), '0','é') WHEN 2 THEN '' ELSE NULL END,
        CASE id WHEN 1 THEN zeroblob(300) WHEN 2 THEN x'' ELSE NULL END FROM seq;
        CREATE TABLE empty_table(id INTEGER, v TEXT)"#,
        )
        .await,
    );
    let change = grid_change(
        &session,
        "keep",
        Action::Update {
            values: vec![(1, Some("after".into()))],
        },
    )
    .await;
    let review = session.review_rows(session.ticket(), change).await.unwrap();
    let (sink, mut input) = channel(Default::default());
    let (sent, count) = tokio::join!(
        session.export_table(session.ticket(), "main".into(), "whole\"table".into(), sink),
        async {
            let mut count = 0;
            while let Some(batch) = input.recv().await {
                assert_eq!(batch.columns, ["id", "v", "b"]);
                for cells in batch.rows {
                    count += 1;
                    match cells[0].as_deref() {
                        Some("1") => {
                            assert_eq!(cells[1].as_ref().unwrap(), &"é".repeat(80_000));
                            assert_eq!(
                                cells[2].as_ref().unwrap(),
                                &format!("x'{}'", "00".repeat(300))
                            );
                        }
                        Some("2") => {
                            assert_eq!(cells[1].as_deref(), Some(""));
                            assert_eq!(cells[2].as_deref(), Some("x''"));
                        }
                        _ => {
                            assert!(cells[1].is_none() && cells[2].is_none());
                        }
                    }
                }
            }
            count
        }
    );
    sent.unwrap();
    assert_eq!(count, 2050);
    let (sink, mut input) = channel(Default::default());
    session
        .export_table(session.ticket(), "main".into(), "empty_table".into(), sink)
        .await
        .unwrap();
    let header = input.recv().await.unwrap();
    assert_eq!(header.columns, ["id", "v"]);
    assert!(header.rows.is_empty());
    assert!(input.recv().await.is_none());
    assert_eq!(
        session
            .apply_rows(session.ticket(), review)
            .await
            .unwrap()
            .applied,
        1
    );
}

#[tokio::test]
async fn table_stream_cancels_while_backpressured_without_poisoning_the_worker() {
    use crate::backend::{result_files::Cancellation, table_stream::channel};
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            "CREATE VIEW long_result AS WITH RECURSIVE seq(id) AS (VALUES(1)
        UNION ALL SELECT id+1 FROM seq WHERE id < 1000000) SELECT id FROM seq",
        )
        .await,
    );
    for by_ticket in [true, false] {
        let ticket = session.ticket();
        let cancel = Cancellation::default();
        let (sink, mut input) = channel(cancel.clone());
        let work = session.export_table(ticket, "main".into(), "long_result".into(), sink);
        let stop = async {
            assert!(!input.recv().await.unwrap().rows.is_empty());
            // Keep the receiver alive but stop accepting batches.
            while input.capacity() > 0 && !input.is_closed() {
                tokio::task::yield_now().await;
            }
            if by_ticket {
                session.cancel(ticket);
            } else {
                cancel.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(DEADLINE, async { tokio::join!(work, stop) })
            .await
            .unwrap();
        assert_eq!(result, Err(SqliteSessionError::Cancelled));
        let (sets, _) = completed(run(&session, "SELECT 42").await);
        assert_eq!(sets[0].rows[0][0].as_deref(), Some("42"));
    }
}

#[tokio::test]
async fn table_stream_refuses_invalid_utf8_and_oversize_binary_without_silent_clipping() {
    use crate::backend::table_stream::channel;
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            "CREATE VIEW invalid_text AS SELECT CAST(x'80' AS TEXT) AS data;
        CREATE VIEW oversized AS SELECT zeroblob(8388608) AS data",
        )
        .await,
    );
    for (table, expected) in [("invalid_text", "UTF-8"), ("oversized", "16 MiB")] {
        let (sink, mut input) = channel(Default::default());
        let error = session
            .export_table(session.ticket(), "main".into(), table.into(), sink)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(input.recv().await.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_import_is_snapshot_bound_and_rolls_back_a_late_conflict() {
    use crate::backend::{
        grid_changes::{Driver, FileImport},
        result_files::Cancellation,
    };
    use std::io::Write;
    let session = std::sync::Arc::new(open(":memory:").await);
    completed(
        run(
            &session,
            "CREATE TABLE staged (id INTEGER PRIMARY KEY, note TEXT)",
        )
        .await,
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("entries.csv");
    let mut output = std::fs::File::create(&path).unwrap();
    writeln!(output, "id,note").unwrap();
    for i in 1..=1001 {
        writeln!(output, "{i},original").unwrap();
    }
    writeln!(output, "1,duplicate").unwrap();
    output.flush().unwrap();
    let review = |range: &str| {
        tokio::task::block_in_place(|| {
            FileImport::review(
                Driver::SQLite(session.clone()),
                "main".into(),
                "staged".into(),
                &path,
                false,
                range,
                &Cancellation::default(),
            )
        })
    };
    let apply =
        |plan: &FileImport, token: &Cancellation| tokio::task::block_in_place(|| plan.apply(token));
    grid_change(&session, "staged", Action::Insert).await;
    let cancelled = review("1-2").unwrap();
    let token = Cancellation::default();
    token.cancel();
    assert_eq!(apply(&cancelled, &token).unwrap().applied, 0);
    let plan = review("").unwrap();
    assert!(plan.atomic());
    assert_eq!(plan.batches(), 2);
    assert_eq!(plan.page(1).unwrap().first, 1001);
    assert!(plan.page(1).unwrap().sql.contains("duplicate"));
    std::fs::write(&path, "id,note\n5000,edited\n").unwrap();
    let (progress, observed) = tokio::sync::watch::channel(0);
    let result =
        tokio::task::block_in_place(|| plan.apply_monitored(&Cancellation::default(), progress))
            .unwrap();
    // The first page was processed, but no row was committed.
    assert_eq!(*observed.borrow(), 1000);
    assert_eq!(
        (result.applied, result.total, result.uncertain),
        (0, 1002, false)
    );
    assert!(result.error.unwrap().contains("1002"));
    assert!(apply(&plan, &Cancellation::default()).is_err());
    let (sets, _) = completed(run(&session, "SELECT COUNT(*),MAX(id),MIN(note) FROM staged").await);
    assert_eq!(sets[0].rows[0], [Some("0".into()), None, None]);
    grid_change(&session, "staged", Action::Insert).await;
    let stale = review("").unwrap();
    completed(run(&session, "ALTER TABLE staged ADD COLUMN extra INT").await);
    grid_change(&session, "staged", Action::Insert).await;
    let result = apply(&stale, &Cancellation::default()).unwrap();
    assert_eq!(result.applied, 0);
    assert!(result.error.is_some());
    std::fs::write(&path, "id,note\n1,test\n2,\"unterminated").unwrap();
    assert!(review("1").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_pins_compare_storage_classes_without_rewriting_cell_text() {
    use crate::backend::{
        dataset::{compare_tables, select_rows, TableSubset},
        grid_changes::TablePin,
        result_files::Cancellation,
    };
    let session = open(":memory:").await;
    completed(
        run(
            &session,
            r#"
        CREATE TABLE old_items (id PRIMARY KEY, v);
        CREATE TABLE new_items (v, id PRIMARY KEY);
        INSERT INTO old_items VALUES (1,1),('1',x'AA'),(2,NULL);
        INSERT INTO new_items VALUES ('1',1),('x''AA''','1'),(NULL,2);
    "#,
        )
        .await,
    );
    let cancel = Cancellation::default();
    let runtime = tokio::runtime::Handle::current();
    let capture = |table: &str| {
        tokio::task::block_in_place(|| {
            TablePin::capture(&runtime, &cancel, |sink| async {
                session
                    .export_table(session.ticket(), "main".into(), table.into(), sink)
                    .await
                    .map_err(|e| e.to_string())
            })
        })
        .unwrap()
    };
    let a = capture("old_items");
    let b = capture("new_items");
    let tmp = tempfile::tempdir().unwrap();
    let report = tmp.path().join("types.json");
    let keys = ["id".to_string()];
    let counts = compare_tables(&a, &b, &keys, &report, &cancel).unwrap();
    assert_eq!(
        (
            counts.changed,
            counts.unchanged,
            counts.added,
            counts.missing
        ),
        (2, 1, 0, 0)
    );
    let output: serde_json::Value =
        serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap();
    let changes = output["differences"].as_array().unwrap();
    for change in changes {
        assert_eq!(change["before"], change["after"]);
        assert_ne!(change["beforeStorage"], change["afterStorage"]);
        assert_eq!(change["afterStorage"][1], "text");
    }
    let subset = tokio::task::block_in_place(|| {
        select_rows(
            &runtime,
            &a,
            &b,
            &keys,
            TableSubset::ChangedCurrent,
            &cancel,
        )
    })
    .unwrap();
    let counts = compare_tables(
        &subset,
        &b,
        &keys,
        &tmp.path().join("subset.json"),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!((counts.changed, counts.unchanged, counts.added), (0, 2, 1));
}
